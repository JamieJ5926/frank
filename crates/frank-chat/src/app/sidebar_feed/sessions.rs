//! v2's session listings as old Frank's Sessions tab snapshot: the chat's own session store,
//! newest activity first. Model, cost and outcome come from the metrics index. The daemon
//! subtitle follows whether this chat's daemon socket accepts a connection.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;

use frank_ai::catalog::USER_MODELS_FILE;
use frank_archive::metrics;
use frank_archive::metrics::query::{Filter, GroupBy, Report};
use frank_chat_state::state::session_listings;
use frank_panel_wire::{SessionPhase, SessionRowView};
use frank_session::session::SessionListing;
use frank_settings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::panel::PanelDesign;
use chrono::Utc;
use frank_sidebar::session_source;
use frank_sidebar::{
    DaemonAvailability, RowSource, SessionActivity, SessionRow, SessionSnapshot,
};

use super::super::Ui;
use crate::state::sidebar::RecentInput;
use crate::tab_mode::activity;

#[derive(Clone)]
pub(crate) struct Facts {
    pub(crate) model: String,
    pub(crate) cost: Option<f64>,
    pub(crate) tokens: Option<u64>,
    pub(crate) outcome: Option<String>,
}

struct Held {
    at: Instant,
    signature: String,
    facts: HashMap<String, Facts>,
    daemon: DaemonAvailability,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// Signalled when a daemon probe stores its answer in HELD, so an idle chat publishes it.
static PROBE_ANSWERED: Notify = Notify::const_new();

/// Waits until a daemon probe has stored its answer. The publish reads HELD only when it runs, and
/// nothing else announces the answer on an idle chat.
pub(crate) async fn probe_answered() {
    PROBE_ANSWERED.notified().await;
}

pub(super) fn publish(ui: &Ui<'_>) {
    // The chat's own phase, newer than the feed, says whether its session has an open turn. The feed
    // says whether it waits when it has the row: a question picker stays with the chat after a switch,
    // and a mirroring chat is never told of the question. With no row (the daemon does not hold the
    // session, as with `chat.placement = "outside"`), the chat's own phase is all that says it.
    // Under redesign a row with `asking` set waits whatever its phase, the chat's own included: an
    // `ask` returns at once, so its question stays open after the turn ends. Classic has no waiting
    // mark and would draw it as running.
    let marks_asking = ui.state.sidebar.design == PanelDesign::Redesign;
    let own = ui
        .document
        .as_ref()
        .and_then(|document| Some((document.session.id.as_deref()?, document.session.state)));
    let (listings, loaded, read_failed) = listings(ui);
    let ids: Vec<String> = listings.iter().map(|listing| listing.id.clone()).collect();
    let (facts, probed) = held(ui, &ids);
    // The probe has not answered until `probed` is set: the tab shows its loading state until then.
    let loaded = loaded && probed.is_some();
    let daemon = probed.unwrap_or_default();
    let feed = ui.chat.feed();
    let rows = merged_rows(
        &listings,
        feed.as_deref().and_then(|feed| feed.sessions.as_deref()).unwrap_or_default(),
        own,
        marks_asking,
        &facts,
    );
    session_source::publish_host(SessionSnapshot {
        rows,
        daemon,
        loaded,
        read_failed,
    });
}

/// The Sessions rows of a directory's listing, newest first. Each row takes the daemon feed's activity
/// (`own` is the chat's own phase, when a chat runs), its tokens, and the metrics `facts` for the rest.
/// The docked chat and the `--tab` host both build their rows here.
pub(crate) fn merged_rows(
    listings: &[SessionListing],
    feed: &[SessionRowView],
    own: Option<(&str, SessionPhase)>,
    marks_asking: bool,
    facts: &HashMap<String, Facts>,
) -> Vec<SessionRow> {
    // The chat's project is its working directory, the path Agents names a lane's project by. A session's
    // directory name cannot give it back (`/work/frank` and `/work-frank` encode alike), and headers record none.
    let project = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The repository folder of the chat's directory, named once here: every local row carries it.
    let repo_dir = if project.is_empty() {
        String::new()
    } else {
        frank_rpc::project::project_root(Path::new(&project)).to_string_lossy().into_owned()
    };
    let phases: HashMap<&str, (SessionPhase, bool, Option<u64>)> = feed
        .iter()
        .map(|view| (view.id.as_str(), (view.state, view.asking, view.tokens)))
        .collect();
    listings
        .iter()
        .map(|listing| {
            let view = phases.get(listing.id.as_str()).copied();
            let fed = view.map(|(phase, ..)| activity(phase));
            let shown = match own {
                _ if marks_asking && view.is_some_and(|(_, asking, _)| asking) => {
                    SessionActivity::Waiting
                }
                Some((id, phase)) if id == listing.id => match fed {
                    _ if !phase.is_active() => activity(phase),
                    Some(SessionActivity::Waiting) => SessionActivity::Waiting,
                    Some(_) => SessionActivity::Working,
                    None => activity(phase),
                },
                _ => fed.unwrap_or_default(),
            };
            let tokens = view.and_then(|(.., tokens)| tokens);
            row(listing, shown, facts.get(&listing.id), tokens, &project, &repo_dir)
        })
        .collect()
}

/// The sidebar's Recent rows: `listings(ui)` in its newest-first order, each session's age from
/// `cmd_session::age` and this session's id from the document. `fill_recent` puts this session
/// first and caps the list.
pub(super) fn publish_recent(ui: &mut Ui<'_>) {
    let now = Utc::now();
    let live = ui
        .document
        .as_ref()
        .and_then(|document| document.session.id.clone());
    let (rows, ..) = listings(ui);
    let texts = ui.state.texts();
    let inputs: Vec<RecentInput> = rows
        .iter()
        .map(|listing| RecentInput {
            age: crate::cmd_session::age(listing.activity_ms, now, texts),
            title: title_of(listing),
            id: listing.id.clone(),
        })
        .collect();
    ui.state.fill_recent(inputs, live.as_deref());
}

/// The chat's session list, or the directory this chat was started with when that list is empty,
/// newest activity first, whether a read for that directory has finished, and whether the last one
/// failed. The read runs on the shared named std thread, so a paint does not open every session
/// file.
fn listings(ui: &Ui<'_>) -> (Arc<Vec<SessionListing>>, bool, bool) {
    let dir = ui.chat.session_dir().or_else(|| ui.session_dir.clone());
    session_listings(dir.as_deref(), ui.sample)
}

fn held(ui: &Ui<'_>, ids: &[String]) -> (HashMap<String, Facts>, Option<DaemonAvailability>) {
    let path = metrics_read(ui.agent_dir).path;
    let signature = format!("{}|{}", path.display(), ids.join(","));
    request(
        signature,
        path,
        ids.to_vec(),
        busy_timeout_ms(ui.agent_dir),
        ui.daemon.socket(),
        ui.sample,
    )
}

/// Returns the cached facts and daemon state at once and starts at most one probe to refresh them.
fn request(
    signature: String,
    path: PathBuf,
    ids: Vec<String>,
    busy: Option<u64>,
    socket: PathBuf,
    sample: Duration,
) -> (HashMap<String, Facts>, Option<DaemonAvailability>) {
    let (facts, daemon) = {
        let slot = HELD.lock().unwrap();
        match slot.as_ref() {
            Some(held) if held.signature == signature && held.at.elapsed() < sample => {
                return (held.facts.clone(), Some(held.daemon));
            }
            Some(held) => {
                let facts = if held.signature == signature {
                    held.facts.clone()
                } else {
                    HashMap::new()
                };
                (facts, Some(held.daemon))
            }
            None => (HashMap::new(), None),
        }
    };
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        start_probe(signature, path, ids, busy, socket);
    }
    (facts, daemon)
}

