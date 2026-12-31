//! `frank status --asks`: one table of the asks. Each issue of the GitHub milestone named by
//! `gate.statusMilestone` gets a row, and so does each chat ask the user typed since the start date: the local day
//! after the earliest issue whose text names `(last <date>)`. A row has its state, when it was asked, when a lane
//! started and landed, whether the installed build has the landing, and its cost. Done means a closed issue GitHub
//! completed, a chat ask whose own record is done, one no lane is linked to that a reply answered, or a chat ask whose
//! linked jobs ended with their report and either a reply answered it or every job's deliverable is not code; a
//! landing alone is part landed, never done.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::{DateTime, Local, NaiveDate, TimeZone};
use frank_archive::session_archive::chat_asks::{ChatAsk, chat_asks};
use frank_archive::session_archive::issue_lanes::{
    AskKey, IssueLane, TreeCost, ask_lanes, is_session_row, issue_lanes, issue_of_transcript, tree_costs, word_lanes,
};
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::project::project_root;
use frank_rpc::protocol::{LaneRow, RowKind};
use frank_runtime::runtime::setup::{Setup, session_dir};
use frank_session::session::ask::{AskPhase, AskRecord};
use frank_session::session::store::{default_session_dir, recorded_asks};
use frank_session::session::todo::{TodoStore, root_path as root_todo_path};
use frank_tool_api::todo::{TodoItem, TodoStatus};
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::update::UpdateSettings;
use frank_types::LaneState;
use serde_json::{Value, json};

use crate::status::{lanes_with_hello, not_answering};
use crate::status_facts::{at_lane_read_limit, lane_read_limit, short8};
use crate::status_progress;
use crate::table::{Align, Table};

/// How long the GitHub milestone read may take before the status gives up on it.
const GITHUB_DEADLINE: Duration = Duration::from_secs(10);

/// The asks table's header row.
const HEADER: [&str; 8] = ["id", "ask", "asked last", "state", "started", "landed", "on his machine", "cost"];

/// The lines under the table: what its id, state and cost columns mean.
const LEGEND: [&str; 3] = [
    "id: #N is a GitHub issue; a bare number is a chat ask's first `ask: N` row (a lane brief may name a later repeat); `-` when it has none.",
    "state: done = closed as completed on GitHub, or a chat ask whose record is done, or whose reply answered it and whose linked jobs all ended with their report, or whose linked jobs all ended with their report and their deliverable is not code; part landed = a lane landed and no newer branch work is outstanding; running; stuck, with the reason (a lane stopped short, or a chat ask's record is waiting, paused or blocked/stopped even with no linked lane); not started = no lane; open = a chat ask with no linked lane whose carried record is still open, whatever a reply says. no job on record = a chat ask with no linked lane, no open record, and no reply that answers it.",
    "cost: the spend of the row's lanes and their run trees, each transcript counted once; `-` when the row has no lane or the archive was not read.",
];

/// How the note of a carried ask that joined another opens; the other ask's id follows. Its record says `done`, but
/// its work went to the other ask, so it is that ask's row and says nothing of its own.
const JOINED_NOTE: &str = "joined open ask ";

