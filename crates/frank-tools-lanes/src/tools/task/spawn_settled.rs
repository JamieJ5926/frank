//! The settled children other launchers ran, read from each lane's session ledger, so the `task` roster sees a reviewer another owner launched.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_archive::child_ledger::ChildEntry;
use frank_archive::session_archive::lanes_tsv::lanes_tsv_records_in;
use frank_archive::session_archive::{head_sha_of, reported_head, review_head};
use frank_fs::path_utils::resolve_under;
use frank_lanes::children::{ChildId, ChildResult, ChildRow, ChildStatus, Phase};
use frank_session::session::lane_report::{brief_of, report_of};
use frank_settings::daemon::DaemonSettings;
use frank_settings::lanes::LanesSettings;
use frank_types::Usage;

use super::agents;
use super::brief_check;
use super::spawn_text::reviews_or_verifies;
use crate::spawn_host::SpawnHost;

/// Appends to `rows` the settled children the calling session ran, read from its own ledger in
/// `children_dir` and parented to `owner`, then the settled children other launchers ran, read from
/// each launcher lane's session ledger over the repeat window. `caller_is_lane` is whether the caller's
/// own session is a lane's, from its header: a root chat's board names a session too, so the mount is no test.
pub(super) async fn append_ledger_settled_rows(
    host: &dyn SpawnHost,
    children_dir: Option<&Path>,
    owner: Option<&ChildId>,
    caller_is_lane: bool,
    rows: &mut Vec<ChildRow>,
) {
    let settings = host.settings();
    let review_seat = settings.get::<LanesSettings>().review_seat.clone();
    let daemon = settings.get::<DaemonSettings>();
    let agent_dir = host.agent_dir().to_path_buf();
    let lanes_dir = resolve_under(&agent_dir, daemon.lane_daemon_dir(), "daemon", "daemon.lanesDir")
        .unwrap_or_else(|_| agent_dir.join("daemon"));
    let children_dir = children_dir.map(Path::to_path_buf);
    let owner = owner.cloned();
    let mut scanned = rows.clone();
    let scanned = match tokio::task::spawn_blocking(move || {
        append_ledger_settled_rows_blocking(
            &mut scanned,
            children_dir.as_deref(),
            owner.as_ref(),
            caller_is_lane,
            &review_seat,
            &lanes_dir,
        );
        scanned
    })
    .await
    {
        Ok(scanned) => scanned,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => {
            eprintln!("frank-daemon: task settled-ledger scan did not finish: {error}");
            return;
        }
    };
    *rows = scanned;
}

/// One file's change stamp: its length and modification time. A ledger or transcript whose
/// stamp is unchanged serves its cached parse, so repeated task calls do not re-read it.
type FileStamp = (u64, Option<SystemTime>);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// A parsed children ledger retained across reads. Its file is keyed by path and stamp, so an
/// appended ledger or a replaced file is read again.
struct CachedLedger {
    stamp: FileStamp,
    entries: Arc<Vec<ChildEntry>>,
}

static LEDGERS: LazyLock<Mutex<HashMap<PathBuf, CachedLedger>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The children ledger in `dir`, parsed once per file stamp and shared by its readers: the `task` roster
/// and the panel publish. It reads disk, so it runs on a blocking thread.
pub fn ledger_entries(dir: &Path) -> Arc<Vec<ChildEntry>> {
    let path = dir.join(frank_archive::child_ledger::FILE_NAME);
    let Some(stamp) = file_stamp(&path) else {
        return Arc::default();
    };
    {
        let guard = LEDGERS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(&path).filter(|hit| hit.stamp == stamp) {
            return Arc::clone(&hit.entries);
        }
    }
    let entries = Arc::new(frank_archive::child_ledger::read(dir));
    let mut guard = LEDGERS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.insert(
        path,
        CachedLedger {
            stamp,
            entries: Arc::clone(&entries),
        },
    );
    entries
}

/// A reviewer transcript's head, cached by path and stamp: reading the report and brief parses the
/// transcript, so a settled child's transcript is not read again on every task call.
struct CachedHead {
    stamp: FileStamp,
    head: String,
}

static HEADS: LazyLock<Mutex<HashMap<PathBuf, CachedHead>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn transcript_head(transcript: &Path) -> String {
    let Some(stamp) = file_stamp(transcript) else {
        return String::new();
    };
    {
        let guard = HEADS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(transcript).filter(|hit| hit.stamp == stamp) {
            return hit.head.clone();
        }
    }
    let report = report_of(transcript);
    let brief_head = brief_of(transcript)
        .and_then(|text| head_sha_of(&text).ok().flatten());
    let head = review_head(
        report.as_deref().and_then(reported_head).as_deref(),
        brief_head,
    )
    .unwrap_or_default();
    let mut guard = HEADS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.insert(
        transcript.to_path_buf(),
        CachedHead {
            stamp,
            head: head.clone(),
        },
    );
    head
}