fn start_probe(
    signature: String,
    path: PathBuf,
    ids: Vec<String>,
    busy: Option<u64>,
    socket: PathBuf,
) {
    let job = move || probe(signature, path, ids, busy, socket);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        // The panel tick's git_start uses this pool too; the host-fed snapshot stops old Frank's refresher thread.
        drop(runtime.spawn_blocking(job));
        return;
    }
    if std::thread::Builder::new()
        .name("panel-session-probe".to_owned())
        .spawn(job)
        .is_err()
    {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

struct ClearInFlight;
impl Drop for ClearInFlight {
    fn drop(&mut self) {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn probe(signature: String, path: PathBuf, ids: Vec<String>, busy: Option<u64>, socket: PathBuf) {
    let _clear = ClearInFlight;
    let facts = busy
        .map(|busy| read_facts(&path, &ids, busy))
        .unwrap_or_default();
    let daemon = if socket_up(&socket) {
        DaemonAvailability::Available
    } else {
        DaemonAvailability::Unavailable
    };
    *HELD.lock().unwrap() = Some(Held {
        at: Instant::now(),
        signature,
        facts,
        daemon,
    });
    PROBE_ANSWERED.notify_one();
}

/// `metrics.busyTimeoutMs` from the settings under `agent_dir`, `None` when they do not load.
pub(super) fn busy_timeout_ms(agent_dir: &Path) -> Option<u64> {
    metrics_read(agent_dir).busy_ms
}

/// What the panel reads from `settings.toml` for one agent directory: the metrics index path and
/// the busy timeout (`None` when the file does not load).
/// Each file `settings::load` reads for an agent directory: the layer in each format, then
/// `models.toml` (`task.panels.reviewer` checks it). Each is (mtime, length, ctime), or `None` when absent.
type Stamp = Vec<Option<(SystemTime, u64, i64, i64)>>;

#[derive(Clone)]
struct MetricsRead {
    agent: PathBuf,
    stamp: Stamp,
    path: PathBuf,
    busy_ms: Option<u64>,
}

thread_local! {
    static METRICS_READ: RefCell<Option<MetricsRead>> = const { RefCell::new(None) };
}

/// The panel's settings read for `agent_dir`. A publish runs every panel sample, so the files are
/// parsed only when one of them changed (mtime, length or ctime) since the last read; otherwise the
/// publish costs a few stats. `metrics.dbPath` resolves to `<agent_dir>/metrics.sqlite` when the
/// settings name none.
fn metrics_read(agent_dir: &Path) -> MetricsRead {
    let file = agent_dir.join(frank_settings::FILE);
    let stamp: Stamp = [
        file.clone(),
        file.with_extension("yaml"),
        file.with_extension("yml"),
        agent_dir.join(USER_MODELS_FILE),
    ]
    .iter()
    .map(|path| {
        std::fs::metadata(path).ok().map(|meta| {
            (
                meta.modified().unwrap_or(UNIX_EPOCH),
                meta.len(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        })
    })
    .collect();
    METRICS_READ.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(read) = slot
            .as_ref()
            .filter(|read| read.agent == agent_dir && read.stamp == stamp)
        {
            return read.clone();
        }
        let loaded = frank_settings::load(&file, &file, false).ok();
        let path = loaded
            .as_ref()
            .and_then(|loaded| {
                frank_archive::index::Location::of(agent_dir, &loaded.settings)
                    .path()
                    .ok()
            })
            .unwrap_or_else(|| agent_dir.join("metrics.sqlite"));
        let read = MetricsRead {
            agent: agent_dir.to_path_buf(),
            stamp,
            path,
            busy_ms: loaded
                .as_ref()
                .map(|loaded| loaded.settings.get::<MetricsSettings>().busy_timeout_ms),
        };
        *slot = Some(read.clone());
        read
    })
}

fn read_facts(path: &Path, ids: &[String], busy_timeout_ms: u64) -> HashMap<String, Facts> {
    if ids.is_empty() || !path.is_file() {
        return HashMap::new();
    }
    let Ok(conn) = frank_archive::index::open(path, busy_timeout_ms) else {
        return HashMap::new();
    };
    let mut facts = HashMap::new();
    for id in ids {
        let Ok(report) = metrics::report(
            &conn,
            &Filter {
                session: Some(id.clone()),
                ..Filter::default()
            },
            Some(GroupBy::Model),
            false,
        ) else {
            continue;
        };
        facts.insert(id.clone(), facts_of(&report));
    }
    facts
}

fn facts_of(report: &Report) -> Facts {
    let model = report
        .groups
        .iter()
        .max_by_key(|group| group.totals.calls)
        .and_then(|group| group.key.clone())
        .unwrap_or_default();
    let totals = &report.totals;
    // The priced sum. Empty only when no call has a price, so one unpriced call does not hide the rest.
    let cost = (totals.calls > totals.unknown_cost).then_some(totals.cost_nano as f64 / 1e9);
    // `input` excludes cache and `output` includes reasoning; empty when no call carries counts.
    let tokens = (totals.calls > totals.unknown_input || totals.calls > totals.unknown_output)
        .then_some(totals.input + totals.output + totals.cache_read + totals.cache_write);
    let outcome = if totals.calls == 0 {
        None
    } else if totals.failed == 0 {
        Some("ok".to_owned())
    } else {
        Some("error".to_owned())
    };
    Facts {
        model,
        cost,
        tokens,
        outcome,
    }
}

fn socket_up(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn row(
    listing: &SessionListing,
    activity: SessionActivity,
    facts: Option<&Facts>,
    tokens: Option<u64>,
    project: &str,
    repo_dir: &str,
) -> SessionRow {
    let facts = facts.cloned().unwrap_or(Facts {
        model: String::new(),
        cost: None,
        tokens: None,
        outcome: None,
    });
    SessionRow {
        id: listing.id.clone(),
        path: Some(PathBuf::from(&listing.path)),
        project_dir: project.to_owned(),
        repo_dir: repo_dir.to_owned(),
        title: title_of(listing),
        model: facts.model,
        started: started_text(listing.created_ms),
        mtime: (listing.activity_ms > 0)
            .then(|| UNIX_EPOCH + Duration::from_millis(listing.activity_ms)),
        msg_count: listing.message_count,
        turn_count: 0,
        first_preview: frank_runtime::own_text(&listing.first_message).replace('\n', " "),
        cost: facts.cost,
        // The daemon says 0 for a loaded session with no replies.
        tokens: tokens.filter(|n| *n > 0).or(facts.tokens),
        outcome: facts.outcome,
        duration: (listing.activity_ms > listing.created_ms)
            .then(|| Duration::from_millis(listing.activity_ms - listing.created_ms)),
        activity,
        source: RowSource::Disk,
    }
}

/// A listing's title: its trimmed name, or the first line of its first message when it has none.
fn title_of(listing: &SessionListing) -> String {
    listing
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| first_line(frank_runtime::own_text(&listing.first_message)))
}

/// Old Frank's own first-prompt title: the first line with text, cut at 120 characters.
fn first_line(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

fn started_text(created_ms: u64) -> String {
    if created_ms == 0 {
        return String::new();
    }
    let created: SystemTime = UNIX_EPOCH + Duration::from_millis(created_ms);
    chrono::DateTime::<chrono::Local>::from(created)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