/// Prints the asks table, or with `json` one object, newest row first. Every row is listed, asks with no job on record
/// included. `installed` reads the installed build's sha on its own thread. A GitHub failure is an error and prints no
/// table. An archive that cannot be read still prints the table: its missing lanes, costs or chat asks are named in a
/// note, and their rows say so.
pub async fn run<T: Table>(
    trust_override: Option<bool>,
    json: bool,
    installed: impl FnOnce() -> Result<Option<String>, String> + Send + 'static,
) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let milestone = setup.loaded.settings.get::<GateSettings>().status_milestone.trim().to_owned();
    if milestone.is_empty() {
        bail!(
            "gate.statusMilestone is not set for this run in {}. Run `frank status --asks` in the project folder where .frank/settings.toml sets gate.statusMilestone.",
            setup.cwd.display()
        );
    }
    let project = project_root(&std::env::current_dir()?);
    // The chat's own folder: `sessionDir` (flag, env or setting) when one is set, resolved against the run's
    // folder, else the project's default folder. `session_dir` makes an explicit folder its own root and names the
    // default from the folder it is given, so only that default is named from `project`.
    let sessions_root = setup.agent_dir.join(&setup.app.sessions_dir_name);
    let dirs = session_dir(
        None,
        &setup.app.session_dir_env,
        std::env::var(&setup.app.session_dir_env).ok().as_deref(),
        setup.loaded.settings.session_dir.as_deref(),
        &setup.cwd,
        &sessions_root,
    )?;
    let folder = if dirs.root == dirs.dir {
        dirs.dir
    } else {
        default_session_dir(&project.to_string_lossy(), &sessions_root)
    };
    let deadline = Instant::now() + GITHUB_DEADLINE;
    let (tx, rx) = mpsc::channel();
    let (gh_milestone, gh_project) = (milestone.clone(), project.clone());
    std::thread::spawn(move || {
        let _ = tx.send(gh_issues(&gh_milestone, &gh_project));
    });
    let installed = std::thread::spawn(installed);
    let settings = &setup.global_only.settings;
    let paths = DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &setup.agent_dir)?;
    let daemon = daemon_rows(&paths).await;
    let mut issues = await_issues(&rx, deadline)?;
    issues.sort_by_key(|issue| issue.number);
    let installed = installed
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    let (installed, installed_note) = match installed {
        Ok(Some(sha)) => (Some(sha.split('-').next().unwrap_or_default().to_owned()), None),
        Ok(None) => (None, Some("the installed build could not be read: no installed frank binary".to_owned())),
        Err(error) => (None, Some(format!("the installed build could not be read: {error}"))),
    };
    let dated: Vec<(i64, i64)> = issues.iter().map(|issue| (issue.number, issue.created_ms)).collect();
    let since = chat_since(&issues);
    let folder_text = folder.to_string_lossy().trim_end_matches('/').to_owned();
    let workspace = workspace_name(&project);
    let (todos, todo_note) = read_todos(&setup.agent_dir);
    let search = settings.get::<SessionSearchSettings>();
    let (rows, answered, daemon_note) = match daemon {
        Ok(rows) => (rows, true, None),
        Err(reason) => (
            Vec::new(),
            false,
            Some(format!("the daemon did not answer, so running lanes may be missing: {reason}")),
        ),
    };
    let index = Index::new(&rows);
    let archive = status_progress::read_archive_partial(
        &setup.agent_dir,
        search.archive_path.as_deref(),
        search.archive_read_busy_timeout_ms,
        |conn, tripped| {
            let mut notes = Vec::new();
            let (mut lanes, lanes_read) = match issue_lanes(conn, &dated) {
                Ok(lanes) => (lanes, true),
                Err(error) => {
                    notes.push(format!("the session archive could not be read: {}", read_reason(&error, tripped)));
                    (Vec::new(), false)
                }
            };
            if lanes_read {
                // A running lane the archive has not read yet names its issue from its own transcript.
                for row in rows.iter().filter(|row| running_here(row, &project)) {
                    let Some(transcript) = row.transcript.as_deref() else {
                        continue;
                    };
                    let file = plain(Path::new(transcript));
                    if lanes.iter().any(|lane| lane.transcript == file) {
                        continue;
                    }
                    let started_ms = row.start.map(|secs| secs as i64 * 1000);
                    let issue = match issue_of_transcript(conn, Path::new(transcript), &dated, started_ms) {
                        Ok(issue) => issue,
                        Err(error) => {
                            notes.push(format!(
                                "a running lane's brief could not be read from the session archive: {}",
                                read_reason(&error, tripped)
                            ));
                            break;
                        }
                    };
                    let Some(issue) = issue else {
                        continue;
                    };
                    lanes.push(IssueLane {
                        issue,
                        transcript: file,
                        lane: Some(row.lane.clone()),
                        started_ms,
                        landed_sha: None,
                        landed_at_ms: None,
                        outcome: None,
                        branch: row.branch.is_some(),
                        repo: row.project.clone(),
                        deliverable_kind: None,
                    });
                }
            }
            // Before the costs are read, so another project's lanes cost nothing here.
            lanes.retain(|lane| belongs(lane, index.of(lane), &project, &workspace));
            let (chats, mut asked, asks_read) = match since {
                None => (Vec::new(), Vec::new(), false),
                Some(since) => match chat_asks(conn, &folder_text, since) {
                    Ok(chats) => {
                        let ids: Vec<i64> = chats
                            .iter()
                            .flat_map(|chat| chat.asks.iter().copied())
                            .collect::<BTreeSet<i64>>()
                            .into_iter()
                            .collect();
                        match ask_lanes(conn, &ids, &dated).and_then(|mut asked| {
                            asked.extend(word_lanes(conn, &chats, since)?);
                            Ok(asked)
                        }) {
                            Ok(asked) => (chats, asked, true),
                            Err(error) => {
                                notes.push(format!(
                                    "the session archive's ask lanes could not be read: {}",
                                    read_reason(&error, tripped)
                                ));
                                (chats, Vec::new(), false)
                            }
                        }
                    }
                    Err(error) => {
                        notes.push(format!(
                            "the session archive's chat asks could not be read: {}",
                            read_reason(&error, tripped)
                        ));
                        (Vec::new(), Vec::new(), false)
                    }
                },
            };
            asked.retain(|(_, lane)| chat_lane(lane, index.of(lane), &project, &workspace, &folder_text));
            let roots: Vec<String> = lanes
                .iter()
                .chain(asked.iter().map(|(_, lane)| lane))
                .flat_map(|lane| lane_ids(lane, &index))
                .map(str::to_owned)
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect();
            let (costs, costs_read) = if lanes_read {
                match tree_costs(conn, &roots) {
                    Ok(costs) => (costs, true),
                    Err(error) => {
                        notes.push(format!("the session archive costs could not be read: {}", read_reason(&error, tripped)));
                        (Vec::new(), false)
                    }
                }
            } else {
                (Vec::new(), false)
            };
            (
                ArchiveRead { lanes, costs, lanes_read, costs_read, chats, asked, asks_read },
                notes,
            )
        },
    );
    let (read, archive_notes) = match archive {
        Ok(read) => read,
        Err(error) => (
            ArchiveRead::default(),
            vec![format!("the session archive could not be read: {error}")],
        ),
    };
    let ArchiveRead { lanes, costs, lanes_read, costs_read, chats, asked, asks_read } = read;
    let mut records_by_file: BTreeMap<String, Vec<AskRecord>> = BTreeMap::new();
    let mut unread: Vec<String> = Vec::new();
    for (file, reading) in read_records(&chats) {
        match reading.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)) {
            Ok(asks) => {
                records_by_file.insert(file, asks);
            }
            Err(error) => unread.push(format!("{file}: {error:#}")),
        }
    }
    let mut notes_all = archive_notes;
    if !unread.is_empty() {
        notes_all.push(format!(
            "the asks of {} chat file(s) could not be read: {}",
            unread.len(),
            unread.join("; ")
        ));
    }
    if since.is_none() {
        notes_all.push(
            "no issue text has a (last <date>), so the chat asks have no start date and none are listed".to_owned(),
        );
    }
    let repo = repo_of(&settings.get::<UpdateSettings>(), &setup.agent_dir, &project);
    let landed: BTreeSet<&str> = lanes
        .iter()
        .chain(asked.iter().map(|(_, lane)| lane))
        .filter_map(|lane| lane.landed_sha.as_deref())
        .collect();
    let board = Board {
        index,
        rows: &rows,
        costs: &costs,
        contained: containment(&landed, repo.as_deref(), installed.as_deref()),
        answered,
        lanes_read,
        costs_read,
        asks_read,
        todos: &todos,
    };
    let mut by_issue: BTreeMap<i64, Vec<&IssueLane>> = BTreeMap::new();
    for lane in &lanes {
        by_issue.entry(lane.issue).or_default().push(lane);
    }
    let mut by_ask: BTreeMap<i64, Vec<&IssueLane>> = BTreeMap::new();
    let mut by_text: BTreeMap<String, Vec<&IssueLane>> = BTreeMap::new();
    for (key, lane) in &asked {
        match key {
            AskKey::Row(ask) => by_ask.entry(*ask).or_default().push(lane),
            AskKey::Text(text) => by_text.entry(words(text)).or_default().push(lane),
        }
    }
    let mut asks: Vec<Ask> = issues
        .into_iter()
        .map(|issue| {
            let found = by_issue.remove(&issue.number).unwrap_or_default();
            board.issue_row(issue, &found)
        })
        .collect();
    for row in chat_rows(chats, &records_by_file, since) {
        let mut found: Vec<&IssueLane> = Vec::new();
        // A typed ask no row holds joins the row whose words are its words, the words `chat_rows` groups by.
        let linked = row
            .asks
            .iter()
            .flat_map(|ask| by_ask.get(ask).map_or(&[][..], Vec::as_slice))
            .chain(by_text.get(&words(&row.text)).map_or(&[][..], Vec::as_slice));
        for &lane in linked {
            if !found.iter().any(|known| {
                known.transcript == lane.transcript && known.lane == lane.lane && known.started_ms == lane.started_ms
            }) {
                found.push(lane);
            }
        }
        asks.push(board.chat_row(row, &found));
    }
    asks.sort_by_key(|ask| Reverse(ask.at_ms));
    let notes: Vec<String> = [installed_note, daemon_note, todo_note].into_iter().flatten().chain(notes_all).collect();
    if json {
        println!("{}", json_out(&milestone, installed.as_deref(), &notes, &asks));
        return Ok(());
    }
    println!("{}", summary(&milestone, installed.as_deref(), &asks));
    for note in &notes {
        println!("{note}");
    }
    let mut table = vec![HEADER.map(str::to_owned).to_vec()];
    table.extend(asks.iter().map(Ask::cells));
    let aligns = [
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Right,
    ];
    for line in T::lines(&table, &aligns) {
        println!("{line}");
    }
    for line in LEGEND {
        println!("{line}");
    }
    Ok(())
}

/// What the one archive read gives the table.
#[derive(Default)]
struct ArchiveRead {
    lanes: Vec<IssueLane>,
    costs: Vec<TreeCost>,
    lanes_read: bool,
    costs_read: bool,
    chats: Vec<ChatAsk>,
    /// The lanes linked to the chat's asks: by an `ask: N` line, or by a quote (`AskKey`).
    asked: Vec<(AskKey, IssueLane)>,
    asks_read: bool,
}