/// The blocking body of [`append_ledger_settled_rows`], run on the blocking pool so a scan of the
/// session tree and its children ledgers never holds the daemon's event loop.
fn append_ledger_settled_rows_blocking(
    rows: &mut Vec<ChildRow>,
    children_dir: Option<&Path>,
    owner: Option<&ChildId>,
    caller_is_lane: bool,
    review_seat: &str,
    lanes_dir: &Path,
) {
    if let Some(dir) = children_dir {
        append_settled_from_ledger(dir, owner.cloned(), review_seat, rows);
    }
    // A reviewer another launcher ran settles in that launcher's session, so neither the registry
    // nor the running roster carries it. Each lane's session ledger lists its children: append those
    // the rows do not hold (by lane) as settled rows, parented to the launcher lane, so only the
    // cross-owner pass/fail rule reads them and the owner-scoped rules keep their results.
    let window = agents::now_ms() as i64 - brief_check::REPEAT_WINDOW_DAYS * 86_400_000;
    let mut lane_dirs = BTreeSet::new();
    let mut project_dirs = BTreeSet::new();
    let mut root_dirs = BTreeSet::new();
    for record in lanes_tsv_records_in(lanes_dir, window) {
        let Some(transcript) = record.transcript.as_deref() else {
            continue;
        };
        let launcher: ChildId =
            serde_json::from_value(serde_json::Value::String(record.id.clone()))
                .unwrap_or_default();
        let transcript = Path::new(transcript);
        let dir = agents::dir_of_path(transcript);
        append_settled_from_ledger(&dir, Some(launcher), &review_seat, rows);
        if let Some(project) = transcript.parent() {
            // A root task writes its children's transcripts under the root session's stem, so the root's
            // ledger is an ancestor of this one: each ancestor up to the project directory is a candidate.
            root_dirs.extend(
                dir.ancestors()
                    .take_while(|ancestor| ancestor.starts_with(project))
                    .map(Path::to_path_buf),
            );
            project_dirs.insert(project.to_path_buf());
        }
        lane_dirs.insert(dir);
    }
    // A reviewer a saved root chat ran settles in that chat's ledger, beside its session file, where
    // no lane's ledger lists it. Only a lane caller reads those, so the root's own owner scope keeps
    // its results.
    if caller_is_lane {
        for project in &project_dirs {
            if let Ok(entries) = std::fs::read_dir(project) {
                root_dirs.extend(entries.filter_map(Result::ok).map(|entry| entry.path()));
            }
        }
        let cutoff = UNIX_EPOCH + Duration::from_millis(window.max(0) as u64);
        append_root_chat_settled(&root_dirs, &lane_dirs, cutoff, &review_seat, rows);
    }
}

/// Appends to `rows` the settled children of each root chat ledger in `dirs`, a ledger being
/// `<session stem>/agents.jsonl`. Ledgers in `lane_dirs` belong to launcher lanes and are read
/// already; a ledger no write touched since `cutoff` is skipped.
fn append_root_chat_settled(
    dirs: &BTreeSet<PathBuf>,
    lane_dirs: &BTreeSet<PathBuf>,
    cutoff: SystemTime,
    review_seat: &str,
    rows: &mut Vec<ChildRow>,
) {
    for dir in dirs {
        if lane_dirs.contains(dir) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(dir.join(frank_archive::child_ledger::FILE_NAME)) else {
            continue;
        };
        if meta.modified().is_ok_and(|at| at >= cutoff) {
            // Parented to the chat itself: `None` is the lane caller's own scope, so a root row parented there would read as the caller's.
            let parent: ChildId = serde_json::from_value(serde_json::Value::String(format!("root-chat:{}", dir.display()))).unwrap_or_default();
            append_settled_from_ledger(dir, Some(parent), review_seat, rows);
        }
    }
}

/// Appends to `rows` the settled children the ledger in `dir` lists whose lane `rows` does not hold,
/// parented to `parent`.
fn append_settled_from_ledger(
    dir: &Path,
    parent: Option<ChildId>,
    review_seat: &str,
    rows: &mut Vec<ChildRow>,
) {
    for entry in ledger_entries(dir).iter() {
        let Some(lane) = entry.lane.clone() else {
            continue;
        };
        let Some(status) = ChildStatus::from_word(&entry.status)
            .filter(|word| *word != ChildStatus::Running)
        else {
            continue;
        };
        if rows
            .iter()
            .any(|row| row.lane.as_deref() == Some(lane.as_str()))
        {
            continue;
        }
        let id: ChildId =
            serde_json::from_value(serde_json::Value::String(entry.id.clone()))
                .unwrap_or_default();
        let model = entry.model.clone().unwrap_or_default();
        // The head the child's report names on its `Reviewed head:` line, else the head of the brief
        // it ran with: the rule `review_head` applies to a review. Only a review seat's row is ever
        // asked for its head, so any other seat skips reading its transcript.
        let head = if reviews_or_verifies(&entry.seat, review_seat) {
            entry.transcript.as_deref().map(transcript_head).unwrap_or_default()
        } else {
            String::new()
        };
        rows.push(ChildRow {
            id: id.clone(),
            parent: parent.clone(),
            seat: entry.seat.clone(),
            model: model.clone(),
            head,
            label: entry.label.clone().unwrap_or_default(),
            label_explicit: entry.label.is_some(),
            phase: Phase::Settled(ChildResult {
                index: 0,
                id,
                name: None,
                agent: entry.seat.clone(),
                task: String::new(),
                model,
                status,
                output: String::new(),
                data: None,
                error: entry.error.clone(),
                duration_ms: entry.duration_ms.unwrap_or(0),
                turns: 0,
                tool_count: 0,
                usage: Usage::default(),
                transcript: entry.transcript.clone(),
                lane: Some(lane.clone()),
                action: None,
                tokens: None,
                brief: None,
            }),
            started: Instant::now(),
            lane: Some(lane),
        });
    }
}