/// One GitHub issue of the milestone.
struct Issue {
    number: i64,
    title: String,
    open: bool,
    /// Closed as completed on GitHub (`stateReason` is COMPLETED).
    completed: bool,
    created_ms: i64,
    body: String,
}

/// The milestone's issues, read by `gh`. The error is the whole message the command prints.
fn gh_issues(milestone: &str, project: &Path) -> Result<Vec<Issue>, String> {
    let output = Command::new("gh")
        .args(["issue", "list", "--milestone", milestone, "--state", "all", "--limit", "1000"])
        .args(["--json", "number,title,state,stateReason,createdAt,body"])
        .env("GH_PROMPT_DISABLED", "1")
        .current_dir(project)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run gh: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !output.status.success() {
        return Err(if stderr.contains("error connecting") || stderr.contains("dial tcp") {
            format!("GitHub cannot be reached, so the asks cannot be listed: {stderr}")
        } else {
            format!("GitHub did not list the issues of milestone \"{milestone}\": {stderr}")
        });
    }
    parse_issues(&output.stdout)
        .map_err(|error| format!("GitHub did not list the issues of milestone \"{milestone}\": {error}"))
}

/// The issues in `gh issue list --json` output.
fn parse_issues(bytes: &[u8]) -> Result<Vec<Issue>, String> {
    let values: Vec<Value> = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    values
        .iter()
        .map(|value| -> Result<Issue, String> {
            let created = value["createdAt"].as_str().ok_or("an issue has no createdAt")?;
            Ok(Issue {
                number: value["number"].as_i64().ok_or("an issue has no number")?,
                title: value["title"].as_str().ok_or("an issue has no title")?.to_owned(),
                open: value["state"].as_str().ok_or("an issue has no state")?.eq_ignore_ascii_case("OPEN"),
                completed: value["stateReason"]
                    .as_str()
                    .is_some_and(|reason| reason.eq_ignore_ascii_case("COMPLETED")),
                created_ms: DateTime::parse_from_rfc3339(created)
                    .map_err(|error| error.to_string())?
                    .timestamp_millis(),
                body: value["body"].as_str().unwrap_or("").to_owned(),
            })
        })
        .collect()
}

/// The issues once `gh` answers; a failure or the deadline is the command's error.
fn await_issues(rx: &mpsc::Receiver<Result<Vec<Issue>, String>>, deadline: Instant) -> Result<Vec<Issue>> {
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(issues)) => Ok(issues),
        Ok(Err(reason)) => bail!("{reason}"),
        Err(mpsc::RecvTimeoutError::Timeout) => bail!(
            "GitHub cannot be reached, so the asks cannot be listed: no answer within {GITHUB_DEADLINE:?}"
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            bail!("GitHub cannot be reached, so the asks cannot be listed: the gh read ended")
        }
    }
}

/// The first local day of the chat asks: the local day after the earliest creation among the issues whose text names
/// `(last <date>)`. None when no issue does.
fn chat_since(issues: &[Issue]) -> Option<i64> {
    let earliest = issues
        .iter()
        .filter(|issue| asked_last(&issue.body).is_some())
        .map(|issue| issue.created_ms)
        .min()?;
    let day = local_day(earliest)?.succ_opt()?;
    local_start(day)
}

/// The instant local midnight starts `day`.
fn local_start(day: NaiveDate) -> Option<i64> {
    Local
        .from_local_datetime(&day.and_hms_opt(0, 0, 0)?)
        .earliest()
        .map(|at| at.timestamp_millis())
}

/// The local day of a millisecond instant; None when it is out of range.
fn local_day(ms: i64) -> Option<NaiveDate> {
    DateTime::from_timestamp_millis(ms).map(|at| at.with_timezone(&Local).date_naive())
}

/// Each chat file that holds an ask of `chats` (see `ChatAsk::ask`), read for its carried asks on its own
/// thread: the file's plain path and the thread reading it. No other file of the chat folder is opened.
fn read_records(chats: &[ChatAsk]) -> Vec<(String, std::thread::JoinHandle<Result<Vec<AskRecord>>>)> {
    let files: BTreeSet<String> = chats
        .iter()
        .filter(|chat| chat.ask)
        .map(|chat| plain(Path::new(&chat.file)))
        .collect();
    files
        .into_iter()
        .map(|file| {
            let path = PathBuf::from(&file);
            (file, std::thread::spawn(move || recorded_asks(&path)))
        })
        .collect()
}

/// The daemon's lane rows, or the reason it gave no answer.
async fn daemon_rows(paths: &DaemonPaths) -> Result<Vec<LaneRow>, String> {
    if frank_daemon_control::daemon_spawn::probe(&paths.socket()).await.is_none() {
        return Err(not_answering(paths));
    }
    // The same bound `frank status` reads the lanes under; a timeout at that bound is no answer.
    let limit = lane_read_limit(frank_daemon_control::awake::call_limit());
    lanes_with_hello(&paths.socket(), Some(limit))
        .await
        .map(|(_, rows)| rows)
        .map_err(|error| {
            if error == frank_rpc::host::CALL_TIMED_OUT && at_lane_read_limit(limit) {
                "no answer within 5s".to_owned()
            } else {
                error
            }
        })
}

/// The archive's workspace name for `project`: the session folder `default_session_dir` names it.
fn workspace_name(project: &Path) -> String {
    default_session_dir(&project.to_string_lossy(), Path::new(""))
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// The git repository the installed build is checked against: `update.repo` resolved as
/// `status_facts::git_verdict` resolves it, or the project when `update.repo` is empty.
fn repo_of(update: &UpdateSettings, agent_dir: &Path, project: &Path) -> Option<PathBuf> {
    if update.repo.is_empty() {
        return Some(project.to_path_buf());
    }
    frank_fs::path_utils::resolve_under(agent_dir, update.repo.trim(), "", "update.repo").ok()
}

/// Whether a landed commit is in the installed build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Contained {
    Yes,
    No,
    Unknown,
}

impl Contained {
    fn cell(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
        }
    }

    fn json(self) -> Value {
        match self {
            Self::Yes => json!(true),
            Self::No => json!(false),
            Self::Unknown => Value::Null,
        }
    }
}

/// Each landed commit's containment in the installed build, from two git calls: `rev-list` of the
/// installed build lists its ancestors, and `cat-file --batch-check` names each landed sha's full commit.
/// A landed sha is contained when the commit it names is an ancestor of the installed build; a sha that
/// is missing, ambiguous or not a commit is unknown, as is every sha when a git call fails or there is no
/// repo or installed build.
fn containment(
    landed: &BTreeSet<&str>,
    repo: Option<&Path>,
    installed: Option<&str>,
) -> BTreeMap<String, Contained> {
    let unknown = || landed.iter().map(|sha| ((*sha).to_owned(), Contained::Unknown)).collect();
    let (Some(repo), Some(installed)) = (repo, installed) else {
        return unknown();
    };
    if landed.is_empty() {
        return unknown();
    }
    let listed = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-list", installed])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let ancestors: BTreeSet<String> = match listed {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect(),
        _ => return unknown(),
    };
    let Ok(mut child) = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return unknown();
    };
    let Some(mut stdin) = child.stdin.take() else {
        return unknown();
    };
    let input: String = landed.iter().map(|sha| format!("{sha}\n")).collect();
    // Written from its own thread: git answers while it reads, so a full stdout pipe cannot block the write.
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output();
    let written = writer.join();
    let output = match (output, written) {
        (Ok(output), Ok(Ok(()))) if output.status.success() => output,
        _ => return unknown(),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    landed
        .iter()
        .map(|sha| {
            let contained = match lines.next().and_then(commit_sha) {
                Some(full) if ancestors.contains(full) => Contained::Yes,
                Some(_) => Contained::No,
                None => Contained::Unknown,
            };
            ((*sha).to_owned(), contained)
        })
        .collect()
}

/// The full sha a `cat-file --batch-check=%(objectname) %(objecttype)` line names, when the line is a
/// commit: `<40 hex> commit`. `missing`, `ambiguous` and other object types give None.
fn commit_sha(line: &str) -> Option<&str> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let &[sha, kind] = fields.as_slice() else {
        return None;
    };
    (kind == "commit" && sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// A landed commit's verdict; a commit never checked reads as unknown.
fn verdict(contained: &BTreeMap<String, Contained>, sha: &str) -> Contained {
    contained.get(sha).copied().unwrap_or(Contained::Unknown)
}

/// The daemon's rows, found by transcript (the `.zst`-less path of the session file) and by lane id.
struct Index<'a> {
    by_id: BTreeMap<&'a str, &'a LaneRow>,
    by_transcript: BTreeMap<String, Vec<&'a LaneRow>>,
}

impl<'a> Index<'a> {
    fn new(rows: &'a [LaneRow]) -> Self {
        // A revive keeps its transcript under a new id, so rows can share one.
        let mut by_transcript: BTreeMap<String, Vec<&'a LaneRow>> = BTreeMap::new();
        for row in rows {
            if let Some(transcript) = row.transcript.as_deref() {
                by_transcript.entry(plain(Path::new(transcript))).or_default().push(row);
            }
        }
        Self {
            by_id: rows.iter().map(|row| (row.lane.as_str(), row)).collect(),
            by_transcript,
        }
    }

    /// The daemon's rows on a transcript: the runs of one lane, as revives left them.
    fn runs(&self, transcript: &str) -> &[&'a LaneRow] {
        self.by_transcript.get(transcript).map_or(&[][..], Vec::as_slice)
    }

    /// The daemon row of an archive lane: a live row on its transcript, else the row with its lane id,
    /// else any row on its transcript. A settled predecessor's row never beats the successor's id.
    fn of(&self, lane: &IssueLane) -> Option<&'a LaneRow> {
        let runs = self.runs(&lane.transcript);
        if let Some(running) = runs.iter().copied().find(|row| live(row)) {
            return Some(running);
        }
        lane.lane
            .as_deref()
            .and_then(|id| self.by_id.get(id).copied())
            .or(runs.first().copied())
    }
}

/// Whether a daemon row runs: its state is running, or it is held (it yielded while its children still run).
fn live(row: &LaneRow) -> bool {
    row.state == LaneState::Running || row.held
}

/// Whether a daemon row is a lane of `project` that runs now.
fn running_here(row: &LaneRow, project: &Path) -> bool {
    row.kind == RowKind::Lane && live(row) && row.project.as_deref().map(Path::new) == Some(project)
}

/// The ids a lane is known by, each once: its daemon row's, so a revive's running successor, the archive's, then
/// the other daemon rows' on its transcript. The archive keeps no row of a run whose transcript it has read under
/// a later one, so the daemon can be the only one to name it.
fn lane_ids<'a>(lane: &'a IssueLane, index: &Index<'a>) -> Vec<&'a str> {
    let daemon = index.of(lane).map(|row| row.lane.as_str());
    let others = index.runs(&lane.transcript).iter().copied().map(|row| row.lane.as_str());
    let mut ids: Vec<&'a str> = Vec::new();
    for id in daemon.into_iter().chain(lane.lane.as_deref()).chain(others) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// Whether an archive lane counts for `project`: its daemon row's project when the row names one; else its
/// repository, by its project root, when that is an existing absolute path; else its transcript has the
/// project's session folder as one whole component.
fn belongs(lane: &IssueLane, daemon: Option<&LaneRow>, project: &Path, workspace: &str) -> bool {
    if let Some(row_project) = daemon.and_then(|row| row.project.as_deref()) {
        return Path::new(row_project) == project;
    }
    match lane.repo.as_deref().map(Path::new) {
        Some(repo) if repo.is_absolute() && repo.exists() => project_root(repo).as_path() == project,
        _ => in_workspace(&lane.transcript, workspace),
    }
}

/// Whether `workspace` is one whole component of the transcript path.
fn in_workspace(transcript: &str, workspace: &str) -> bool {
    transcript.split('/').any(|part| part == workspace)
}

/// Whether an archive lane is a job of this project's chat: its transcript is in the chat's own session folder, or
/// the lane belongs to the project by `belongs`. A task the chat spawns counts wherever its repository is.
fn chat_lane(lane: &IssueLane, daemon: Option<&LaneRow>, project: &Path, workspace: &str, folder: &str) -> bool {
    Path::new(&lane.transcript).starts_with(folder) || belongs(lane, daemon, project, workspace)
}

/// A session file's path without a `.zst` ending.
fn plain(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    text.strip_suffix(".zst").unwrap_or(&text).to_owned()
}

/// An archive lane joined to its daemon row, when the daemon has one.
struct Joined<'a> {
    lane: &'a IssueLane,
    daemon: Option<&'a LaneRow>,
    /// The ids of its runs (see `lane_ids`).
    ids: Vec<&'a str>,
}

impl<'a> Joined<'a> {
    /// The daemon row when the lane runs (see `live`).
    fn running(&self) -> Option<&'a LaneRow> {
        self.daemon.filter(|row| live(row))
    }
}

/// The runs the table names, each id once. A `session:` row the daemon has a lane id for is that lane, not
/// another run.
fn run_ids(lanes: &[Joined]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for joined in lanes {
        for id in joined.ids.iter().filter(|id| joined.ids.len() == 1 || !is_session_row(id)) {
            if ids.iter().all(|known| known != id) {
                ids.push((*id).to_owned());
            }
        }
    }
    ids
}

/// Where an ask stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Done,
    PartLanded,
    Running,
    Stuck,
    Unread,
    NotStarted,
    Open,
    NoJob,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::PartLanded => "part landed, not finished",
            Self::Running => "running",
            Self::Stuck => "stuck",
            Self::Unread => "unread",
            Self::NotStarted => "not started",
            Self::Open => "open",
            Self::NoJob => "no job on record",
        }
    }
}

/// A row's state: its kind, and a reason when stuck.
#[derive(Clone, Debug)]
struct State {
    kind: Kind,
    reason: Option<String>,
}

impl State {
    fn of(kind: Kind) -> Self {
        Self { kind, reason: None }
    }

    fn stuck(reason: impl Into<String>) -> Self {
        Self { kind: Kind::Stuck, reason: Some(reason.into()) }
    }

    /// A row whose archive read failed: not stuck, its lanes were never read.
    fn unread() -> Self {
        Self { kind: Kind::Unread, reason: Some("the session archive could not be read".to_owned()) }
    }

    /// The state as the table prints it: the label, then `: reason` when stuck.
    fn text(&self) -> String {
        match &self.reason {
            Some(reason) => format!("{}: {reason}", self.kind.label()),
            None => self.kind.label().to_owned(),
        }
    }
}

/// Where one issue stands, from its lanes (newest start first) and the displayed landing's index.
/// Only qualifying branch work ahead of that landing can supersede it.
fn state_of(lanes: &[Joined], answered: bool, landed: Option<&(usize, Landed)>, archive_read: bool) -> State {
    if lanes.is_empty() {
        return if archive_read { State::of(Kind::NotStarted) } else { State::unread() };
    }
    let running: Vec<&LaneRow> = lanes.iter().filter_map(|joined| joined.running()).collect();
    if let Some(newest) = running.first() {
        return if running.iter().any(|row| !row.stalled) {
            State::of(Kind::Running)
        } else {
            State::stuck(format!("{} stopped responding", newest.lane))
        };
    }
    let unlanded = landed.map_or(lanes, |(at, _)| &lanes[..*at]);
    let deciding = unlanded.iter().map(|joined| joined.lane).find(|lane| {
        lane.branch && !matches!(lane.outcome.as_deref(), Some("read-only" | "verdict" | "merged-by-parent"))
    });
    if landed.is_some() && deciding.is_none() {
        return State::of(Kind::PartLanded);
    }
    if !answered && lanes.iter().any(|joined| joined.lane.lane.is_none() || joined.lane.outcome.as_deref() == Some("running")) {
        return State::stuck("state unknown, the daemon did not answer");
    }
    let outcome = deciding.unwrap_or(lanes[0].lane).outcome.as_deref();
    let reason = unlanded_reason(outcome, landed.is_some());
    if landed.is_some() {
        State::stuck(format!("newer work: {reason}"))
    } else {
        State::stuck(reason)
    }
}

/// An issue's state: done when GitHub closed it completed; else the lanes decide (`state_of`).
fn issue_state(
    issue: &Issue,
    lanes: &[Joined],
    answered: bool,
    landed: Option<&(usize, Landed)>,
    archive_read: bool,
) -> State {
    if !issue.open && issue.completed {
        return State::of(Kind::Done);
    }
    state_of(lanes, answered, landed, archive_read)
}

/// Whether a linked job ended with its report and left no branch work unlanded: yielded, read-only, a verdict, or
/// pushed elsewhere with no branch. A job with no recorded outcome, or blocked, failed, cancelled or ready, is not.
fn settled(lanes: &[Joined]) -> bool {
    lanes.iter().all(|joined| match joined.lane.outcome.as_deref() {
        Some("yielded" | "last-message" | "read-only" | "verdict") => true,
        Some("pushed-elsewhere") => !joined.lane.branch,
        _ => false,
    })
}

/// Whether every linked job's deliverable is something other than code: a research, vault or verify job's report is
/// its finished work, so it needs no landing. A lane with no recorded deliverable kind is not counted.
fn not_code(lanes: &[Joined]) -> bool {
    !lanes.is_empty()
        && lanes.iter().all(|joined| {
            matches!(joined.lane.deliverable_kind.as_deref(), Some(kind) if kind != "code")
        })
}

/// Whether every linked job was research or review: no writer ran, so a build request has not been built.
fn research_only(lanes: &[Joined]) -> bool {
    lanes.iter().all(|joined| matches!(joined.lane.outcome.as_deref(), Some("read-only" | "verdict" | "yielded" | "last-message")))
}

/// Whether any sentence of the ask opens with a verb asking for a change to be built, after the polite lead-ins
/// (`can we`, `please`...). The ask's start, each line's start, and the start after `.`, `!` or `?` and whitespace
/// count, so text pasted ahead of a request does not hide it. Only such a request is held back when research alone
/// ran: a question about research is done when answered.
fn asks_a_build(text: &str) -> bool {
    let mut starts = vec![text];
    let mut rest = text;
    while let Some(at) = rest.find(|c: char| matches!(c, '\n' | '.' | '!' | '?')) {
        let after = &rest[at + 1..];
        if rest[at..].starts_with('\n') || after.starts_with(char::is_whitespace) {
            starts.push(after);
        }
        rest = after;
    }
    starts.into_iter().any(opening_build_verb)
}

/// Whether the text's first verb, after the polite lead-ins, asks for a change to be built.
fn opening_build_verb(text: &str) -> bool {
    const LEAD_INS: [&str; 10] = ["also ", "please ", "can we ", "could we ", "can you ", "could you ", "we need to ", "let's ", "ok ", "we should "];
    const BUILD_VERBS: [&str; 12] = ["build", "implement", "fix", "ship", "land", "merge", "patch", "write", "add", "change", "make", "deploy"];
    let mut rest = text.trim().to_lowercase();
    while let Some(lead) = LEAD_INS.iter().find(|lead| rest.starts_with(**lead)) {
        rest = rest[lead.len()..].to_owned();
    }
    let verb = rest.split(|c: char| !c.is_alphabetic()).next().unwrap_or("");
    BUILD_VERBS.contains(&verb)
}

/// A chat ask's state, first match wins: done when its record is done; the lanes' state when a job runs; the record's
/// stop; done when a reply answered it and every linked job ended with its report (`settled`), unless the ask asks for
/// a build that only research ran (`asks_a_build`); the lanes' state when a job is linked; done when a reply answered
/// it (`ChatRow::answered`); else no job on record.
fn chat_state(
    row: &ChatRow,
    lanes: &[Joined],
    landed: Option<&(usize, Landed)>,
    answered: bool,
    asks_read: bool,
    todos: &[TodoItem],
) -> State {
    if row.record.as_ref().is_some_and(|record| record.phase == AskPhase::Done) {
        return State::of(Kind::Done);
    }
    if lanes.iter().any(|joined| joined.running().is_some()) {
        return state_of(lanes, answered, landed, asks_read);
    }
    if let Some(record) = &row.record {
        let note = record.note.clone();
        match record.phase {
            AskPhase::Waiting => return State::stuck("waiting for your answer"),
            AskPhase::Paused => return State::stuck(note.unwrap_or_else(|| "paused".to_owned())),
            AskPhase::Blocked => return State::stuck(note.unwrap_or_else(|| "blocked".to_owned())),
            AskPhase::Open | AskPhase::Done => {}
        }
    }
    let quoting = todo_quoting(&row.text, todos);
    if let Some(item) = quoting.iter().copied().find(|item| !is_open(item.status)) {
        match item.status {
            TodoStatus::Completed => return State::of(Kind::Done),
            TodoStatus::Blocked => return State::stuck(item.blocker.clone().unwrap_or_else(|| "blocked".to_owned())),
            TodoStatus::Abandoned => return State::stuck("abandoned in the to-do list"),
            TodoStatus::Pending | TodoStatus::InProgress => {}
        }
    }
    if !lanes.is_empty()
        && landed.is_none()
        && settled(lanes)
        && !(asks_a_build(&row.text) && research_only(lanes))
        && (row.answered || not_code(lanes))
    {
        return State::of(Kind::Done);
    }
    if !lanes.is_empty() {
        return state_of(lanes, answered, landed, asks_read);
    }
    if !asks_read {
        State::unread()
    } else if row.answered {
        State::of(Kind::Done)
    } else if row.record.is_some() {
        // The record is still open (a done one returned above): the ask is not answered, and it is not "no job".
        State::of(Kind::Open)
    } else if quoting.iter().any(|item| is_open(item.status)) {
        State::of(Kind::NotStarted)
    } else {
        State::of(Kind::NoJob)
    }
}

/// The reason an unlanded lane's archive outcome gives, without denying a prior landing.
fn unlanded_reason(outcome: Option<&str>, newer: bool) -> &'static str {
    match outcome {
        Some("ready") => "ready, not landed",
        Some("blocked") => "blocked",
        Some("failed") => "failed",
        Some("cancelled") => "cancelled",
        Some("budget") => "ran out of budget",
        Some("merged-by-parent") => "merged by its lead, not landed",
        Some("pushed-elsewhere") => "pushed, not landed",
        _ if newer => "ended without landing",
        _ => "ended, nothing landed",
    }
}

/// One row of the table: an issue, or a chat ask in the user's words.
struct Ask {
    /// The issue the row is; None for a chat ask.
    issue: Option<Issue>,
    /// What a person quotes: `#<number>` for an issue, the lowest `user_asks` id for a chat ask; None when a chat
    /// ask has no row.
    id: Option<String>,
    /// The issue's title, or the chat ask's words.
    text: String,
    state: State,
    /// The date the row was asked: an issue's `(last <date>)`, or a chat ask's day.
    asked: Option<NaiveDate>,
    /// The instant that orders the table, newest first: a chat ask's time, or an issue's later of its creation and
    /// its `(last <date>)` day.
    at_ms: i64,
    started_ms: Option<i64>,
    landed: Option<Landed>,
    lanes: Vec<String>,
    cost_nano: Option<i64>,
}

/// The landing a row shows: the newest landed lane, with its time and whether the build has it.
struct Landed {
    sha: String,
    at_ms: Option<i64>,
    installed: Contained,
}

/// A chat ask before its state: his newest words, when he typed them, the `user_asks` rows that hold its messages, and
/// the carried record those words stand for.
struct ChatRow {
    text: String,
    asked_ms: i64,
    asks: BTreeSet<i64>,
    /// Whether a reply answered the ask: its newest message is answered (`ChatAsk::answered`), every row of `asks` is
    /// done, and no carried record says work is left.
    answered: bool,
    record: Option<AskRecord>,
}

/// What the chats' records say of one set of words.
struct Carried<'a> {
    /// The words of the ask they are: the ask their record joined, else their own.
    ask: String,
    /// That ask's record; None when the record they joined is not there.
    record: Option<&'a AskRecord>,
}

/// The key of `text` among the chat asks: texts that differ only in case or whitespace are the same words, as the
/// daemon's `frank_runtime::ask::same_text` has it.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ").to_lowercase()
}

/// The record that says how `record`, an ask of `chat`, stands: the one it joined, through every join, else itself.
/// None when a joined ask is not in the chat. The walk stops after as many steps as the chat has asks, so a circle of
/// joins gives None too.
fn standing<'a>(chat: &'a [AskRecord], record: &'a AskRecord) -> Option<&'a AskRecord> {
    let mut at = record;
    for _ in 0..=chat.len() {
        let Some(joined) = at.note.as_deref().and_then(|note| note.strip_prefix(JOINED_NOTE)) else {
            return Some(at);
        };
        at = chat.iter().find(|ask| ask.id == joined)?;
    }
    None
}

/// The chats' carried asks by their words, the plan's left out. The record changed last speaks for its words.
fn carried_asks(records: &BTreeMap<String, Vec<AskRecord>>) -> BTreeMap<String, Carried<'_>> {
    let mut newest: BTreeMap<String, (&[AskRecord], &AskRecord)> = BTreeMap::new();
    for chat in records.values() {
        for record in chat.iter().filter(|record| record.plan.is_none()) {
            let known = newest.entry(words(&record.goal.objective)).or_insert((chat.as_slice(), record));
            if record.updated_ms >= known.1.updated_ms {
                *known = (chat.as_slice(), record);
            }
        }
    }
    newest
        .into_iter()
        .map(|(said, (chat, record))| {
            let record = standing(chat, record);
            let ask = record.map_or_else(|| said.clone(), |record| words(&record.goal.objective));
            (said, Carried { ask, record })
        })
        .collect()
}

/// The chat rows since the start date, newest first. A row is the ask messages (`ChatAsk::ask`) with the same words
/// (see `words`), so a repeat in the same words shares one row. Messages with other words keep their own rows, even
/// when one `user_asks` row holds them all, or when a record joined their words to another ask; then the state is that
/// ask's, through the join (`standing`). A joined record never gives a row its words or its time (`JOINED_NOTE`). A
/// carried ask with no message is a row too, when its chat file holds an ask message (`read_records`). A row has the
/// `user_asks` ids of every message in it, and the record its words stand for, so a record of other words never speaks
/// for it.
fn chat_rows(chats: Vec<ChatAsk>, records: &BTreeMap<String, Vec<AskRecord>>, since: Option<i64>) -> Vec<ChatRow> {
    let Some(since) = since else {
        return Vec::new();
    };
    let carried = carried_asks(records);
    // A typed message that is no ask (`ChatAsk::ask`), such as an acknowledgement, gives no row, even when a
    // carried record exists for its words: an acknowledgement asks for nothing.
    let not_asks: BTreeSet<String> = chats.iter().filter(|chat| !chat.ask).map(|chat| words(&chat.text)).collect();
    let ask_of = |said: &str| carried.get(said).map_or(said, |known| known.ask.as_str()).to_owned();
    // Each row by its words.
    let mut rows: BTreeMap<String, ChatRow> = BTreeMap::new();
    // The messages come newest first, so the first one of a row has its newest time. A message is keyed by its own
    // words, not by its `user_asks` rows: one of those can hold messages that say different things.
    for chat in chats.into_iter().filter(|chat| chat.ask) {
        let row = rows.entry(words(&chat.text)).or_insert_with(|| ChatRow {
            text: chat.text,
            asked_ms: chat.asked_ms,
            asks: BTreeSet::new(),
            answered: chat.answered,
            record: None,
        });
        // An older message does not say whether the ask was answered when no `user_asks` row holds it, or only rows
        // that hold a newer message of this row too.
        row.answered &= chat.answered || chat.asks.iter().all(|ask| row.asks.contains(ask));
        row.asks.extend(chat.asks);
    }
    let by_words: BTreeSet<String> = rows.keys().cloned().collect();
    // A joined record is its target's, so it gives no row its words or its time (`JOINED_NOTE`).
    let asked = records
        .values()
        .flatten()
        .filter(|record| record.plan.is_none() && record.created_ms >= since)
        .filter(|record| !record.note.as_deref().is_some_and(|note| note.starts_with(JOINED_NOTE)));
    for record in asked {
        let said = words(&record.goal.objective);
        if not_asks.contains(&said) {
            continue;
        }
        // The time of a message is its own; a record dates only words that no message has.
        let typed = by_words.contains(&said);
        // The row of the message that holds these words, when one does; else the row of the ask they stand for.
        let ask = if typed { said } else { ask_of(&said) };
        let row = rows.entry(ask).or_insert_with(|| ChatRow {
            text: record.goal.objective.clone(),
            asked_ms: record.created_ms,
            asks: BTreeSet::new(),
            answered: false,
            record: None,
        });
        if !typed && record.created_ms > row.asked_ms {
            row.text = record.goal.objective.clone();
            row.asked_ms = record.created_ms;
        }
    }
    let mut rows: Vec<ChatRow> = rows.into_values().collect();
    for row in &mut rows {
        row.record = carried.get(&words(&row.text)).and_then(|known| known.record).cloned();
        row.answered &= row.record.as_ref().is_none_or(|record| record.phase == AskPhase::Done);
    }
    rows.sort_by_key(|row| Reverse(row.asked_ms));
    rows
}

/// The main chat's to-do items, in list order, and a note when its list could not be read.
fn read_todos(agent_dir: &Path) -> (Vec<TodoItem>, Option<String>) {
    match TodoStore::load_file(&root_todo_path(agent_dir)) {
        Ok(list) => (
            list.map_or_else(Vec::new, |store| store.phases().iter().flat_map(|phase| phase.tasks.clone()).collect()),
            None,
        ),
        Err(error) => (Vec::new(), Some(format!("the main chat's to-do list could not be read: {error:#}"))),
    }
}

/// The to-do item that quotes an ask, when its state decides: a completed, blocked or abandoned item. A quote is a
/// double-quoted fragment of the item of at least `QUOTE_MIN` characters that the ask contains, or the item contains the
/// whole ask. An open item decides nothing, so it is not returned.
fn todo_quoting<'a>(text: &str, todos: &'a [TodoItem]) -> Vec<&'a TodoItem> {
    const QUOTE_MIN: usize = 16;
    let asked = words(text);
    if asked.chars().count() < QUOTE_MIN {
        return Vec::new();
    }
    todos
        .iter()
        .filter(|item| {
            words(&item.content).contains(&asked)
                || item.content.split('"').skip(1).step_by(2).any(|quote| quote_in(&asked, quote, QUOTE_MIN))
        })
        .collect()
}

/// Whether a double-quoted part of a to-do item is in the ask. An elided quote (`...`, `…`) is in it when every part
/// is, and the parts together have at least `min` characters, so one short shared part cannot match alone.
fn quote_in(asked: &str, quote: &str, min: usize) -> bool {
    let parts: Vec<String> = quote
        .split("...")
        .flat_map(|part| part.split('…'))
        .map(words)
        .filter(|part| !part.is_empty())
        .collect();
    parts.iter().map(|part| part.chars().count()).sum::<usize>() >= min && parts.iter().all(|part| asked.contains(part.as_str()))
}

/// Whether a to-do item is still open (pending or in progress). Every status is named, so a new one must be decided.
fn is_open(status: TodoStatus) -> bool {
    match status {
        TodoStatus::Pending | TodoStatus::InProgress => true,
        TodoStatus::Completed | TodoStatus::Blocked | TodoStatus::Abandoned => false,
    }
}

/// Everything one row is built from: the daemon's rows, the tree costs, and the containment verdicts.
struct Board<'a> {
    index: Index<'a>,
    rows: &'a [LaneRow],
    costs: &'a [TreeCost],
    contained: BTreeMap<String, Contained>,
    answered: bool,
    lanes_read: bool,
    costs_read: bool,
    asks_read: bool,
    /// The main chat's to-do items, in list order.
    todos: &'a [TodoItem],
}

/// What a row's lanes give: its state and the columns the lanes fill.
struct Facts {
    state: State,
    started_ms: Option<i64>,
    landed: Option<Landed>,
    lanes: Vec<String>,
    cost_nano: Option<i64>,
}

impl Board<'_> {
    /// A row's facts from its lanes. `decide` gives the state from the lanes (newest start first) and the landing the
    /// row shows: the newest landed lane's, with its place among the lanes.
    fn facts(
        &self,
        found: &[&IssueLane],
        decide: impl FnOnce(&[Joined], Option<&(usize, Landed)>) -> State,
    ) -> Facts {
        let mut lanes: Vec<Joined> = found
            .iter()
            .map(|&lane| Joined { lane, daemon: self.index.of(lane), ids: lane_ids(lane, &self.index) })
            .collect();
        lanes.sort_by_key(|joined| Reverse(joined.lane.started_ms));
        let landed = lanes.iter().enumerate().find_map(|(at, joined)| {
            joined.lane.landed_sha.as_deref().map(|sha| {
                (
                    at,
                    Landed {
                        sha: sha.to_owned(),
                        at_ms: joined.lane.landed_at_ms,
                        installed: verdict(&self.contained, sha),
                    },
                )
            })
        });
        let state = decide(&lanes, landed.as_ref());
        Facts {
            state,
            started_ms: lanes.iter().filter_map(|joined| joined.lane.started_ms).min(),
            landed: landed.map(|(_, landing)| landing),
            lanes: run_ids(&lanes),
            cost_nano: if self.costs_read {
                issue_cost(&lanes, self.costs, &self.index, self.rows)
            } else {
                None
            },
        }
    }

    /// The row of an issue, with the lanes of `found`.
    fn issue_row(&self, issue: Issue, found: &[&IssueLane]) -> Ask {
        let facts = self.facts(found, |lanes, landed| {
            issue_state(&issue, lanes, self.answered, landed, self.lanes_read)
        });
        let asked = asked_last(&issue.body);
        let at_ms = asked
            .and_then(local_start)
            .map_or(issue.created_ms, |day| day.max(issue.created_ms));
        Ask {
            id: Some(format!("#{}", issue.number)),
            text: issue.title.clone(),
            state: facts.state,
            asked,
            at_ms,
            started_ms: facts.started_ms,
            landed: facts.landed,
            lanes: facts.lanes,
            cost_nano: facts.cost_nano,
            issue: Some(issue),
        }
    }

    /// The row of a chat ask, with the lanes of `found`.
    fn chat_row(&self, row: ChatRow, found: &[&IssueLane]) -> Ask {
        let facts = self.facts(found, |lanes, landed| {
            chat_state(&row, lanes, landed, self.answered, self.asks_read, self.todos)
        });
        Ask {
            id: row.asks.first().map(i64::to_string),
            text: row.text.clone(),
            state: facts.state,
            asked: local_day(row.asked_ms),
            at_ms: row.asked_ms,
            started_ms: facts.started_ms,
            landed: facts.landed,
            lanes: facts.lanes,
            cost_nano: facts.cost_nano,
            issue: None,
        }
    }
}

/// One lane's spend in nano-USD, as the archive has it and as its daemon row has it.
struct Spend {
    /// The lane's session file, without a `.zst` ending; empty when no record names it.
    transcript: String,
    archived: i64,
    /// None when the daemon has no row for the lane; 0 when its row has no cost, as a revive's starts.
    daemon: Option<i64>,
}

impl Spend {
    fn on(transcript: String) -> Self {
        Self { transcript, archived: 0, daemon: None }
    }
}

/// The cost in nano-USD of an issue's lanes: the distinct lanes of their trees, with the spend on each
/// transcript counted once. A daemon row has its own run's spend (`cost_micros` × 1000), and the daemon keeps
/// the rows of a lane's earlier runs while it keeps the newest. The archive has one row with the cost of the
/// whole transcript up to where it read. So a transcript costs the larger of its archive rows' sum and its
/// runs' sum, each run at its daemon cost, or its archive cost with no daemon row: a revive the archive has not
/// read yet is added to the runs before it, and one it has read is not added again. A daemon row with no cost
/// is a run at 0, since the archive cost on its lane can be the earlier runs'. A daemon row joins the tree when
/// its own lane or a parent in its chain is in the tree. None with no lanes.
fn issue_cost(lanes: &[Joined], costs: &[TreeCost], index: &Index, rows: &[LaneRow]) -> Option<i64> {
    if lanes.is_empty() {
        return None;
    }
    let mut members: BTreeMap<String, Spend> = BTreeMap::new();
    for joined in lanes {
        for id in &joined.ids {
            members.entry((*id).to_owned()).or_insert_with(|| Spend::on(joined.lane.transcript.clone()));
        }
    }
    let roots: BTreeSet<String> = members.keys().cloned().collect();
    for cost in costs.iter().filter(|cost| roots.contains(&cost.root)) {
        members
            .entry(cost.lane.clone())
            .or_insert_with(|| Spend::on(cost.transcript.clone()))
            .archived = cost.cost_nano;
    }
    for row in rows {
        if reaches(row, &members, index) {
            let transcript = row.transcript.as_deref().map_or_else(String::new, |path| plain(Path::new(path)));
            members.entry(row.lane.clone()).or_insert_with(|| Spend::on(transcript)).daemon =
                Some(row.cost_micros.unwrap_or(0) as i64 * 1000);
        }
    }
    // Each transcript's archive sum and its runs' sum. A `session:` row is the archive's read, not a run.
    let mut transcripts: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for (id, spend) in &members {
        let key = if spend.transcript.is_empty() { id.as_str() } else { spend.transcript.as_str() };
        let (archived, runs) = transcripts.entry(key).or_default();
        *archived += spend.archived;
        if !is_session_row(id) {
            *runs += spend.daemon.unwrap_or(spend.archived);
        }
    }
    Some(transcripts.values().map(|&(archived, runs)| archived.max(runs)).sum())
}

/// Whether a daemon row is in the tree: its own lane or a lane up its parent chain is a member.
/// The walk stops after as many steps as there are daemon rows, so a parent cycle cannot loop.
fn reaches(row: &LaneRow, members: &BTreeMap<String, Spend>, index: &Index) -> bool {
    let mut lane = row;
    for _ in 0..=index.by_id.len() {
        if members.contains_key(&lane.lane) {
            return true;
        }
        let Some(parent) = lane.parent.as_deref() else {
            return false;
        };
        if members.contains_key(parent) {
            return true;
        }
        let Some(next) = index.by_id.get(parent).copied() else {
            return false;
        };
        lane = next;
    }
    false
}

/// Why an archive read gave no value: the deadline when the read tripped, else the error.
fn read_reason(error: &anyhow::Error, tripped: &AtomicBool) -> String {
    if tripped.load(Ordering::Relaxed) {
        "archive read interrupted at the 2s deadline".to_owned()
    } else {
        format!("{error:#}")
    }
}

/// The latest valid `YYYY-MM-DD` after `(last ` in the issue body; None when there is none.
fn asked_last(body: &str) -> Option<NaiveDate> {
    body.match_indices("(last ")
        .filter_map(|(at, _)| body.get(at + 6..at + 16))
        .filter_map(|text| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
        .max()
}

/// A millisecond instant as local `27 Dec 15:44`, or `-` when it is out of range.
fn local_time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map_or_else(|| "-".to_owned(), |at| at.with_timezone(&Local).format("%d %b %H:%M").to_string())
}

/// Nano-USD as `$12.34`.
fn dollars(nano: i64) -> String {
    format!("${:.2}", nano as f64 / 1e9)
}

/// The ask column: `#<number> <text>` for an issue, the words alone for a chat ask, the whitespace folded to one line
/// and cut to 48 characters with `…` when longer.
fn ask_cell(number: Option<i64>, text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<&str>>().join(" ");
    let cell = match number {
        Some(number) => format!("#{number} {flat}"),
        None => flat,
    };
    if cell.chars().count() <= 48 {
        cell
    } else {
        format!("{}…", cell.chars().take(47).collect::<String>())
    }
}

impl Ask {
    fn cells(&self) -> Vec<String> {
        let landed = match &self.landed {
            None => "-".to_owned(),
            Some(landed) => match landed.at_ms {
                Some(ms) => format!("{} {}", local_time(ms), short8(&landed.sha)),
                None => short8(&landed.sha),
            },
        };
        vec![
            self.id.clone().unwrap_or_else(|| "-".to_owned()),
            ask_cell(self.issue.as_ref().map(|issue| issue.number), &self.text),
            self.asked.map_or("-".to_owned(), |date| date.format("%d %b").to_string()),
            self.state.text(),
            self.started_ms.map_or("-".to_owned(), local_time),
            landed,
            self.landed.as_ref().map_or("-", |landed| landed.installed.cell()).to_owned(),
            self.cost_nano.map_or("-".to_owned(), dollars),
        ]
    }
}

/// The headline: the milestone, its row count and each state's count (every row) and the installed
/// build. The counts add up to the rows.
fn summary(milestone: &str, installed: Option<&str>, asks: &[Ask]) -> String {
    let count = |kind: Kind| asks.iter().filter(|ask| ask.state.kind == kind).count();
    format!(
        "{milestone}: {} asks: {} done, {} part landed, {} running, {} stuck, {} unread, {} not started, {} open, {} no job on record; installed build {}",
        asks.len(),
        count(Kind::Done),
        count(Kind::PartLanded),
        count(Kind::Running),
        count(Kind::Stuck),
        count(Kind::Unread),
        count(Kind::NotStarted),
        count(Kind::Open),
        count(Kind::NoJob),
        installed.map_or_else(|| "unknown".to_owned(), short8),
    )
}

/// The json form: the milestone, the installed build, the notes and one entry per row, every row included.
fn json_out(milestone: &str, installed: Option<&str>, notes: &[String], asks: &[Ask]) -> Value {
    json!({
        "milestone": milestone,
        "installed": installed,
        "note": (!notes.is_empty()).then(|| notes.join("; ")),
        "asks": asks.iter().map(|ask| json!({
            "id": ask.id,
            "issue": ask.issue.as_ref().map(|issue| issue.number),
            "title": ask.text,
            "issueState": ask.issue.as_ref().map(|issue| if issue.open { "OPEN" } else { "CLOSED" }),
            "askedLast": ask.asked.map(|date| date.to_string()),
            "state": ask.state.kind.label(),
            "reason": ask.state.reason,
            "startedMs": ask.started_ms,
            "landedSha": ask.landed.as_ref().map(|landed| landed.sha.as_str()),
            "landedAtMs": ask.landed.as_ref().and_then(|landed| landed.at_ms),
            "installed": ask.landed.as_ref().map_or(Value::Null, |landed| landed.installed.json()),
            "costNano": ask.cost_nano,
            "lanes": ask.lanes,
        })).collect::<Vec<_>>(),
    })
}
