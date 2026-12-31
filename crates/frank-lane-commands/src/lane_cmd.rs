//! `frank lane list|show|board|cancel|spawn|send|wait|revive|board call|msg`: the operator view of
//! the daemon's lanes and task boards. Each command connects to the one daemon the way `frank daemon
//! status` resolves it, and never starts one.

use frank_settings::daemon::DaemonSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::session_search::SessionSearchSettings;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::Local;
use frank_archive::session_archive::{self, SessionRow};
use frank_daemon_control::daemon_out;
use frank_daemon_control::daemon_probe::connection_cut;
use frank_lanes::board::{Call, Snapshot, UpdateAction, View};
use frank_runtime::generation::{self, Generation};
use frank_runtime::runtime::setup::Setup;
use frank_session::session::SessionManager;
use frank_session::session::lane_report::{opens_submitted_report, show_session_hint, stopped_before_report};
use frank_session::session::store_caps::resolve_transcript;
use frank_settings::Settings;
use frank_settings::remote::{LOCAL, host_glyph, is_this_machine};
use frank_settings::task::{LaunchPreset, TaskSettings};
use frank_loader::workflow_check as check;
use frank_rpc::client::{ClientError, Negotiated, UnixClient};
use frank_rpc::commands::{self, entries::Op, spawn_lane::SpawnLaneRequest};
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::project::project_root;
use frank_rpc::protocol::{
    AgentPresence, LANE_FOLLOW, LANE_SETTLED, LaneBudget, LaneRow, LaneTarget, MAIL_INBOX,
    MSG_URGENT, MsgReceipt, REPORT_TO, RowKind, ServerMsg, hub_agents_refusal, lane_brief_refusal,
    lane_budget_refusal, lane_model_refusal, lane_project_refusal,
};
use frank_rpc::remote::{RemoteLink, RemoteRow};
use frank_tui::table::{self, Align};
use frank_tui::utils::visible_width;
use frank_tui_chat::chat::FooterLook;
use frank_tui_chat::chat::footer::usd_text;
use frank_types::ThinkingLevel;
use frank_types::{LaneState, WorkflowVerdict};

use crate::chat_view::ChatView;
use crate::lane_out::{AckJson, FetchJson, LaneExit, ReportJson, ShowJson};
use crate::lane_page::{
    ListFilterArgs, lane_list_page_footer, page_lanes, report_page_footer, slice_report_page,
    sort_lanes_newest_first,
};
use crate::where_runs::{self, Steps};
use crate::workflow_tally::{day_tally_line, honoured_day_tally};

pub use frank_loader::{RETIRED_SEATS, workflow_check::DEFAULT_WORDS};

/// Where the one daemon listens, and how long a reload may take to answer.
struct Target {
    paths: DaemonPaths,
    wait: Duration,
    /// How long `lane wait` sleeps between asks of a Running lane, from `lanes.followPollMs`.
    poll: Duration,
}

/// The stderr line for a daemon whose socket is absent or refuses the connection. A daemon that
/// accepts and does not answer, or drops the connection, names that cause instead.
const NOT_RUNNING: &str = "daemon not running (connection refused or no socket)";

pub(crate) fn load_setup(trust_override: Option<bool>) -> Result<Setup, ExitCode> {
    Setup::load(trust_override).map_err(|error| {
        eprintln!("frank: {error:#}");
        LaneExit::Failed.into()
    })
}

pub(crate) fn encode_error(what: &str, error: serde_json::Error) -> ExitCode {
    eprintln!("frank: encode {what}: {error}");
    LaneExit::Failed.into()
}

fn target(trust_override: Option<bool>) -> Result<Target, ExitCode> {
    target_of(&load_setup(trust_override)?)
}

/// [`target`] for a run that keeps its setup, so it loads the settings once.
fn target_of(setup: &Setup) -> Result<Target, ExitCode> {
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let paths = match DaemonPaths::resolve(daemon.lane_daemon_dir(), &setup.agent_dir) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("frank: daemon.dir: {error}");
            return Err(LaneExit::Usage.into());
        }
    };
    let lanes = setup.global_only.settings.get::<LanesSettings>();
    Ok(Target {
        paths,
        wait: daemon.reattach_wait(),
        poll: Duration::from_millis(lanes.follow_poll_ms.max(1)),
    })
}

/// The cut a lane verb rides out: a reload cut, or a backlog refusal while a live daemon holds
/// the lock. Both retry within the reattach wait; daemon errors never retry.
pub(crate) fn reload_cut(paths: &DaemonPaths, error: &ClientError) -> bool {
    connection_cut(error) && (frank_daemon_control::daemon_spawn::reload_in_flight(paths) || frank_daemon_control::daemon_spawn::holder(paths).is_some())
}

/// The connect phase: dial and hello, on a handshaken client. A cut is retried until the
/// reattach wait; the op after it is sent once by the caller.
pub async fn connect(
    trust_override: Option<bool>,
) -> Result<(UnixClient, Negotiated), ExitCode> {
    dial(&target(trust_override)?).await
}

/// The dial of [`connect`] for a target already resolved, so a follow can redial without a reload.
async fn dial(target: &Target) -> Result<(UnixClient, Negotiated), ExitCode> {
    dial_within(target, target.wait, false).await
}

/// [`dial`] with the time left in `budget` instead of a fresh reattach wait, so a follow's redials
/// share one deadline. `retry_cuts` widens the retry from a self-reload cut to any connection cut,
/// so a follow redials through a plain daemon stop/start until that deadline.
async fn dial_within(
    target: &Target,
    budget: Duration,
    retry_cuts: bool,
) -> Result<(UnixClient, Negotiated), ExitCode> {
    let dialed = crate::held::retry_while_down(
        budget,
        |error| {
            if retry_cuts {
                connection_cut(error)
            } else {
                reload_cut(&target.paths, error)
            }
        },
        || async {
            let mut client = UnixClient::connect(&target.paths.socket()).await?;
            let negotiated = client.hello().await?;
            Ok::<_, ClientError>((client, negotiated))
        },
    )
    .await;
    match dialed {
        Ok(Ok(connected)) => Ok(connected),
        Ok(Err(ClientError::NotRunning)) => {
            eprintln!("{NOT_RUNNING}");
            Err(LaneExit::Unavailable.into())
        }
        Ok(Err(error)) => {
            eprintln!("frank: {}", client_error_text(&error));
            Err(LaneExit::Failed.into())
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            Err(LaneExit::Unavailable.into())
        }
    }
}

/// A read, one attempt per try: connect, hello and the call restart together on a cut, so the
/// answer comes from one connection that stayed whole.
async fn read_unit(target: &Target, op: fn() -> Op) -> Result<(Negotiated, ServerMsg), ExitCode> {
    let answer = crate::held::retry_while_down(
        target.wait,
        |error| reload_cut(&target.paths, error),
        || async {
            let mut client = UnixClient::connect(&target.paths.socket()).await?;
            let negotiated = client.hello().await?;
            let reply = client.call(op()).await?;
            Ok::<_, ClientError>((negotiated, reply))
        },
    )
    .await;
    match answer {
        Ok(Ok(found)) => Ok(found),
        Ok(Err(error)) => Err(call_failure(error)),
        Err(error) => {
            eprintln!("frank: {error:#}");
            Err(LaneExit::Unavailable.into())
        }
    }
}

/// A failed call as `frank` words it: a daemon error leads with its code, an io error names its kind.
pub(crate) fn client_error_text(error: &ClientError) -> String {
    match error {
        ClientError::Daemon {
            code: Some(code),
            message,
        } => format!("{}: {message}", code.word()),
        ClientError::Io(error) => format!("{error} ({:?})", error.kind()),
        _ => error.to_string(),
    }
}

/// A failed call: a refused or absent socket is `daemon not running`, a dropped or timed-out connection
/// names its kind, a daemon error prints its message and exits 1, or 3 for an unknown lane.
pub(crate) fn call_failure(error: ClientError) -> ExitCode {
    match error {
        // A record the daemon refused as over its cap is a live daemon's answer, not an absent one.
        ClientError::Io(error) if frank_rpc::is_bad_record(&error) => {
            eprintln!("frank: {error}");
            LaneExit::Failed.into()
        }
        ClientError::NotRunning => {
            eprintln!("{NOT_RUNNING}");
            LaneExit::Unavailable.into()
        }
        error @ ClientError::Io(_) => {
            eprintln!("frank: the daemon connection failed: {}", client_error_text(&error));
            LaneExit::Unavailable.into()
        }
        ClientError::Closed => {
            eprintln!("frank: {}", ClientError::Closed);
            LaneExit::Unavailable.into()
        }
        ClientError::Daemon { message, .. } if message.starts_with(frank_types::LANE_UNKNOWN) => {
            eprintln!("frank: {message}");
            LaneExit::NotFound.into()
        }
        error => {
            eprintln!("frank: {}", client_error_text(&error));
            LaneExit::Failed.into()
        }
    }
}

/// One op on an open connection. A daemon error prints its message and exits 1, or 3 for an unknown lane.
pub async fn call_on(client: &mut UnixClient, op: Op) -> Result<ServerMsg, ExitCode> {
    client.call(op).await.map_err(call_failure)
}

/// One op on a fresh connection. A daemon error prints its message and exits 1, or 3 for an unknown lane.
pub(crate) async fn request(trust_override: Option<bool>, op: Op) -> Result<ServerMsg, ExitCode> {
    let (mut client, _) = connect(trust_override).await?;
    call_on(&mut client, op).await
}

pub fn unexpected(reply: &ServerMsg) -> ExitCode {
    eprintln!("frank: unexpected reply {reply:?}");
    LaneExit::Failed.into()
}

/// The lanes the daemon holds, on an open connection.
pub(crate) async fn lanes_on(client: &mut UnixClient) -> Result<Vec<LaneRow>, ExitCode> {
    match call_on(client, Op::Lanes(commands::lanes::Lanes { lane: None, running_or_under: None })).await? {
        ServerMsg::Lanes { lanes, .. } => Ok(lanes),
        other => Err(unexpected(&other)),
    }
}

/// The task boards the daemon holds, on an open connection.
async fn boards_on(client: &mut UnixClient) -> Result<Vec<Snapshot>, ExitCode> {
    match call_on(client, Op::Boards(commands::boards::Boards {})).await? {
        ServerMsg::Boards { boards, .. } => Ok(boards),
        other => Err(unexpected(&other)),
    }
}

/// The lanes the daemon holds, as one read, with the pool's hold reason when it has one.
async fn lanes_read(
    target: &Target,
) -> Result<(Negotiated, Vec<LaneRow>, Option<String>), ExitCode> {
    match read_unit(target, || Op::Lanes(commands::lanes::Lanes { lane: None, running_or_under: None })).await? {
        (negotiated, ServerMsg::Lanes { lanes, hold, .. }) => Ok((negotiated, lanes, hold)),
        (_, other) => Err(unexpected(&other)),
    }
}

async fn fetch_lanes(trust_override: Option<bool>) -> Result<Vec<LaneRow>, ExitCode> {
    lanes_read(&target(trust_override)?)
        .await
        .map(|(_, lanes, _)| lanes)
}

/// The lanes the daemon holds, for a run that keeps its setup.
pub(crate) async fn lanes_of(setup: &Setup) -> Result<Vec<LaneRow>, ExitCode> {
    lanes_read(&target_of(setup)?)
        .await
        .map(|(_, lanes, _)| lanes)
}

/// The (lane id, state) pair of every lane the daemon holds. A daemon that cannot be reached is an
/// error, never an empty list.
pub async fn lane_states(
    trust_override: Option<bool>,
) -> Result<Vec<(String, frank_types::LaneState)>, ExitCode> {
    let (_, lanes, _) = lanes_read(&target(trust_override)?).await?;
    Ok(lanes
        .into_iter()
        .map(|row| {
            let state = waited_state(&row);
            (row.lane, state)
        })
        .collect())
}

/// The state a waiter reads: a completed lane still held for its children has not settled, so it
/// reads `running`. A held lane that failed, was cancelled or spent its budget is settled.
pub(crate) fn waited_state(row: &LaneRow) -> LaneState {
    if row.held && row.state == LaneState::Completed {
        LaneState::Running
    } else {
        row.state
    }
}

/// The state word a row prints as.
fn state_word(row: &LaneRow) -> &'static str {
    if row.held && row.state == LaneState::Completed {
        "waiting for children"
    } else {
        row.state.as_str()
    }
}

/// The one lane row the daemon holds for `lane` (archived or not), or `None` when no daemon answers. A session file
/// needs no daemon, so unlike `fetch_lanes` this prints nothing when the daemon is down.
async fn rows_if_running(trust_override: Option<bool>, lane: &str) -> Option<Vec<LaneRow>> {
    let target = target(trust_override).ok()?;
    let answer = crate::held::retry_while_down(
        target.wait,
        |error| reload_cut(&target.paths, error),
        || async {
            let mut client = UnixClient::connect(&target.paths.socket()).await?;
            client.hello().await?;
            let reply = client
                .call(Op::Lanes(commands::lanes::Lanes {
                    lane: Some(lane.to_owned()),
                    running_or_under: None,
                }))
                .await?;
            Ok::<_, ClientError>(reply)
        },
    )
    .await;
    match answer {
        Ok(Ok(ServerMsg::Lanes { lanes, .. })) => Some(lanes),
        _ => None,
    }
}

/// The rows of the lanes a session file says it started, archived ones too: the roster listing drops a child once it
/// settles and is archived, and the daemon's by-id read answers from the archive. A file that started no child makes no
/// daemon call; no answer gives None, and its children print as unchecked.
async fn started_rows(trust_override: Option<bool>, transcript: &Path) -> Option<Vec<LaneRow>> {
    let text = read_transcript_text(transcript).ok()?;
    let mut rows = Vec::new();
    for id in frank_tools_lanes::tools::task::started_lanes(&text) {
        let found = rows_if_running(trust_override, &id).await?;
        rows.extend(
            found
                .into_iter()
                .filter(|row| row.kind == RowKind::Lane && row.lane == id),
        );
    }
    Some(rows)
}

async fn fetch_boards(trust_override: Option<bool>) -> Result<Vec<Snapshot>, ExitCode> {
    match read_unit(&target(trust_override)?, || {
        Op::Boards(commands::boards::Boards {})
    })
    .await?
    {
        (_, ServerMsg::Boards { boards, .. }) => Ok(boards),
        (_, other) => Err(unexpected(&other)),
    }
}

/// `frank agents`: one row per hub agent the daemon holds, or the rows as one JSON array.
pub async fn agents(trust_override: Option<bool>, json: bool) -> ExitCode {
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(message) = hub_agents_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {message}");
        return ExitCode::FAILURE;
    }
    let agents = match call_on(&mut client, Op::Agents(commands::agents::Agents {})).await {
        Ok(ServerMsg::Agents { agents, .. }) => agents,
        Ok(other) => return unexpected(&other),
        Err(code) => return code,
    };
    let written = if json {
        match serde_json::to_string(&agents) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode agents: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print_agents(&agents)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

fn print_agents(agents: &[AgentPresence]) -> io::Result<()> {
    if agents.is_empty() {
        return daemon_out::line("no agents");
    }
    let mut rows = vec![vec![
        "id".to_owned(),
        "seat".to_owned(),
        "state".to_owned(),
        "doing".to_owned(),
        "unread".to_owned(),
    ]];
    for row in agents {
        rows.push(vec![
            row.id.clone(),
            if row.seat.is_empty() {
                "-".to_owned()
            } else {
                row.seat.clone()
            },
            row.state.clone(),
            if row.doing.is_empty() {
                "-".to_owned()
            } else {
                row.doing.clone()
            },
            row.unread.to_string(),
        ]);
    }
    let aligns = [
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Left,
    ];
    for line in table::lines(&rows, &aligns) {
        daemon_out::line(line)?;
    }
    Ok(())
}

/// Every lane state a `--state` filter accepts, in the order the error line lists them.
const FILTER_STATES: [LaneState; 6] = [
    LaneState::Running,
    LaneState::Completed,
    LaneState::Failed,
    LaneState::Cancelled,
    LaneState::Budget,
    LaneState::Unknown,
];

/// The state a `--state` word names, matched case-insensitively. `Err` carries the word as typed
/// when it names no state this build knows.
fn lane_state_filter(word: &str) -> Result<LaneState, &str> {
    let lower = word.to_ascii_lowercase();
    match LaneState::from_word(&lower) {
        LaneState::Unknown if lower != LaneState::Unknown.as_str() => Err(word),
        state => Ok(state),
    }
}

/// `frank lane list`: one row per lane the daemon holds, or the rows as one JSON value. `state`
/// keeps lanes in that state (case-insensitive) and `seat` keeps lanes with that exact seat. The table leaves out
/// a row a later lane resumed (its `successor`, a restart or revive under a new id): that is the same helper,
/// and `frank lane show` still answers for it. `--json` keeps every row, since its roster names each lane id.
/// `project` keeps lanes whose `project` is the main checkout of that directory; a daemon older than
/// the `lane_project` capability refuses it. Rows are ordered with running lanes first, then newest
/// first, and bounded by `limit` (`0` prints all; unset: all with `json`, else `lanes.listPageSize`) and `offset`.
#[allow(clippy::too_many_arguments)]
pub async fn list(
    trust_override: Option<bool>,
    chat: &dyn ChatView,
    json: bool,
    state: Option<&str>,
    seat: Option<&str>,
    project: Option<PathBuf>,
    limit: Option<usize>,
    offset: usize,
) -> ExitCode {
    let state_arg = state;
    let state = match state.map(lane_state_filter).transpose() {
        Ok(state) => state,
        Err(word) => {
            let valid: Vec<&str> = FILTER_STATES.iter().map(|s| s.as_str()).collect();
            eprintln!(
                "frank: unknown lane state {word:?}; valid states: {}",
                valid.join(", ")
            );
            return LaneExit::Usage.into();
        }
    };
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let read_target = match target_of(&setup) {
        Ok(read_target) => read_target,
        Err(code) => return code,
    };
    let (negotiated, all, hold) = match lanes_read(&read_target).await {
        Ok(read) => read,
        Err(code) => return code,
    };
    let lanes_settings = setup.global_only.settings.get::<LanesSettings>();
    let effective_limit = limit.unwrap_or(if json { 0 } else { lanes_settings.list_page_size });
    // The day's rate counts the rows the table shows (not hidden or superseded ones), whatever
    // `--project`, `--state` and `--seat` show.
    let now = Local::now();
    let tally = honoured_day_tally(
        all.iter().filter(|row| row.listed && row.successor.is_none()),
        now,
    );
    let all: Vec<LaneRow> = match &project {
        Some(dir) => {
            if let Some(refusal) = lane_project_refusal(negotiated.minor, &negotiated.capabilities)
            {
                eprintln!("frank: {refusal}");
                return LaneExit::Failed.into();
            }
            let root = project_root(dir).to_string_lossy().into_owned();
            all.into_iter()
                .filter(|row| row.project.as_deref() == Some(root.as_str()))
                .collect()
        }
        None => all,
    };
    let mut filtered: Vec<LaneRow> = all
        .into_iter()
        .filter(|row| state.is_none_or(|state| row.state == state))
        .filter(|row| seat.is_none_or(|seat| row.seat == seat))
        .filter(|row| row.listed)
        .filter(|row| json || row.successor.is_none())
        .collect();
    sort_lanes_newest_first(&mut filtered);
    let total = filtered.len();
    let lanes = page_lanes(filtered, offset, effective_limit);
    let written = if json {
        let builds = match where_runs::lane_builds(&setup, now.timestamp()) {
            Ok(builds) => builds,
            Err(message) => {
                eprintln!("frank: {message}");
                return LaneExit::Failed.into();
            }
        };
        let rows: Result<Vec<serde_json::Value>, serde_json::Error> = lanes
            .iter()
            .map(|lane| {
                let mut row = serde_json::to_value(lane)?;
                row["build"] = builds
                    .get(&lane.lane)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                Ok(row)
            })
            .collect();
        match rows.and_then(|rows| serde_json::to_string(&rows)) {
            Ok(text) => daemon_out::line(text),
            Err(error) => return encode_error("lanes", error),
        }
    } else {
        // A daemon that does not name `lane_settled` leaves `settledAt` out, so no day can be counted.
        let steps = match where_runs::build_steps(&setup.global_only.settings, &setup.agent_dir) {
            Ok(steps) => steps,
            Err(message) => {
                eprintln!("frank: {message}");
                return LaneExit::Failed.into();
            }
        };
        let project_arg = project.as_ref().map(|p| p.to_string_lossy().into_owned());
        let filters = ListFilterArgs {
            state: state_arg,
            seat,
            project: project_arg.as_deref(),
        };
        let settings = &setup.global_only.settings;
        let past_end = offset > 0 && offset >= total;
        let body = if past_end {
            Ok(())
        } else {
            print_rows(&lanes, &chat.cost_look(&setup), settings, chat.table_width())
        };
        body.and_then(|()| {
            if let Some(footer) =
                lane_list_page_footer(total, lanes.len(), offset, effective_limit, &filters)
            {
                daemon_out::line(footer)
            } else {
                Ok(())
            }
        })
            .and_then(|()| where_line(&lanes, settings, &steps))
            .and_then(|()| match &hold {
                Some(reason) => daemon_out::line(format!("hold: {reason}")),
                None => Ok(()),
            })
            .and_then(|()| {
                if negotiated.capabilities.has(LANE_SETTLED) {
                    daemon_out::line(day_tally_line(&tally, now.date_naive()))
                } else {
                    Ok(())
                }
            })
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

/// One chat session's lanes added up: what `frank usage --sessions` prints a row of.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionLoad {
    session: String,
    lanes: usize,
    running: usize,
    cpu: f32,
    rss: u64,
    in_daemon: u64,
    daemon_footprint: u64,
    cpu_secs: f64,
    peak_rss: u64,
    compile_cpu_secs: f64,
    compile_peak_rss: u64,
}

/// Each lane's chat session: the `session` of the topmost lane above it, which is the session
/// whose `task` call started the chain. A lane an operator spawned belongs to `-`.
fn session_loads(lanes: &[LaneRow]) -> Vec<SessionLoad> {
    let by_id: std::collections::HashMap<&str, &LaneRow> =
        lanes.iter().map(|row| (row.lane.as_str(), row)).collect();
    let mut sessions: std::collections::BTreeMap<String, SessionLoad> = Default::default();
    for row in lanes.iter().filter(|row| row.kind == RowKind::Lane) {
        let mut top = row;
        while let Some(above) = top.parent.as_deref().and_then(|p| by_id.get(p)) {
            if std::ptr::eq(*above, top) {
                break;
            }
            top = above;
        }
        let key = top.session.clone().unwrap_or_else(|| "-".to_owned());
        let load = sessions.entry(key.clone()).or_default();
        load.session = key;
        load.lanes += 1;
        load.running += usize::from(row.state == frank_types::LaneState::Running);
        load.cpu += row.cpu.unwrap_or(0.0);
        load.rss += row.rss.unwrap_or(0);
        load.in_daemon += row.in_daemon.unwrap_or(0);
        load.daemon_footprint += row.daemon_footprint.unwrap_or(0);
        if let Some(p) = row.procs {
            load.cpu_secs += p.cpu_secs;
            load.peak_rss += p.peak_rss;
            load.compile_cpu_secs += p.compile_cpu_secs;
            load.compile_peak_rss += p.compile_peak_rss;
        }
    }
    sessions.into_values().collect()
}

/// `frank usage --sessions`: one row per chat session, its lanes' process load with cargo and
/// rustc counted apart, or the rows as one JSON value.
pub async fn sessions(trust_override: Option<bool>, json: bool) -> ExitCode {
    let lanes = match fetch_lanes(trust_override).await {
        Ok(lanes) => lanes,
        Err(code) => return code,
    };
    let loads = session_loads(&lanes);
    let written = if json {
        match serde_json::to_string(&loads) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode sessions: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print_session_loads(&loads)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

fn print_session_loads(loads: &[SessionLoad]) -> io::Result<()> {
    daemon_out::line(format_args!(
        "{:<38}  {:>5}  {:>7}  {:>7}  {:>8}  {:>8}  {:>8}  {:>8}  {:>8}  {:>8}  {:>8}",
        "session",
        "lanes",
        "running",
        "cpu",
        "rss",
        "mem",
        "foot",
        "cpu_s",
        "peak",
        "cc_s",
        "cc_peak"
    ))?;
    for load in loads {
        daemon_out::line(format_args!(
            "{:<38}  {:>5}  {:>7}  {:>7.1}  {:>8}  {:>8}  {:>8}  {:>8.1}  {:>8}  {:>8.1}  {:>8}",
            load.session,
            load.lanes,
            load.running,
            load.cpu,
            load.rss,
            format!("{:.1}", load.in_daemon as f64 / 1_048_576.0),
            format!("{:.1}", load.daemon_footprint as f64 / 1_048_576.0),
            load.cpu_secs,
            load.peak_rss,
            load.compile_cpu_secs,
            load.compile_peak_rss
        ))?;
    }
    Ok(())
}

/// `frank lane board`: one block per parent session, with a row per task, or the boards as one
/// JSON value.
pub async fn board(trust_override: Option<bool>, json: bool) -> ExitCode {
    let boards = match fetch_boards(trust_override).await {
        Ok(boards) => boards,
        Err(code) => return code,
    };
    let written = if json {
        match serde_json::to_string(&boards) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode boards: {error}");
                return LaneExit::Failed.into();
            }
        }
    } else {
        print_boards(&boards)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

/// A header per parent session, then one line per task. A parent session with no task prints
/// `no tasks`, so a board that was made and never used still shows.
fn print_boards(boards: &[frank_lanes::board::Snapshot]) -> io::Result<()> {
    if boards.is_empty() {
        return daemon_out::line("no boards");
    }
    for (index, board) in boards.iter().enumerate() {
        if index > 0 {
            daemon_out::line("")?;
        }
        daemon_out::line(format_args!(
            "{}  {} task{}",
            board.parent,
            board.tasks.len(),
            if board.tasks.len() == 1 { "" } else { "s" }
        ))?;
        if board.tasks.is_empty() {
            daemon_out::line("no tasks")?;
            continue;
        }
        print_task_rows(&board.tasks)?;
    }
    Ok(())
}

/// The task table: a header, then one row per task.
fn print_task_rows(tasks: &[View]) -> io::Result<()> {
    daemon_out::line(format_args!(
        "{:<12}  {:<8}  {:>4}  {:<24}  {:<40}  {:<20}  title",
        "task", "state", "rev", "claimant", "scope", "deps"
    ))?;
    for task in tasks {
        daemon_out::line(format_args!(
            "{:<12}  {:<8}  {:>4}  {:<24}  {:<40}  {:<20}  {}",
            task.task.id,
            task.task.status.as_str(),
            task.task.revision,
            task.task.claimant.as_deref().unwrap_or("-"),
            joined(&task.task.write_scope),
            joined(&task.task.deps),
            task.task.title,
        ))?;
    }
    Ok(())
}

fn joined(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_owned()
    } else {
        values.join(",")
    }
}

/// `frank lane cancel`: cancel one lane.
pub async fn cancel(trust_override: Option<bool>, lane: &str, json: bool) -> ExitCode {
    let op = Op::LaneCancel(commands::lane_cancel::LaneCancel {
        lane: lane.to_owned(),
        session: None,
    });
    match request(trust_override, op).await {
        Ok(ServerMsg::Ok { .. }) => ack(lane, "cancelled", json),
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// The one line `frank lane send` and `cancel` print: their text, or the `AckJson` with `--json`.
pub(crate) fn ack(lane: &str, op: &str, json: bool) -> ExitCode {
    let written = if json {
        match serde_json::to_string(&AckJson { lane, op }) {
            Ok(text) => daemon_out::line(text),
            Err(error) => return encode_error("lane", error),
        }
    } else {
        daemon_out::line(format_args!("{op} {lane}"))
    };
    daemon_out::code(written, LaneExit::Ok.into())
}

/// `frank lane fetch`: fetch a mirrored lane's branch from its machine, then print the reference
/// it now sits at and its head, or those as one JSON object.
pub async fn fetch(trust_override: Option<bool>, lane: &str, json: bool) -> ExitCode {
    let op = Op::LaneFetch(commands::lane_fetch::LaneFetch {
        lane: lane.to_owned(),
    });
    match request(trust_override, op).await {
        Ok(ServerMsg::LaneFetched {
            reference, head, ..
        }) => {
            let written = if json {
                match serde_json::to_string(&FetchJson {
                    lane,
                    reference: &reference,
                    head: &head,
                }) {
                    Ok(text) => daemon_out::line(text),
                    Err(error) => {
                        eprintln!("frank: encode lane: {error}");
                        return LaneExit::Failed.into();
                    }
                }
            } else {
                daemon_out::line(format_args!("fetched {reference} {head}"))
            };
            daemon_out::code(written, ExitCode::SUCCESS)
        }
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// `frank lane send`: queue `text` into a running lane, or wake a lane held for its children.
pub async fn send(trust_override: Option<bool>, lane: &str, text: &str, json: bool) -> ExitCode {
    let op = Op::LaneSend(commands::lane_send::LaneSend {
        lane: lane.to_owned(),
        text: text.to_owned(),
    });
    match request(trust_override, op).await {
        Ok(ServerMsg::LaneSent { .. }) => ack(lane, "sent", json),
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// `frank lane model`: switch a running lane to `model`, and to `thinking` when named, without
/// cancelling it, then print the lane's row as `spawn` does.
pub async fn model(
    trust_override: Option<bool>,
    lane: &str,
    model: &str,
    thinking: Option<ThinkingLevel>,
    json: bool,
) -> ExitCode {
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(refusal) = lane_model_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {refusal}");
        return LaneExit::Failed.into();
    }
    let op = Op::LaneModel(commands::lane_model::LaneModel {
        lane: lane.to_owned(),
        model: model.to_owned(),
        thinking,
        role_off: None,
    });
    match call_on(&mut client, op).await {
        Ok(ServerMsg::LaneSpawned { lane, .. }) => print_spawned(*lane, json),
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// One live lane a settings write moved: the model it had, the model it takes, and why the move failed, when it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneMove {
    pub lane: String,
    pub from: String,
    pub to: String,
    pub error: Option<String>,
}

/// Whether `move_live_lanes` moves a lane: a running one, one its parent holds while it waits for children, and a
/// lane a provider outage holds or a refused revive queues. `revive queued` is the daemon's `REVIVE_QUEUED` action
/// and `provider ` starts the error of a lane held on a provider that is off or out of credit (`frank-daemon`,
/// `lanes/revive.rs`). This crate cannot name those constants without a dependency on the daemon, so it compares
/// the same text.
fn movable(row: &LaneRow) -> bool {
    row.state == LaneState::Running
        || row.held
        || (row.state == LaneState::Failed
            && (row.action == "revive queued"
                || row.error.as_deref().is_some_and(|error| error.starts_with("provider "))))
}

/// Moves each movable lane (see `movable`) that `pick` names a model for to that model, by `Op::LaneModel` as
/// `frank lane model` does, and returns each move. With no daemon running it sends nothing and returns none.
pub async fn move_live_lanes(
    trust_override: Option<bool>,
    pick: &dyn Fn(&LaneRow) -> Option<String>,
    role_off: Option<&str>,
) -> Vec<LaneMove> {
    let Ok(target) = target(trust_override) else {
        return Vec::new();
    };
    if frank_daemon_control::daemon_spawn::holder(&target.paths).is_none() {
        return Vec::new();
    }
    let Ok((mut client, negotiated)) = dial(&target).await else {
        return Vec::new();
    };
    let refusal = lane_model_refusal(negotiated.minor, &negotiated.capabilities);
    let Ok(lanes) = lanes_on(&mut client).await else {
        return Vec::new();
    };
    let mut moves = Vec::new();
    for row in &lanes {
        if row.kind != RowKind::Lane || !movable(row) {
            continue;
        }
        let Some(from) = row.model.as_deref() else {
            continue;
        };
        let Some(mut to) = pick(row) else {
            continue;
        };
        let error = match &refusal {
            Some(refusal) => Some(refusal.clone()),
            None => {
                let op = Op::LaneModel(commands::lane_model::LaneModel {
                    lane: row.lane.clone(),
                    model: to.clone(),
                    thinking: None,
                    role_off: role_off.map(str::to_owned),
                });
                match client.call(op).await {
                    Ok(ServerMsg::LaneSpawned { lane: moved, .. }) => {
                        // A role-following move takes the first usable entry of the seat list, which may differ.
                        to = moved.model.unwrap_or(to);
                        None
                    }
                    Ok(other) => Some(format!("unexpected reply {other:?}")),
                    Err(error) => {
                        let text = client_error_text(&error);
                        // A failed lane that is no longer paused has nothing to move: the daemon says it is not running.
                        if text.ends_with(frank_types::LANE_NOT_RUNNING) {
                            continue;
                        }
                        Some(text)
                    }
                }
            }
        };
        moves.push(LaneMove {
            lane: row.lane.clone(),
            from: from.to_owned(),
            to,
            error,
        });
    }
    moves
}

/// The lane whose shell runs this command, `None` for a shell no lane owns.
fn calling_lane() -> Option<String> {
    [
        frank_proc::process_groups::LANE_OWNER_MARKER,
        frank_proc::process_groups::LANE_MARKER,
    ]
    .into_iter()
    .find_map(|marker| std::env::var(marker).ok().filter(|lane| !lane.is_empty()))
}

/// `frank lane budget`: set the caps `entries` name on a running lane, or on a stopped one for its next
/// revive, then print the lane's caps and what it has spent. With no entry it only prints them.
pub async fn budget(
    trust_override: Option<bool>,
    lane: &str,
    entries: &[String],
    json: bool,
) -> ExitCode {
    let budget = match parse_budget(entries) {
        Ok(budget) => budget,
        Err(message) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
    };
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(refusal) = lane_budget_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {refusal}");
        return LaneExit::Failed.into();
    }
    let op = Op::LaneBudget(commands::lane_budget::SetLaneBudget {
        lane: lane.to_owned(),
        budget,
        by: calling_lane(),
    });
    match call_on(&mut client, op).await {
        Ok(ServerMsg::LaneSpawned { lane, .. }) if json => print_spawned(*lane, true),
        Ok(ServerMsg::LaneSpawned { lane, .. }) => {
            daemon_out::code(print_budget(&lane), LaneExit::Ok.into())
        }
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// The lane's caps beside what it has spent, one line per `parse_budget` key.
fn print_budget(row: &LaneRow) -> io::Result<()> {
    let end = row
        .end
        .unwrap_or_else(|| u64::try_from(Local::now().timestamp()).unwrap_or(0));
    let ran = row.start.map(|start| end.saturating_sub(start));
    let caps = &row.budget;
    let axes = [
        ("requests", caps.max_requests, row.turns),
        ("inputTokens", caps.max_input_tokens, row.input_tokens),
        ("outputTokens", caps.max_output_tokens, row.output_tokens),
        ("usdMicros", caps.max_usd_micros, row.cost_micros),
        ("wallSecs", caps.max_wall_secs, ran),
        ("accountUsage", caps.max_account_usage.map(u64::from), None),
    ];
    let text = |value: Option<u64>, none: &str| {
        value.map_or_else(|| none.to_owned(), |value| value.to_string())
    };
    daemon_out::line(format_args!("{} {}", row.lane, row.state.as_str()))?;
    daemon_out::line(format_args!("{:<13} {:>14} {:>14}", "key", "cap", "spent"))?;
    for (key, cap, spent) in axes {
        daemon_out::line(format_args!(
            "{key:<13} {:>14} {:>14}",
            text(cap, "none"),
            text(spent, "-")
        ))?;
    }
    Ok(())
}

const WAIT_POLL: Duration = Duration::from_millis(500);

/// The exit code of lanes that have all left `running`. A lane that failed, ended `budget`, or is
/// `unknown` exits 1, since an unknown word is never settled. Otherwise any cancel exits 2, else 0.
fn wait_status(states: &[LaneState]) -> LaneExit {
    let mut status = LaneExit::Ok;
    for state in states {
        match state {
            LaneState::Completed => {}
            LaneState::Cancelled if status == LaneExit::Ok => status = LaneExit::Cancelled,
            LaneState::Cancelled => {}
            LaneState::Failed | LaneState::Budget | LaneState::Running | LaneState::Unknown => {
                return LaneExit::Failed;
            }
        }
    }
    status
}

/// `frank lane wait`: block until every named lane leaves `running`, or the timeout runs out. The
/// lanes' states print one line each, or as one JSON array of rows.
pub async fn wait(
    trust_override: Option<bool>,
    lanes: &[String],
    timeout_secs: Option<u64>,
    json: bool,
) -> ExitCode {
    let target = match target(trust_override) {
        Ok(target) => target,
        Err(code) => return code,
    };
    // A timeout too large for the clock means no deadline, not a panic.
    let deadline = timeout_secs
        .and_then(|secs| tokio::time::Instant::now().checked_add(Duration::from_secs(secs)));
    let mut picked = match wait_rows(&target, lanes).await {
        Ok(rows) => rows,
        Err(code) => return code,
    };
    if picked.iter().any(|row| follows_on(row)) {
        // `--timeout 0` asks for the snapshot already taken, so it follows no lane; it reads again
        // only the successor of a moved one.
        if timeout_secs == Some(0) {
            if let Err(code) = hop_moved(&target, &mut picked).await {
                return code;
            }
            return print_snapshot(&picked, json);
        }
        let followed = match deadline {
            Some(deadline) => {
                tokio::time::timeout_at(
                    deadline,
                    follow_running(&target, &mut picked, Some(deadline)),
                )
                .await
                .ok()
            }
            None => Some(follow_running(&target, &mut picked, None).await),
        };
        match followed {
            Some(Ok(())) => {}
            // Before the deadline an error is the answer; at or after it, fall through to the
            // timeout handling below. With no `--timeout` there is no deadline, so this arm
            // keeps the follow's own failure (e.g. `call_failure` at the reattach deadline).
            Some(Err(code)) if deadline.is_none_or(|end| tokio::time::Instant::now() < end) => {
                return code;
            }
            // Out of time: one fresh snapshot decides between the settled status and a timeout.
            // If the daemon is still down the snapshot fails, and the timeout exit stands.
            _ => {
                // Each lane is read by the id it now has, so a restart the follow already resolved keeps its row.
                let ids: Vec<String> = picked.iter().map(|row| row.lane.clone()).collect();
                picked = match wait_rows(&target, &ids).await {
                    Ok(rows) => rows,
                    Err(_) => return print_waited(&picked, json, LaneExit::Timeout),
                };
                if hop_moved(&target, &mut picked).await.is_err()
                    || hop_restarted(&target, &mut picked).await.is_err()
                {
                    return print_waited(&picked, json, LaneExit::Timeout);
                }
            }
        }
    }
    print_snapshot(&picked, json)
}

/// The successor `frank lane move` named for a lane it cancelled: the row's successor, else the
/// lane in the cancel text. `None` for every other row.
fn moved_successor(row: &LaneRow) -> Option<String> {
    if row.state != LaneState::Cancelled {
        return None;
    }
    let named = frank_types::moved_to(row.error.as_deref()?)?;
    Some(row.successor.clone().unwrap_or_else(|| named.to_owned()))
}

/// Whether `wait` follows `row` to its settle: a lane still running, one moved on, or a failed one with a successor,
/// which the daemon may have restarted. The follow answers with the restart's row; a successor that is not a restart
/// answers with the failed row as it stands.
fn follows_on(row: &LaneRow) -> bool {
    waited_state(row) == LaneState::Running
        || moved_successor(row).is_some()
        || (row.state == LaneState::Failed && row.successor.is_some())
}

/// Replaces each moved lane in `picked` with the snapshot row of the lane that continues it.
async fn hop_moved(target: &Target, picked: &mut [LaneRow]) -> Result<(), ExitCode> {
    for row in picked.iter_mut() {
        while let Some(next) = moved_successor(row) {
            for found in wait_rows(target, std::slice::from_ref(&next)).await? {
                *row = found;
            }
        }
    }
    Ok(())
}

/// Replaces each failed lane in `picked` that has a successor the daemon restarted (a successor whose `revived_from`
/// names it) with the row of that restart, so a timeout reads the restart's state.
async fn hop_restarted(target: &Target, picked: &mut [LaneRow]) -> Result<(), ExitCode> {
    for row in picked.iter_mut() {
        if row.state != LaneState::Failed {
            continue;
        }
        let Some(next) = row.successor.clone() else {
            continue;
        };
        for found in wait_rows(target, std::slice::from_ref(&next)).await? {
            if found.revived_from.as_deref() == Some(row.lane.as_str()) {
                *row = found;
            }
        }
    }
    Ok(())
}

/// Prints `rows` with the status their states give: a timeout while any is still running.
fn print_snapshot(rows: &[LaneRow], json: bool) -> ExitCode {
    let states: Vec<LaneState> = rows.iter().map(waited_state).collect();
    let status = if states.contains(&LaneState::Running) {
        LaneExit::Timeout
    } else {
        wait_status(&states)
    };
    print_waited(rows, json, status)
}

/// One roster snapshot of the named lanes. A lane not on the roster is read by id, so an archived
/// lane is settled at once; an id the daemon does not hold is an input error.
async fn wait_rows(target: &Target, lanes: &[String]) -> Result<Vec<LaneRow>, ExitCode> {
    let rows = match lanes_read(target).await {
        Ok((_, rows, _)) => rows,
        Err(code) => return Err(code),
    };
    let mut picked = Vec::with_capacity(lanes.len());
    for lane in lanes {
        let row = match rows
            .iter()
            .find(|row| row.kind == RowKind::Lane && &row.lane == lane)
        {
            Some(row) => row.clone(),
            // Not on the roster: an archived lane is settled, so its row is final at once.
            None => match lane_row_at(target, lane).await {
                Ok(row) => row,
                Err(Failure::Exit(code)) => return Err(code),
                Err(Failure::Input(message)) => {
                    eprintln!("frank: {message}");
                    return Err(LaneExit::Usage.into());
                }
            },
        };
        picked.push(row);
    }
    Ok(picked)
}

/// Replaces each lane still `running` or moved in `picked`, in argument order, with the settled row
/// of the lane that finishes it.
async fn follow_running(
    target: &Target,
    picked: &mut [LaneRow],
    deadline: Option<tokio::time::Instant>,
) -> Result<(), ExitCode> {
    for row in picked.iter_mut() {
        if follows_on(row) {
            *row = settle(target, &row.lane, deadline).await?;
        }
    }
    Ok(())
}

/// One lane's row once it leaves `running`. A daemon that names `lane_follow` answers the follow
/// when the lane settles; one that does not is asked by id every poll. A Running answer is asked
/// again after the poll, and a cut while the daemon reloads itself redials and asks again. A lane
/// `frank lane move` cancelled is followed on to its successor, whose row is returned.
async fn settle(
    target: &Target,
    lane: &str,
    deadline: Option<tokio::time::Instant>,
) -> Result<LaneRow, ExitCode> {
    // The one reattach deadline every redial of this follow shares: `deadline` (wait()'s --timeout)
    // when given, else the first cut plus target.wait, set once in the cut arm below. It is never
    // reset -- not when a call is answered, not when a connection stayed up a full wait -- so
    // repeated cuts still end at it. Until the first cut with no outer deadline it stays None and
    // the first dial gets a fresh target.wait.
    let mut reattach_deadline = deadline;
    let mut lane = lane.to_owned();
    'dial: loop {
        let (mut client, negotiated) = match reattach_deadline {
            None => dial(target).await?,
            Some(end) => {
                dial_within(
                    target,
                    end.saturating_duration_since(tokio::time::Instant::now()),
                    true,
                )
                .await?
            }
        };
        let follows = negotiated.capabilities.has(LANE_FOLLOW);
        loop {
            let op = if follows {
                Op::LaneFollow(commands::lane_follow::LaneFollow { lane: lane.clone() })
            } else {
                Op::Lanes(commands::lanes::Lanes {
                    lane: Some(lane.clone()),
                    running_or_under: None,
                })
            };
            let lanes = match client.call(op).await {
                Ok(ServerMsg::Lanes { lanes, .. }) => lanes,
                Ok(other) => return Err(unexpected(&other)),
                Err(error) if connection_cut(&error) => {
                    // A cut from a completed reload, or from a daemon that never reloaded, is redialed
                    // against the one reattach deadline: wait()'s --timeout when given, else the first
                    // cut plus target.wait, computed here once and never reset, so a connection that
                    // stayed up a full wait earns no fresh clock and repeated cuts end at that deadline.
                    // Each redial is bounded by what is left of it (dial_within above; nothing left
                    // stops at once); REATTACH_POLL spaces the redials; the timeout_at in wait() still
                    // caps the whole follow at --timeout.
                    let now = tokio::time::Instant::now();
                    let end = *reattach_deadline
                        .get_or_insert_with(|| now.checked_add(target.wait).unwrap_or(now));
                    if now >= end {
                        return Err(call_failure(error));
                    }
                    tokio::time::sleep(crate::held::REATTACH_POLL).await;
                    continue 'dial;
                }
                Err(error) => return Err(call_failure(error)),
            };
            // A follow answers with the row of the lane it settled, which is a restart when the lane failed.
            let Some(row) = lanes
                .into_iter()
                .find(|row| row.kind == RowKind::Lane && (follows || row.lane == lane))
            else {
                eprintln!("frank: unknown lane {lane}");
                return Err(LaneExit::NotFound.into());
            };
            lane.clone_from(&row.lane);
            if let Some(next) = moved_successor(&row) {
                lane = next;
                continue;
            }
            if waited_state(&row) != LaneState::Running {
                return Ok(row);
            }
            tokio::time::sleep(target.poll).await;
        }
    }
}

fn print_waited(rows: &[LaneRow], json: bool, status: LaneExit) -> ExitCode {
    let written = if json {
        match serde_json::to_string(rows) {
            Ok(text) => daemon_out::line(text),
            Err(error) => return encode_error("lanes", error),
        }
    } else {
        rows.iter().try_for_each(|row| {
            daemon_out::line(format_args!("{} {}", row.lane, state_word(row)))
        })
    };
    daemon_out::code(written, status.into())
}

/// What one `/review` spawn started, and the line saying why it stopped early when it did.
pub struct ReviewSpawn {
    /// The lanes that started, in the order they were asked for.
    pub lanes: Vec<String>,
    /// What the daemon warned about the lanes above: admitted, but a later write failed.
    pub warnings: Vec<String>,
    /// Why a later lane was not started; the lanes above still run.
    pub error: Option<String>,
}

/// One reviewer lane's line for the chat's `/review`.
pub struct ReviewLane {
    pub lane: String,
    /// The lane's VERDICT line, when its transcript holds one.
    pub verdict: Option<String>,
    /// The lane's state, `None` when the daemon holds no readable row for it.
    pub state: Option<LaneState>,
    /// Why the lane could not be read at all, or why it failed: the daemon fills the row's `error`
    /// for a lane that settled `failed` or out of budget.
    pub error: Option<String>,
}

/// The daemon's socket and its reattach wait, for the chat's `/review`. `Err` carries the line the
/// chat shows: the `frank lane` verbs have a stderr of their own, and a chat command has none.
fn review_target(trust_override: Option<bool>) -> Result<(DaemonPaths, Duration, Option<String>), String> {
    let setup = Setup::load(trust_override).map_err(|error| format!("{error:#}"))?;
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let paths = DaemonPaths::resolve(daemon.lane_daemon_dir(), &setup.agent_dir)
        .map_err(|error| format!("daemon.dir: {error}"))?;
    Ok((paths, daemon.reattach_wait(), shell_lane(&setup.agent_dir)))
}

/// One read for the chat's `/review`: the `frank lane` reads print their cause and exit, and this
/// path has no stderr, so the cause comes back as the error text instead.
async fn review_read(paths: &DaemonPaths, wait: Duration, op: Op) -> Result<ServerMsg, String> {
    let answer = crate::held::retry_while_down(
        wait,
        |error| reload_cut(paths, error),
        || {
            let paths = paths.clone();
            let op = op.clone();
            async move {
                let mut client = UnixClient::connect(&paths.socket()).await?;
                let negotiated = client.hello().await?;
                let reply = client.call(op).await?;
                Ok::<_, ClientError>((negotiated, reply))
            }
        },
    )
    .await;
    match answer {
        Ok(Ok((_, reply))) => Ok(reply),
        Err(error) => Err(format!("{error:#}")),
        Ok(Err(error)) => Err(client_error_text(&error)),
    }
}

/// One quiet dial for the chat's `/review`, as `review_read` is one quiet read.
async fn review_connect(
    trust_override: Option<bool>,
) -> Result<(UnixClient, Negotiated, Option<String>), String> {
    let (paths, wait, starter) = review_target(trust_override)?;
    let dialed = crate::held::retry_while_down(
        wait,
        |error| reload_cut(&paths, error),
        || {
            let paths = paths.clone();
            async move {
                let mut client = UnixClient::connect(&paths.socket()).await?;
                let negotiated = client.hello().await?;
                Ok::<_, ClientError>((client, negotiated))
            }
        },
    )
    .await;
    match dialed {
        Ok(Ok((client, negotiated))) => Ok((client, negotiated, starter)),
        Err(error) => Err(format!("{error:#}")),
        Ok(Err(error)) => Err(client_error_text(&error)),
    }
}

/// The spawn of every reviewer lane `/review` runs over one diff: one lane per entry of
/// `models` on the `seat` role, all in `cwd`. A lane that failed to start does not lose the lanes
/// that started before it: their ids come back with the line saying why it stopped.
pub async fn spawn_reviewers(
    trust_override: Option<bool>,
    prompt: &str,
    cwd: &Path,
    seat: &str,
    models: &[Option<(String, Option<ThinkingLevel>)>],
    review_head: Option<&str>,
) -> ReviewSpawn {
    let mut lanes = Vec::with_capacity(models.len());
    let mut warnings = Vec::new();
    let (mut client, negotiated, starter) = match review_connect(trust_override).await {
        Ok(connected) => connected,
        Err(error) => return ReviewSpawn { lanes, warnings, error: Some(error) },
    };
    if let Some(refusal) = lane_brief_refusal(negotiated.minor, &negotiated.capabilities) {
        return ReviewSpawn {
            lanes,
            warnings,
            error: Some(refusal),
        };
    }
    let lane_target = LaneTarget::Local {
        cwd: cwd.to_path_buf(),
        transcripts: None,
        resume: None,
    };
    for (model, thinking) in models.iter().map(|e| match e { Some((id, l)) => (Some(id.clone()), *l), None => (None, None) }) {
        let op = Op::SpawnLane(Box::new(SpawnLaneRequest {
            gate_handoff: false, result_check: false, approval_target: None, task: prompt.to_owned(),
            goal: Some(prompt.to_owned()),
            role: Some(seat.to_owned()),
            parent: None,
            starter: starter.clone(),
            // A CLI `lane start` has no queue behind it.
            queued_at_ms: None,
            target: lane_target.clone(),
            write: false,
            isolated: false,
            shared: false,
            budget: LaneBudget::default(),
            agent: None,
            key: None,
            label: None,
            concurrency: None,
            profile: frank_settings::profile_override(),
            thinking,
            approval_mode: None,
            priority: None,
            model,
            model_grants: BTreeMap::new(),
            role_routes: BTreeMap::new(),
            chain: Vec::new(),
            delegable: None,
            experiment: None,
            arm: None,
            plan: None,
            trigger: Some(frank_types::LaneTrigger::Person),
            width: None,
            width_cap: None,
            reviewers: None,
            context: None,
            delegation: None,
            tools: None,
            revive: None,
            // The head this panel reviews, when the prompt named one, so the roster row carries
            // it and a task-tool launch on the same head and model can refuse against it.
            review_head: review_head.map(str::to_owned),
            report_to: None,
            hub_cwd: None,
            trust: None,
        }));
        match client.call(op).await {
            Ok(ServerMsg::LaneSpawned { lane, warnings: warned, .. }) => {
                lanes.push(lane.lane);
                warnings.extend(warned);
            }
            Ok(_) => {
                return ReviewSpawn {
                    lanes,
                    warnings,
                    error: Some("the daemon answered the review spawn with another reply".to_owned()),
                };
            }
            Err(error) => {
                return ReviewSpawn {
                    lanes,
                    warnings,
                    error: Some(client_error_text(&error)),
                };
            }
        }
    }
    ReviewSpawn { lanes, warnings, error: None }
}

/// The verdict line of every lane in `lanes` once each leaves `running`, or the state it holds when
/// `timeout` runs out first; a `timeout` of zero waits with no deadline. A lane the daemon cannot
/// read comes back with its cause and does not hold the others up.
pub async fn review_verdicts(
    trust_override: Option<bool>,
    lanes: &[String],
    timeout: Duration,
) -> Result<Vec<ReviewLane>, String> {
    let (paths, wait, _) = review_target(trust_override)?;
    let started = Instant::now();
    loop {
        let roster = match review_read(
            &paths,
            wait,
            Op::Lanes(commands::lanes::Lanes { lane: None, running_or_under: None }),
        )
        .await?
        {
            ServerMsg::Lanes { lanes: rows, .. } => rows,
            _ => return Err("the daemon answered the review wait with another reply".to_owned()),
        };
        let mut picked = Vec::with_capacity(lanes.len());
        for id in lanes {
            let found = roster
                .iter()
                .find(|row| row.kind == RowKind::Lane && &row.lane == id)
                .cloned();
            let row = match found {
                Some(row) => Ok(row),
                None => {
                    let read = review_read(
                        &paths,
                        wait,
                        Op::Lanes(commands::lanes::Lanes {
                            lane: Some(id.clone()),
                            running_or_under: None,
                        }),
                    )
                    .await;
                    match read {
                        Ok(ServerMsg::Lanes { lanes: rows, .. }) => rows
                            .into_iter()
                            .find(|row| row.kind == RowKind::Lane)
                            .ok_or_else(|| format!("the daemon holds no lane {id}")),
                        Ok(_) => {
                            Err("the daemon answered the review wait with another reply".to_owned())
                        }
                        Err(error) => Err(error),
                    }
                }
            };
            picked.push(match row {
                Ok(row) => {
                    let verdict = transcript_of(&row).ok().and_then(|path| {
                        frank_session::session::lane_report::reviewer_verdict_line_at(&path, row.settled_at)
                    });
                    ReviewLane {
                        lane: row.lane.clone(),
                        verdict,
                        state: Some(waited_state(&row)),
                        error: row.error.clone(),
                    }
                }
                Err(error) => ReviewLane {
                    lane: id.clone(),
                    verdict: None,
                    state: None,
                    error: Some(error),
                },
            });
        }
        let running = picked
            .iter()
            .any(|lane| lane.state == Some(LaneState::Running));
        if !running || (!timeout.is_zero() && started.elapsed() >= timeout) {
            return Ok(picked);
        }
        tokio::time::sleep(WAIT_POLL).await;
    }
}

pub use crate::revive_cmd::{revive, revive_batch, revive_op};

/// The verbs of `frank lane board`, as the CLI takes them. `Claim` and `Update` read the task's
/// current revision from the board, so the user passes none.
pub enum BoardVerb {
    Add {
        title: String,
        deps: Vec<String>,
        write_scope: Vec<String>,
    },
    Claim {
        id: String,
    },
    Update {
        id: String,
        action: String,
        title: Option<String>,
        write_scope: Option<Vec<String>>,
        deps: Option<Vec<String>>,
    },
}

/// The CLI's update action names, mapped onto the board's actions. `None` for any other name.
fn update_action(name: &str) -> Option<UpdateAction> {
    Some(match name {
        "release" => UpdateAction::Release,
        "complete" => UpdateAction::Complete,
        "reopen" => UpdateAction::Reopen,
        "edit" => UpdateAction::Edit,
        "set-deps" => UpdateAction::SetDeps,
        "drop" => UpdateAction::Drop,
        _ => return None,
    })
}

/// The parent of the only board the daemon holds; `cli` when there is not exactly one.
fn default_parent(boards: &[Snapshot]) -> String {
    match boards {
        [only] => only.parent.clone(),
        _ => "cli".to_owned(),
    }
}

/// The current revision of task `id` on `parent`'s board: the value a claim or update echoes back.
fn task_revision(boards: &[Snapshot], parent: &str, id: &str) -> Result<u64, String> {
    let board = boards
        .iter()
        .find(|board| board.parent == parent)
        .ok_or_else(|| {
            "no board holds this session's tasks: pass --parent SESSION to name the board, or add a task with `frank lane board add <title>` to open one; `frank board` lists the boards"
                .to_owned()
        })?;
    board
        .tasks
        .iter()
        .find(|view| view.task.id == id)
        .map(|view| view.task.revision)
        .ok_or_else(|| {
            format!("no task {id} on that board: pass --parent SESSION to name its board; `frank board` lists the tasks")
        })
}

/// `frank lane board add|claim|update`: one board call. `parent` defaults to the only board and
/// `lane` to `cli`. An unknown update action exits 2 before anything is sent.
pub async fn board_call(
    trust_override: Option<bool>,
    parent: Option<&str>,
    lane: Option<&str>,
    verb: BoardVerb,
    json: bool,
) -> ExitCode {
    if let BoardVerb::Update { action, .. } = &verb
        && update_action(action).is_none()
    {
        eprintln!(
            "frank: unknown board action {action}: use release, complete, reopen, edit, set-deps or drop"
        );
        return LaneExit::Usage.into();
    }
    let (mut client, _) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    let needs_boards =
        parent.is_none() || matches!(verb, BoardVerb::Claim { .. } | BoardVerb::Update { .. });
    let boards = if needs_boards {
        match boards_on(&mut client).await {
            Ok(boards) => boards,
            Err(code) => return code,
        }
    } else {
        Vec::new()
    };
    let parent = parent.map_or_else(|| default_parent(&boards), str::to_owned);
    let call = match verb {
        BoardVerb::Add {
            title,
            deps,
            write_scope,
        } => Call::Add {
            title,
            deps,
            write_scope,
        },
        BoardVerb::Claim { id } => match task_revision(&boards, &parent, &id) {
            Ok(revision) => Call::Claim {
                id,
                revision: Some(revision),
            },
            Err(message) => {
                eprintln!("frank: {message}");
                return LaneExit::Failed.into();
            }
        },
        BoardVerb::Update {
            id,
            action,
            title,
            write_scope,
            deps,
        } => {
            let Some(action) = update_action(&action) else {
                return LaneExit::Usage.into();
            };
            match task_revision(&boards, &parent, &id) {
                Ok(revision) => Call::Update {
                    id,
                    revision,
                    action,
                    title,
                    write_scope,
                    deps,
                },
                Err(message) => {
                    eprintln!("frank: {message}");
                    return LaneExit::Failed.into();
                }
            }
        }
    };
    let op = Op::Board(commands::board::Board {
        parent,
        lane: lane.unwrap_or("cli").to_owned(),
        call,
    });
    match call_on(&mut client, op).await {
        Ok(ServerMsg::Board { tasks, .. }) => print_board_reply(&tasks, json),
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// The board after a call: the task table, or the tasks as one JSON array.
fn print_board_reply(tasks: &[View], json: bool) -> ExitCode {
    let written = if json {
        match serde_json::to_string(tasks) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode tasks: {error}");
                return LaneExit::Failed.into();
            }
        }
    } else {
        print_task_rows(tasks)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

/// `frank msg`: send `text` to the hub agent or the daemon session `to`, from no session. Exit 1
/// when any recipient did not get it.
pub async fn msg(
    trust_override: Option<bool>,
    to: &str,
    text: &str,
    json: bool,
    urgent: bool,
) -> ExitCode {
    // A lane's shell names itself and its directory: `root` then means that lane's project's root
    // chat, and its send to that root is the lane's rather than the root's own. Any other shell
    // names only its directory, so a cwd in no project is refused instead of opening a hub.
    let op = Op::Msg(commands::msg::Msg {
        to: to.to_owned(),
        text: text.to_owned(),
        urgent,
        lane: calling_lane(),
        cwd: std::env::current_dir().ok(),
    });
    let answer = if urgent {
        match connect(trust_override).await {
            Ok((mut client, negotiated)) => {
                if negotiated.capabilities.has(MSG_URGENT) {
                    call_on(&mut client, op).await
                } else {
                    eprintln!(
                        "frank: the daemon names no msg_urgent capability, so it cannot take urgent mail; restart it with frank daemon restart"
                    );
                    Err(LaneExit::Failed.into())
                }
            }
            Err(code) => Err(code),
        }
    } else {
        request(trust_override, op).await
    };
    let receipts = match answer {
        Ok(ServerMsg::Receipts { receipts, .. }) => receipts,
        Ok(other) => return unexpected(&other),
        Err(code) => return code,
    };
    let written = if json {
        match serde_json::to_string(&receipts) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode receipts: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        receipts.iter().try_for_each(print_receipt)
    };
    let status = if msg_failed(&receipts) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    daemon_out::code(written, status)
}

/// `frank mail`: print the hub mail queued for `session`, one envelope per line, or one JSON object per
/// line with `json`. A drain advances the session's cursor unless `peek`. With `follow`, poll every
/// `interval` seconds and print new mail until the process is stopped.
pub async fn mail(
    trust_override: Option<bool>,
    session: &str,
    peek: bool,
    follow: bool,
    interval: u64,
    json: bool,
) -> ExitCode {
    // The last `seq` printed. Only a peek sends it as `after`: a read with `after` consumes nothing.
    let mut after: Option<u64> = None;
    loop {
        let op = Op::MailInbox(commands::msg::MailInbox {
            session: session.to_owned(),
            peek,
            after: after.filter(|_| peek),
        });
        let (mut client, negotiated) = match connect(trust_override).await {
            Ok(connected) => connected,
            Err(code) => return code,
        };
        if !negotiated.capabilities.has(MAIL_INBOX) {
            eprintln!(
                "frank: the daemon names no mail_inbox capability, so it cannot read mail; restart it with frank daemon restart"
            );
            return LaneExit::Failed.into();
        }
        let messages = match call_on(&mut client, op).await {
            Ok(ServerMsg::MailInbox { messages, .. }) => messages,
            Ok(other) => return unexpected(&other),
            Err(code) => return code,
        };
        let fresh: Vec<_> = messages
            .iter()
            .filter(|message| after.is_none_or(|seq| message.seq > seq))
            .collect();
        after = fresh.iter().map(|message| message.seq).max().or(after);
        let written = fresh
            .into_iter()
            .try_for_each(|message| print_mail(message, json));
        if !follow || written.is_err() {
            return daemon_out::code(written, ExitCode::SUCCESS);
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

fn print_mail(message: &frank_rpc::protocol::MailMessage, json: bool) -> io::Result<()> {
    if json {
        let text = serde_json::to_string(message).map_err(io::Error::other)?;
        daemon_out::line(text)
    } else {
        daemon_out::line(format_args!(
            "{}: {}",
            message.from,
            message.body.replace('\n', " ")
        ))
    }
}

fn print_receipt(receipt: &MsgReceipt) -> io::Result<()> {
    if receipt.delivered {
        daemon_out::line(format_args!("{} queued", receipt.to))
    } else {
        match &receipt.reason {
            Some(reason) => daemon_out::line(format_args!("{} undelivered {reason}", receipt.to)),
            None => daemon_out::line(format_args!("{} undelivered", receipt.to)),
        }
    }
}

/// Whether any receipt says its recipient did not get the message.
fn msg_failed(receipts: &[MsgReceipt]) -> bool {
    receipts.iter().any(|receipt| !receipt.delivered)
}

/// The inputs of `frank lane spawn`, one per flag so the CLI wiring stays a plain copy.
pub struct SpawnOpts {
    pub task: String,
    pub role: Option<String>,
    pub write: bool,
    pub isolated: bool,
    /// Share the `cwd` checkout instead of giving a write lane its own worktree.
    pub shared: bool,
    /// Send `task` as the lane's whole brief: no goal, so the daemon runs it unrendered.
    pub verbatim: bool,
    /// The playbook that fills the brief, as a task item's `playbook` field names it, with `task` as the goal.
    /// Absent, `task` stands as the brief.
    pub playbook: Option<String>,
    pub parent: Option<String>,
    pub cwd: Option<PathBuf>,
    pub repo: Option<String>,
    pub base: Option<String>,
    pub key: Option<String>,
    pub machine: Option<String>,
    pub label: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    /// The lane's build priority level, one of the `[priority.<level>]` names. None sets no `BUILD_PRIORITY`.
    pub priority: Option<String>,
    pub profile: Option<String>,
    pub model: Option<String>,
    /// Repeated `SEAT=MODEL` grants for the lane's tree.
    pub model_for: Vec<String>,
    /// The brief's `delegable` slot. None renders `delegable: none`.
    pub delegable: Option<String>,
    /// The experiment, arm and plan tags. They travel on the wire and are recorded beside the lane, not on its row.
    pub experiment: Option<String>,
    pub arm: Option<String>,
    pub plan: Option<String>,
    pub resume: Option<PathBuf>,
    pub budget: Vec<String>,
    /// The `--report-to` target: a session id, or a file the lane's reports are appended to.
    pub report_to: Option<String>,
    pub json: bool,
}

/// The request for a schedule, whose brief is `opts.task` as written. `--playbook` is read by `frank lane
/// spawn` only, so a schedule that names one is refused rather than run without it.
pub fn spawn_request(opts: &SpawnOpts) -> Result<SpawnLaneRequest, String> {
    if opts.playbook.is_some() {
        return Err("--playbook: a schedule does not fill a playbook; give the brief as --task".to_owned());
    }
    lane_request(opts, &opts.task)
}

/// The `--report-to` value the daemon reads. A file target is made absolute here, because the daemon
/// runs in its own directory; a session id passes as it was given.
fn report_target(target: &str) -> Result<String, String> {
    if !frank_rpc::commands::spawn_lane::is_report_file(target) {
        return Ok(target.to_owned());
    }
    let path = match target.strip_prefix("~/") {
        Some(rest) => PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| "--report-to: HOME is not set".to_owned())?,
        )
        .join(rest),
        None => PathBuf::from(target),
    };
    std::path::absolute(path)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| format!("--report-to: {error}"))
}

/// The request that starts a lane whose brief is `task`.
fn lane_request(opts: &SpawnOpts, task: &str) -> Result<SpawnLaneRequest, String> {
    let budget = parse_budget(&opts.budget).map_err(|message| format!("--budget: {message}"))?;
    let model_grants = parse_model_for(&opts.model_for).map_err(|message| format!("--model-for: {message}"))?;
    let target = crate::lane_spawn_brief::spawn_target(opts)?;
    // An operator spawn of a reviewer/verifier seat registers a running reviewer the task
    // tool's running check must see, so it carries the head its task names — the same read the
    // task tool makes at launch (`spawn.rs` head recording). Every other seat carries none.
    let role = opts.role.clone().unwrap_or_else(|| "task".to_owned());
    let review_head = (role == "reviewer" || role == "verifier")
        .then(|| frank_archive::session_archive::head_sha_of(task).ok().flatten())
        .flatten();
    Ok(SpawnLaneRequest {
        gate_handoff: false, result_check: false, approval_target: None, task: task.to_owned(),
        // An absent goal is the wire's verbatim request: the daemon runs `task` as it is.
        goal: (!opts.verbatim).then(|| task.to_owned()),
        role: Some(role),
        parent: opts.parent.clone(),
        // Set by `frank lane spawn` alone: a schedule fires long after the shell that made it.
        starter: None,
        // A CLI `lane start` has no queue behind it.
        queued_at_ms: None,
        target,
        write: opts.write,
        isolated: opts.isolated,
        shared: opts.shared,
        budget,
        agent: None,
        key: opts.key.clone(),
        label: opts.label.clone(),
        concurrency: None,
        profile: opts
            .profile
            .clone()
            .or_else(frank_settings::profile_override),
        thinking: opts.thinking,
        approval_mode: None,
        priority: opts.priority.clone(),
        model: opts.model.clone(),
        model_grants,
        role_routes: BTreeMap::new(),
        chain: Vec::new(),
        delegable: opts.delegable.clone(),
        experiment: opts.experiment.clone(),
        arm: opts.arm.clone(),
        plan: opts.plan.clone(),
        trigger: Some(frank_types::LaneTrigger::Person),
        width: None,
        width_cap: None,
        reviewers: None,
        context: None,
        // An operator-spawned lane has no `task`-call parent to cap at.
        delegation: None,
        tools: None,
        revive: None,
        review_head,
        report_to: opts
            .report_to
            .as_deref()
            .map(report_target)
            .transpose()?,
        hub_cwd: None,
        // Set by `frank lane spawn` alone, from its `--approve` or `--no-approve`: a schedule has none.
        trust: None,
    })
}

/// The lane whose shell runs this command, which its shell commands carry in their environment with
/// the scope of its daemon, the canonical agent directory. `None` when the daemon of `agent_dir` is
/// asked from a shell of another daemon's lane, whose lane id would name nothing there.
fn shell_lane(agent_dir: &Path) -> Option<String> {
    use frank_proc::process_groups::{LANE_OWNER_MARKER, LANE_SCOPE_MARKER};
    let scope = std::env::var_os(LANE_SCOPE_MARKER)?;
    let asked = std::fs::canonicalize(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
    if asked.to_string_lossy() != scope.to_string_lossy() {
        return None;
    }
    std::env::var(LANE_OWNER_MARKER).ok().filter(|lane| !lane.is_empty())
}

/// `frank lane spawn`: start one lane, then print its row, or the row as one JSON value.
pub async fn spawn(trust_override: Option<bool>, opts: &SpawnOpts) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    if let Some(level) = &opts.priority {
        if let Err(message) = frank_settings::priority::check_level(&setup.global_only.settings, level) {
            eprintln!("frank: --priority: {message}");
            return LaneExit::Usage.into();
        }
    }
    let brief = match crate::lane_spawn_brief::spawn_brief(&setup, opts) {
        Ok(brief) => brief,
        Err(message) => {
            for line in message.lines() {
                eprintln!("frank: {line}");
            }
            return LaneExit::Failed.into();
        }
    };
    let request = match lane_request(opts, &brief) {
        Ok(request) => SpawnLaneRequest { starter: shell_lane(&setup.agent_dir), trust: trust_override, ..request },
        Err(message) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
    };
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(refusal) = lane_brief_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {refusal}");
        return LaneExit::Failed.into();
    }
    if request.report_to.is_some() && !negotiated.capabilities.has(REPORT_TO) {
        eprintln!(
            "frank: the daemon names no report_to capability, so it cannot route --report-to; restart it with frank daemon restart"
        );
        return LaneExit::Failed.into();
    }
    let op = Op::SpawnLane(Box::new(request));
    match call_on(&mut client, op).await {
        Ok(ServerMsg::LaneSpawned { lane, warnings, .. }) => {
            for warning in &warnings {
                eprintln!("{warning}");
            }
            print_spawned(*lane, opts.json)
        }
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// Parse repeated `KEY=N` entries into the lane's budget. Keys are the wire's `LaneBudget` fields
/// without the `max` prefix.
fn parse_budget(entries: &[String]) -> Result<LaneBudget, String> {
    const KEYS: &str = "requests, inputTokens, outputTokens, usdMicros, wallSecs, accountUsage";
    let mut budget = LaneBudget::default();
    for entry in entries {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| format!("'{entry}' is not KEY=N; keys: {KEYS}"))?;
        if key == "accountUsage" {
            if budget.max_account_usage.is_some() {
                return Err(format!("'{key}' is given twice"));
            }
            let percent: u32 = value
                .parse()
                .map_err(|_| format!("'{value}' in '{entry}' is not a whole number"))?;
            if !(1..=100).contains(&percent) {
                return Err(format!(
                    "'{value}' in '{entry}' is not a percent from 1 to 100"
                ));
            }
            budget.max_account_usage = Some(percent);
            continue;
        }
        let slot = match key {
            "requests" => &mut budget.max_requests,
            "inputTokens" => &mut budget.max_input_tokens,
            "outputTokens" => &mut budget.max_output_tokens,
            "usdMicros" => &mut budget.max_usd_micros,
            "wallSecs" => &mut budget.max_wall_secs,
            _ => return Err(format!("unknown key '{key}' in '{entry}'; keys: {KEYS}")),
        };
        if slot.is_some() {
            return Err(format!("'{key}' is given twice"));
        }
        *slot = Some(
            value
                .parse()
                .map_err(|_| format!("'{value}' in '{entry}' is not a whole number"))?,
        );
    }
    Ok(budget)
}

/// Parse repeated `SEAT=MODEL` entries into the lane tree's per-seat model grants.
fn parse_model_for(entries: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut grants = BTreeMap::new();
    for entry in entries {
        let (seat, model) = entry
            .split_once('=')
            .filter(|(seat, model)| !seat.is_empty() && !model.is_empty())
            .ok_or_else(|| format!("'{entry}' is not SEAT=MODEL"))?;
        grants.insert(seat.to_owned(), model.to_owned());
    }
    Ok(grants)
}

/// The spawned lane's id, or its row as one JSON value. Spawn and revive both print through here.
pub(crate) fn print_spawned(lane: LaneRow, json: bool) -> ExitCode {
    let written = if json {
        match serde_json::to_string(&lane) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode lane: {error}");
                return LaneExit::Failed.into();
            }
        }
    } else {
        daemon_out::line(&lane.lane)
    };
    daemon_out::code(written, LaneExit::Ok.into())
}

/// The host as the host column and the where-it-runs line name it: `local` for this machine.
fn host_label(settings: &Settings, host: &str) -> String {
    if is_this_machine(settings, host) {
        LOCAL.to_owned()
    } else {
        host.to_owned()
    }
}

/// The where-it-runs line after the lane table, for the lanes listed.
fn where_line(
    lanes: &[LaneRow],
    settings: &Settings,
    steps: &BTreeMap<String, Steps>,
) -> io::Result<()> {
    let hosts: Vec<String> = lanes
        .iter()
        .filter(|row| row.kind == RowKind::Lane && matches!(row.state, LaneState::Running | LaneState::Unknown))
        .map(|row| host_label(settings, &row.host))
        .collect();
    let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
    let runs = where_runs::summary(&hosts, steps, |host| host_glyph(settings, host));
    match where_runs::line(&runs) {
        Some(line) => daemon_out::line(line),
        None => Ok(()),
    }
}

/// One column of `frank lane list`: its title, the width its cell is padded to (`0` leaves it
/// unpadded), whether it is right-aligned, and whether it stays whole on a terminal.
struct TableColumn {
    title: &'static str,
    width: usize,
    right: bool,
    whole: bool,
}

const fn column(title: &'static str, width: usize, right: bool, whole: bool) -> TableColumn {
    TableColumn {
        title,
        width,
        right,
        whole,
    }
}

/// The columns of `frank lane list`, in print order.
const TABLE_COLUMNS: [TableColumn; 28] = [
    column("lane", 12, false, true),
    column("kind", 4, false, false),
    column("name", 24, false, true),
    column("host", 12, false, false),
    column("parent", 32, false, false),
    column("depth", 5, true, false),
    column("seat", 16, false, false),
    column("tier", 7, false, false),
    column("model", 28, false, false),
    column("state", 9, false, true),
    column("link", 16, false, false),
    column("tokens", 10, true, false),
    column("cost", 12, true, false),
    column("cpu", 7, true, false),
    column("rss", 8, true, false),
    column("mem", 8, true, false),
    column("foot", 8, true, false),
    column("cpu_s", 8, true, false),
    column("peak", 8, true, false),
    column("cc_s", 8, true, false),
    column("cc_peak", 8, true, false),
    column("action", 10, false, false),
    column("revivable", 9, false, false),
    column("report", 6, false, false),
    column("workflow", 16, false, false),
    column("transcript", 0, false, false),
    column("placed", 0, false, false),
    column("error", 0, false, false),
];

/// The cells of one lane row, in `TABLE_COLUMNS` order. `name` is the name the spawn gave it,
/// `workflow` the workflow check's verdict once the lane settled, `transcript` the lane's session
/// file. `cpu` and `rss` are a running lane's live children, `-` where the daemon sent none. `mem`
/// is the estimated bytes the daemon holds for the lane's chat and `foot` the daemon footprint
/// share, both in MiB.
fn lane_cells(row: &LaneRow, footer: &FooterLook, settings: &Settings) -> Vec<String> {
    vec![
        row.lane.to_string(),
        match row.kind {
            RowKind::Lane => "lane",
            RowKind::Job => "job",
        }
        .to_owned(),
        row.label.as_deref().unwrap_or("-").to_owned(),
        format!("{} {}", host_glyph(settings, &row.host), row.host),
        row.parent.as_deref().unwrap_or("-").to_owned(),
        // roster stores the first lane at 0; tools see 1
        row.depth.saturating_add(1).to_string(),
        if row.seat.is_empty() {
            "-".to_owned()
        } else {
            row.seat.clone()
        },
        row.tier.as_str().to_owned(),
        row.model.as_deref().unwrap_or("-").to_owned(),
        if row.throttled {
            "throttled".to_owned()
        } else if row.stalled {
            "stalled".to_owned()
        } else {
            state_word(row).to_owned()
        },
        row.remote
            .as_ref()
            .map_or_else(|| "-".to_owned(), |remote| link_word(&remote.link)),
        row.tokens
            .map_or("-".to_owned(), |tokens| tokens.to_string()),
        row.cost_micros.map_or("-".to_owned(), |micros| {
            i64::try_from(micros)
                .ok()
                .and_then(|micros| micros.checked_mul(1000))
                .map_or_else(|| "n/a".to_owned(), |nano| usd_text(nano, footer))
        }),
        row.cpu.map_or("-".to_owned(), |cpu| format!("{cpu:.1}")),
        row.rss.map_or("-".to_owned(), |rss| rss.to_string()),
        row.in_daemon
            .map_or("-".to_owned(), |b| format!("{:.1}", b as f64 / 1_048_576.0)),
        row.daemon_footprint
            .map_or("-".to_owned(), |b| format!("{:.1}", b as f64 / 1_048_576.0)),
        row.procs
            .map_or("-".to_owned(), |p| format!("{:.1}", p.cpu_secs)),
        row.procs.map_or("-".to_owned(), |p| p.peak_rss.to_string()),
        row.procs
            .map_or("-".to_owned(), |p| format!("{:.1}", p.compile_cpu_secs)),
        row.procs
            .map_or("-".to_owned(), |p| p.compile_peak_rss.to_string()),
        row.action.to_string(),
        yes_no(row.revivable).to_owned(),
        yes_no(row.report.is_some()).to_owned(),
        row.workflow
            .as_ref()
            .map_or_else(|| "-".to_owned(), ToString::to_string),
        row.transcript
            .as_deref()
            .map_or("-".into(), |path| path.display().to_string()),
        if row.placed.is_empty() {
            "-".to_owned()
        } else {
            row.placed.clone()
        },
        row.error
            .as_deref()
            .map_or_else(|| "-".to_owned(), |error| error.replace('\n', " ")),
    ]
}

/// The columns a line shows, as indexes into `TABLE_COLUMNS`. Piped output (`width` `None`) shows
/// all of them. On a terminal every `whole` column stays, and each other column is kept, in print
/// order, only while the line still fits `width`. `measured` is each column's widest cell.
fn shown_columns(measured: &[usize], width: Option<usize>) -> Vec<usize> {
    let all: Vec<usize> = (0..TABLE_COLUMNS.len()).collect();
    let Some(width) = width else {
        return all;
    };
    let line_width = |picked: &[usize]| {
        picked.iter().map(|&i| measured[i]).sum::<usize>() + 2 * picked.len().saturating_sub(1)
    };
    let mut picked: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&i| TABLE_COLUMNS[i].whole)
        .collect();
    for i in all {
        if TABLE_COLUMNS[i].whole {
            continue;
        }
        let mut candidate = picked.clone();
        candidate.push(i);
        candidate.sort_unstable();
        if line_width(&candidate) <= width {
            picked = candidate;
        }
    }
    picked
}

/// A cell's width: its terminal cells on a terminal (a wide glyph such as the host's 💻 takes two),
/// its characters when piped, as the format strings it replaces counted them.
fn measure(cell: &str, terminal: bool) -> usize {
    if terminal {
        visible_width(cell)
    } else {
        cell.chars().count()
    }
}

/// Pads a cell to `width` on the side its alignment names.
fn pad_cell(cell: &str, width: usize, right: bool, terminal: bool) -> String {
    let fill = " ".repeat(width.saturating_sub(measure(cell, terminal)));
    if right {
        fill + cell
    } else {
        cell.to_owned() + &fill
    }
}

/// The width of one printed line: each shown cell padded to `pad(column)` (the last one not
/// padded), two spaces between cells.
fn line_length(shown: &[usize], line: &[String], terminal: bool, pad: impl Fn(usize) -> usize) -> usize {
    let cells: usize = shown
        .iter()
        .enumerate()
        .map(|(n, &i)| {
            let len = measure(&line[i], terminal);
            if n + 1 == shown.len() {
                len
            } else {
                len.max(pad(i))
            }
        })
        .sum();
    cells + 2 * shown.len().saturating_sub(1)
}

/// A header line, then one row per lane, the host column led by its glyph (`host_glyph`). `width`
/// is the terminal's width, or `None` when piped: a terminal shows only the columns that fit it.
fn print_rows(
    lanes: &[LaneRow],
    footer: &FooterLook,
    settings: &Settings,
    width: Option<usize>,
) -> io::Result<()> {
    let header: Vec<String> = TABLE_COLUMNS
        .iter()
        .map(|column| column.title.to_owned())
        .collect();
    let mut lines = vec![header];
    lines.extend(lanes.iter().map(|row| lane_cells(row, footer, settings)));
    let terminal = width.is_some();
    // Each column's widest cell, in the units `measure` counts.
    let content: Vec<usize> = (0..TABLE_COLUMNS.len())
        .map(|i| {
            lines
                .iter()
                .map(|line| measure(&line[i], terminal))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let measured: Vec<usize> = content
        .iter()
        .zip(&TABLE_COLUMNS)
        .map(|(&cells, column)| cells.max(column.width))
        .collect();
    let shown = shown_columns(&measured, width);
    let last = shown.len() - 1;
    // On a terminal the cells pad to their column widths while every line fits; once one would
    // not, each cell pads only to its column's widest cell.
    let padded_fits = width.is_none_or(|width| {
        lines
            .iter()
            .all(|line| line_length(&shown, line, terminal, |i| TABLE_COLUMNS[i].width) <= width)
    });
    let pad_to = |i: usize| {
        if padded_fits {
            TABLE_COLUMNS[i].width
        } else {
            content[i]
        }
    };
    for line in &lines {
        let text = shown
            .iter()
            .enumerate()
            .map(|(n, &i)| {
                if n == last {
                    line[i].clone()
                } else {
                    pad_cell(&line[i], pad_to(i), TABLE_COLUMNS[i].right, terminal)
                }
            })
            .collect::<Vec<String>>()
            .join("  ");
        daemon_out::line(text)?;
    }
    Ok(())
}

/// A mirrored lane's link as `frank lane list` and `frank lane show` print it: `live`,
/// `unreachable#<attempt>` or `lost`.
fn link_word(link: &RemoteLink) -> String {
    match link {
        RemoteLink::Pending => "pending".to_owned(),
        RemoteLink::Live => "live".to_owned(),
        RemoteLink::Unreachable { attempt, .. } => format!("unreachable#{attempt}"),
        RemoteLink::Lost { .. } => "lost".to_owned(),
    }
}

/// The lines `frank lane show` prints above a mirrored lane's transcript: the machine and its lane
/// there, the link to the machine, and the late result once one arrived.
fn remote_lines(remote: &RemoteRow) -> Vec<String> {
    let mut lines = vec![format!(
        "host {} lane {} link {}",
        remote.machine,
        remote.lane.as_deref().unwrap_or("-"),
        link_word(&remote.link)
    )];
    if let Some(late) = &remote.late {
        lines.push(format!(
            "late {} head {}{}",
            late.state,
            late.head.as_deref().unwrap_or("-"),
            late.error
                .as_deref()
                .map_or(String::new(), |error| format!(" reason {error}"))
        ));
    }
    lines
}

/// The `workflow:` line `frank lane show` prints: `-` when no verdict was recorded, `unchecked: <reason>`
/// when the check could not run, else the verdict.
fn workflow_line(verdict: Option<&WorkflowVerdict>) -> String {
    match verdict {
        None => "workflow: -".to_owned(),
        Some(WorkflowVerdict::Unchecked { reason }) => format!("workflow: unchecked: {reason}"),
        Some(verdict) => format!("workflow: {verdict}"),
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// Whether no form of the transcript a row names is on disk: the lane has not written its first line,
/// or the file was removed. A file that is there but cannot be read is not missing.
fn transcript_missing(path: &Path) -> bool {
    resolve_transcript(path).is_none() && matches!(path.try_exists(), Ok(false))
}

/// The lines `frank lane show` prints above a lane's transcript; `hop` is the transcript's [`hop_line`].
fn header_lines(setup: &Setup, row: &LaneRow, hop: Option<String>) -> Vec<String> {
    let mut header = row
        .remote
        .as_ref()
        .map_or_else(Vec::new, |remote| remote_lines(remote));
    // A machine's spawn warnings arrive after the spawn answered, in the row's `placed`.
    if row.remote.is_some() {
        header.push(format!("placed: {}", row.placed));
    }
    header.push(workflow_line(row.workflow.as_ref()));
    if let Some(model) = row.model.as_deref() {
        header.push(format!("model: {model}"));
    }
    if !row.model_grants.is_empty() {
        let grants = row.model_grants.iter().map(|(seat, model)| format!("{seat}={model}")).collect::<Vec<_>>().join(", ");
        header.push(format!("grants: {grants}"));
    }
    header.push(cap_line(setup, row));
    header.extend(hop);
    if let (LaneState::Completed | LaneState::Budget | LaneState::Failed, Some(cause)) =
        (row.state, row.error.as_ref())
    {
        header.push(format!("cause: {cause}"));
    }
    header
}

/// `frank lane show --report` for a lane that has not ended and holds no report: not a failure, the
/// report is still to come. `--json` carries a null report.
fn report_pending(lane: &str, json: bool) -> ExitCode {
    if json {
        let encoded = serde_json::json!({ "lane": lane, "report": null }).to_string();
        return daemon_out::code(daemon_out::line(encoded), LaneExit::Ok.into());
    }
    eprintln!("frank: lane {lane}: no report yet, the lane is running");
    LaneExit::Ok.into()
}

/// `frank lane show` for a lane that has not ended and has no transcript to read: queued, starting,
/// or running before its first line. The row is the answer.
fn show_unwritten(setup: &Setup, row: &LaneRow, report: bool, json: bool) -> ExitCode {
    let written = if report {
        let Some(text) = row.report.as_deref() else {
            return report_pending(&row.lane, json);
        };
        if json {
            report_json(&row.lane, text).map(daemon_out::line)
        } else {
            Ok(daemon_out::line(text))
        }
    } else if json {
        show_json(row, row.transcript.as_deref(), row.report.as_deref(), row.data.as_ref())
            .map(daemon_out::line)
    } else {
        let mut lines = header_lines(setup, row, None);
        lines.push("no transcript yet: the lane is running and has written nothing".to_owned());
        Ok(lines.iter().try_for_each(daemon_out::line))
    };
    match written {
        Ok(written) => daemon_out::code(written, LaneExit::Ok.into()),
        Err(error) => {
            eprintln!("frank: encode lane: {error}");
            LaneExit::Failed.into()
        }
    }
}

/// `frank lane show`: the lane's saved session drawn as the chat draws it, with each tool card cut
/// to the theme's body limits. Above the session come the mirrored lane's remote lines, if any, and
/// the `workflow:` line. `report` prints only the lane's report, a settled lane's accepted hand-in when it has one, bounded by `limit`
/// (defaulting to `lanes.reportPageBytes`; `0` prints all) and `offset` bytes. `json` prints one
/// object: `{lane, state, workflow, transcript, report}`, or `{lane, report}` with `report`; a settled
/// row without `data` gets it back from the session file. A lane that has not ended answers from its
/// row while it has no transcript, and a report it does not hold yet is not an error.
pub async fn show(
    trust_override: Option<bool>,
    chat: &dyn ChatView,
    lane: &str,
    report: bool,
    json: bool,
    limit: Option<usize>,
    offset: usize,
) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let target = match target_of(&setup) {
        Ok(target) => target,
        Err(code) => return code,
    };
    let row = match lane_row_held(&target, lane).await {
        Ok(Some(row)) => row,
        // The daemon forgets a settled lane after `lanes.keepResultDays`; the sessions archive may still hold it.
        Ok(None) => return show_archived(&setup, chat, trust_override, lane, report, json),
        Err(Failure::Exit(code)) => return code,
        Err(Failure::Input(message)) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
    };
    let live = !waited_state(&row).is_settled();
    let missing = row.transcript.as_deref().filter(|path| transcript_missing(path));
    if live && (row.transcript.is_none() || missing.is_some()) {
        return show_unwritten(&setup, &row, report, json);
    }
    if let Some(path) = missing {
        eprintln!(
            "frank: lane {lane}: its transcript file {} does not exist (the lane is {})",
            path.display(),
            row.state.as_str()
        );
        return LaneExit::Failed.into();
    }
    // `--json` prints the daemon's row, the fields `frank lane list` and the panel draw. A peer lane,
    // and a lane whose chat was never built, carries no transcript, so the row answers without a
    // session; the rendered view and a report read from the session still need the file.
    if json {
        // A lane with a session reads its report from there, as the rendered view does; without one,
        // the report the row carries is the answer.
        let (final_text, recovered) = match row.transcript.as_deref() {
            Some(recorded) => {
                let transcript = resolve_transcript(recorded).unwrap_or_else(|| recorded.to_path_buf());
                match SessionManager::open_read_only(&transcript)
                    .with_context(|| format!("reading {}", transcript.display()))
                    .and_then(|session| {
                        let recovered = if live {
                            RecoveredData::default()
                        } else {
                            recovered_data(&row, recorded)?
                        };
                        let fallback = final_report(
                            &session,
                            row.report.as_deref(),
                            recovered.fallback_boundary.as_deref(),
                            row.start,
                            row.settled_at,
                            live,
                        )?;
                        let text = hand_in_text(&row, live, &recovered.data).or(fallback);
                        if let Some(text) = text.as_deref().filter(|_| report) {
                            print_stopped(&session, text, &transcript)?;
                        }
                        Ok((text, recovered))
                    })
                {
                    Ok(shown) => shown,
                    Err(error) => {
                        eprintln!("frank: lane {lane}: {error:#}");
                        return LaneExit::Failed.into();
                    }
                }
            }
            None => (row.report.clone(), RecoveredData::default()),
        };
        if report {
            let Some(text) = final_text else {
                if live {
                    return report_pending(lane, json);
                }
                match row.transcript.as_deref() {
                    Some(transcript) => eprintln!(
                        "frank: lane {lane}: {} holds no report",
                        transcript.display()
                    ),
                    None => eprintln!("frank: lane {lane}: its row holds no report"),
                }
                return LaneExit::Failed.into();
            };
            return match report_json(lane, &text) {
                Ok(encoded) => daemon_out::code(daemon_out::line(encoded), LaneExit::Ok.into()),
                Err(error) => {
                    eprintln!("frank: encode lane: {error}");
                    LaneExit::Failed.into()
                }
            };
        }
        let data = row.data.as_ref().or(recovered.data.as_ref());
        return match show_json(&row, row.transcript.as_deref(), final_text.as_deref(), data) {
            Ok(encoded) => daemon_out::code(daemon_out::line(encoded), LaneExit::Ok.into()),
            Err(error) => {
                eprintln!("frank: encode lane: {error}");
                LaneExit::Failed.into()
            }
        };
    }
    let transcript = match transcript_of(&row) {
        Ok(path) => path,
        Err(Failure::Input(message)) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
        Err(Failure::Exit(code)) => return code,
    };
    let session = match SessionManager::open_read_only(&transcript)
        .with_context(|| format!("reading {}", transcript.display()))
    {
        Ok(session) => session,
        Err(error) => {
            eprintln!("frank: lane {lane}: {error:#}");
            return LaneExit::Failed.into();
        }
    };
    let final_text = match final_report(
        &session,
        row.report.as_deref(),
        None,
        row.start,
        row.settled_at,
        live,
    ) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("frank: lane {lane}: {error:#}");
            return LaneExit::Failed.into();
        }
    };
    if report {
        let recovered = if live {
            RecoveredData::default()
        } else {
            match recovered_data(&row, &transcript) {
                Ok(recovered) => recovered,
                Err(error) => {
                    eprintln!("frank: lane {lane}: {error:#}");
                    return LaneExit::Failed.into();
                }
            }
        };
        let final_text = if recovered.fallback_boundary.is_some() {
            match final_report(
                &session,
                row.report.as_deref(),
                recovered.fallback_boundary.as_deref(),
                row.start,
                row.settled_at,
                live,
            ) {
                Ok(text) => text,
                Err(error) => {
                    eprintln!("frank: lane {lane}: {error:#}");
                    return LaneExit::Failed.into();
                }
            }
        } else {
            final_text
        };
        let (text, no_hand_in) = match hand_in_text(&row, live, &recovered.data) {
            Some(text) => (text, false),
            None => {
                let Some(text) = final_text else {
                    if live {
                        return report_pending(lane, json);
                    }
                    eprintln!(
                        "frank: lane {lane}: {} holds no report",
                        transcript.display()
                    );
                    return LaneExit::Failed.into();
                };
                let no_hand_in = !live && !opens_submitted_report(&text);
                (text, no_hand_in)
            }
        };
        let effective_limit = limit.unwrap_or(
            setup
                .global_only
                .settings
                .get::<LanesSettings>()
                .report_page_bytes,
        );
        if let Err(error) = print_stopped(&session, &text, &transcript) {
            eprintln!("frank: lane {lane}: {error:#}");
            return LaneExit::Failed.into();
        }
        // The notice is part of the text, so `--offset` and `--limit` count it.
        let shown = if no_hand_in { format!("{NO_HAND_IN}\n{text}") } else { text };
        let (page, start, end, remaining) = slice_report_page(&shown, offset, effective_limit);
        let written = daemon_out::line(page).and_then(|()| {
            if let Some(footer) =
                report_page_footer(lane, start, end, shown.len(), remaining, effective_limit)
            {
                daemon_out::line(footer)
            } else {
                Ok(())
            }
        });
        return daemon_out::code(written, LaneExit::Ok.into());
    }
    let written = match chat.transcript(trust_override, &session, &transcript) {
        Ok(text) => {
            header_lines(&setup, &row, hop_line(&session))
                .iter()
                .try_for_each(daemon_out::line)
                .and_then(|()| daemon_out::line(text))
        }
        Err(error) => {
            eprintln!("frank: lane {lane}: {error:#}");
            return LaneExit::Usage.into();
        }
    };
    daemon_out::code(written, LaneExit::Ok.into())
}

/// `frank lane show` for a lane the daemon holds no row of: its row and the messages the sessions archive
/// saved for it, drawn as the chat draws a session. Only that text view reads the archive. `--report` and
/// `--json` answer from the daemon's row, which the archive does not keep, so for them the lane stays unknown.
fn show_archived(
    setup: &Setup,
    chat: &dyn ChatView,
    trust_override: Option<bool>,
    lane: &str,
    report: bool,
    json: bool,
) -> ExitCode {
    if report || json {
        eprintln!("frank: unknown lane {lane}");
        return LaneExit::NotFound.into();
    }
    let (state, transcript, rows) = match archived_lane(setup, lane) {
        // A transcript still on disk is not the archive's to draw, so the lane stays unknown, as it is today.
        Ok(Some(found)) if transcript_missing(Path::new(&found.1)) => found,
        Ok(_) => {
            eprintln!("frank: unknown lane {lane}");
            return LaneExit::NotFound.into();
        }
        Err(error) => {
            eprintln!("frank: lane {lane}: {error:#}");
            return LaneExit::Failed.into();
        }
    };
    if rows.is_empty() {
        eprintln!("frank: lane {lane}: the archive holds no messages for {transcript}");
        return LaneExit::Failed.into();
    }
    let written = match chat.archived(trust_override, &rows) {
        Ok(text) => daemon_out::line(format!(
            "lane {lane} {state}: transcript file gone, shown from the archive"
        ))
        .and_then(|()| daemon_out::line(text)),
        Err(error) => {
            eprintln!("frank: lane {lane}: {error:#}");
            return LaneExit::Usage.into();
        }
    };
    daemon_out::code(written, LaneExit::Ok.into())
}

/// The lane's row in the sessions archive: its state, its recorded transcript path and the messages the
/// archive saved for that transcript. `None` when no archive file exists or it holds no row for the lane.
fn archived_lane(setup: &Setup, lane: &str) -> anyhow::Result<Option<(String, String, Vec<SessionRow>)>> {
    let db = setup.sessions_archive_location().path()?;
    if !db.exists() {
        return Ok(None);
    }
    let busy_ms = setup.loaded.settings.get::<SessionSearchSettings>().archive_read_busy_timeout_ms;
    let conn = session_archive::open_read_only_at(&db, busy_ms)?;
    let mut lanes = conn.prepare("SELECT transcript, state FROM lane_runs WHERE lane = ?1")?;
    let Some((transcript, state)) = lanes
        .query_map([lane], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .next()
        .transpose()?
    else {
        return Ok(None);
    };
    let mut rows = session_archive::session_rows(&conn, &transcript)?;
    // A transcript the archive first indexed while compressed is filed under its `.zst` name.
    if rows.is_empty() && !transcript.ends_with(".zst") {
        rows = session_archive::session_rows(&conn, &format!("{transcript}.zst"))?;
    }
    Ok(Some((state, transcript, rows)))
}

/// The first line of a settled lane's report text when no accepted hand-in stands behind its last reply.
const NO_HAND_IN: &str = "its last message, taken as the report";

/// What transcript recovery contributes to a settled row: its payload and, when a later request cleared
/// the accepted yield, the entry after which the fallback reply must be read.
#[derive(Default)]
struct RecoveredData {
    data: Option<serde_json::Value>,
    fallback_boundary: Option<String>,
}

/// The accepted `yield` payload a settled row lacks, read from its own run in the transcript at `recorded`:
/// `run_yield_recovery` over the row's stamps, so a revived lane's predecessor in the same file is never read.
/// Empty when the row holds `data` already, or carries no settle stamp.
fn recovered_data(row: &LaneRow, recorded: &Path) -> anyhow::Result<RecoveredData> {
    // The daemon holds `data` in memory only, so a restart leaves a settled row without it.
    if row.data.is_some() || row.settled_at.is_none() {
        return Ok(RecoveredData::default());
    }
    let text = read_transcript_text(recorded)?;
    let recovery = frank_session::session::lane_report::run_yield_recovery_with_todo_left(
        &text,
        row.start,
        row.settled_at,
    );
    let fallback_boundary = recovery.cleared_boundary().map(str::to_owned);
    Ok(RecoveredData {
        data: recovery.into_data(),
        fallback_boundary,
    })
}

/// The accepted hand-in `frank lane show --report` prints for a settled lane: the report of the row's `data`, else
/// of `recovered`. `None` for a running lane, which keeps its report as it is.
fn hand_in_text(row: &LaneRow, live: bool, recovered: &Option<serde_json::Value>) -> Option<String> {
    if live {
        return None;
    }
    frank_types::yield_hand_in_text(if row.data.is_some() { &row.data } else { recovered })
}

/// Writes to stderr the replies stream rules stopped on the way to `report`, read from the transcript.
fn print_stopped(session: &SessionManager, report: &str, transcript: &Path) -> anyhow::Result<()> {
    let read = show_session_hint(transcript.display());
    eprint!("{}", stopped_before_report(session, report)?.notice(report, &read));
    Ok(())
}

/// The line `frank lane show` prints for a lane whose run ended on a later chain step: the model
/// it ended on and the hop number. Absent while the transcript's last model change is step 0, so
/// a lane that never hopped prints no model line.
fn hop_line(session: &SessionManager) -> Option<String> {
    let entries = session.entries().ok()?;
    let last = entries.iter().rev().find_map(|entry| match entry.as_ref() {
        frank_session::session::SessionEntry::ModelChange(change) => Some(change),
        _ => None,
    })?;
    let hop = last.hop.filter(|hop| *hop > 0)?;
    Some(format!("model: {}/{} (hop {hop})", last.provider, last.model_id))
}

/// The line `frank lane show` prints for a lane's cap and its counts. The cap is read from the seat
/// file the lane's seat names, so an edit to the seat shows on the next `show` with no rebuild.
fn cap_line(setup: &Setup, row: &LaneRow) -> String {
    let count = |n: Option<u64>| n.map_or_else(|| "-".to_string(), |n| n.to_string());
    let (turns, tools) = (count(row.turns), count(row.tools));
    match max_tool_calls(&row.seat, setup) {
        Ok(Some(cap)) => format!("cap: maxToolCalls {cap}, turns {turns}, tools {tools}"),
        Ok(None) => format!("cap: none, turns {turns}, tools {tools}"),
        Err(error) => format!("cap: unreadable ({error}), turns {turns}, tools {tools}"),
    }
}

/// The `maxToolCalls` cap the named seat sets. It reads the seats a spawn resolves against (the
/// role folders plus the plugin agent dirs, first match by name, as `Orch::resolve` takes it), so the
/// cap shown is the one `build.rs` enforces. `Ok(None)` when no seat has the name or sets no cap.
fn max_tool_calls(name: &str, setup: &Setup) -> anyhow::Result<Option<u32>> {
    let seats = frank_loader::Seats::load_with(
        &setup.role_roots(),
        &frank_runtime::generation::plugin_agent_dirs(setup)?,
    );
    Ok(seats
        .seats
        .iter()
        .find(|seat| seat.name == name)
        .and_then(|seat| seat.max_tool_calls))
}

fn show_json(
    row: &LaneRow,
    transcript: Option<&Path>,
    report: Option<&str>,
    data: Option<&serde_json::Value>,
) -> serde_json::Result<String> {
    // A failed lane's JSON must name why it failed, never a null error: a legacy row may
    // carry no error (or a blank one), so it reads as `(empty error)` instead.
    let error = match row.error.as_deref() {
        Some(cause) if !cause.trim().is_empty() => Some(cause),
        _ if row.state == LaneState::Failed => Some("(empty error)"),
        _ => None,
    };
    serde_json::to_string(&ShowJson {
        lane: &row.lane, tier: row.tier,
        state: row.state.as_str(),
        workflow: row.workflow.as_ref(),
        model: row.model.clone(),
        model_grants: row.model_grants.clone(),
        transcript,
        report,
        error,
        data,
    })
}

fn report_json(lane: &str, report: &str) -> serde_json::Result<String> {
    serde_json::to_string(&ReportJson { lane, report })
}

/// Why a lane's transcript could not be had: the daemon call already printed and chose its exit
/// code, or the lane itself cannot give one.
pub(crate) enum Failure {
    Exit(ExitCode),
    Input(String),
}

/// The lane's row from the daemon. An id the daemon does not hold is an input error.
/// The lane's row, read by id so an archived lane resolves without the whole roster.
pub(crate) async fn lane_row(trust_override: Option<bool>, lane: &str) -> Result<LaneRow, Failure> {
    lane_row_at(&target(trust_override).map_err(Failure::Exit)?, lane).await
}

/// [`lane_row`] for a target already resolved.
async fn lane_row_at(target: &Target, lane: &str) -> Result<LaneRow, Failure> {
    lane_row_held(target, lane).await?.ok_or_else(|| {
        eprintln!("frank: unknown lane {lane}");
        Failure::Exit(LaneExit::NotFound.into())
    })
}

/// The lane's row the daemon holds, `None` for a lane it has forgotten.
async fn lane_row_held(target: &Target, lane: &str) -> Result<Option<LaneRow>, Failure> {
    let (mut client, _) = dial(target).await.map_err(Failure::Exit)?;
    let op = Op::Lanes(commands::lanes::Lanes {
        lane: Some(lane.to_owned()),
        running_or_under: None,
    });
    let lanes = match call_on(&mut client, op).await {
        Ok(ServerMsg::Lanes { lanes, .. }) => lanes,
        Ok(other) => return Err(Failure::Exit(unexpected(&other))),
        Err(code) => return Err(Failure::Exit(code)),
    };
    Ok(lanes
        .into_iter()
        .find(|row| row.kind == RowKind::Lane && row.lane == lane))
}

/// The ids of the lanes `parent` owns, roster and archive alike (the daemon's `owned_by`).
async fn owned_ids(trust_override: Option<bool>, parent: &str) -> Result<Vec<String>, Failure> {
    let op = Op::Owner(commands::owner::Owner {
        parent: parent.to_owned(),
    });
    match request(trust_override, op).await {
        Ok(ServerMsg::Owner { lanes, .. }) => Ok(lanes),
        Ok(other) => Err(Failure::Exit(unexpected(&other))),
        Err(code) => Err(Failure::Exit(code)),
    }
}

/// The lane's row, and every other row the daemon holds: a lane's children are among them. A child the
/// roster no longer holds was archived when it settled, so it is read by id, as the lane itself is.
async fn lane_and_others(
    trust_override: Option<bool>,
    lane: &str,
) -> Result<(LaneRow, Vec<LaneRow>), Failure> {
    let mut rows = match fetch_lanes(trust_override).await {
        Ok(rows) => rows,
        Err(code) => return Err(Failure::Exit(code)),
    };
    let row = match rows
        .iter()
        .position(|row| row.kind == RowKind::Lane && row.lane == lane)
    {
        Some(at) => rows.remove(at),
        // Not on the roster: the archive-aware read answers for a retired lane, and reports an unknown one.
        None => lane_row(trust_override, lane).await?,
    };
    for child in owned_ids(trust_override, lane).await? {
        if !rows.iter().any(|row| row.lane == child) {
            rows.push(lane_row(trust_override, &child).await?);
        }
    }
    Ok((row, rows))
}

pub(crate) fn transcript_of(row: &LaneRow) -> Result<PathBuf, Failure> {
    let path = row.transcript.clone().ok_or_else(|| {
        Failure::Input(format!(
            "lane {} has no transcript: its chat was not built",
            row.lane
        ))
    })?;
    // The sweep compresses an idle transcript to `.jsonl.zst` in place, so the recorded plain path
    // can be gone; the resolved form is the file the reader opens.
    Ok(resolve_transcript(&path).unwrap_or(path))
}

/// `frank lane check`: whether the lane ran the playbook its brief named, and whether a change that
/// needs review has a reviewer child (the `review:` line). `lane` is a lane id, or a session file
/// ending `.jsonl`, which needs no daemon. A seat with no todo tool is not held to the step-copy
/// check. Exit 1 when the playbook was never read, or with `strict` on any gap, any claimed principle
/// leaf no read opened, or a `review: MISSING` line; 2 when the lane, its session or its playbook cannot be read, or its brief names no playbook.
pub async fn check(
    trust_override: Option<bool>,
    lane: &str,
    strict: bool,
    words: usize,
) -> ExitCode {
    let (path, seat, facts, children) = if lane.ends_with(".jsonl") {
        let path = PathBuf::from(lane);
        let rows = started_rows(trust_override, &path).await;
        let children = child_transcripts(&path, rows.as_deref());
        (path, None, None, children)
    } else {
        let (row, others) = match lane_and_others(trust_override, lane).await {
            Ok(found) => found,
            Err(Failure::Exit(code)) => return code,
            Err(Failure::Input(message)) => {
                eprintln!("frank: {message}");
                return LaneExit::Usage.into();
            }
        };
        match transcript_of(&row) {
            Ok(path) => {
                let children = child_transcripts(&path, Some(&others));
                let facts = LaneFacts {
                    lane: row.lane.clone(),
                    head: row.head.clone(),
                    active: waited_state(&row) == LaneState::Running,
                    others,
                };
                (path, Some(row.seat.clone()), Some(facts), children)
            }
            Err(Failure::Exit(code)) => return code,
            Err(Failure::Input(message)) => {
                eprintln!("frank: {message}");
                return LaneExit::Usage.into();
            }
        }
    };
    match check_report(
        trust_override,
        &path,
        seat.as_deref(),
        facts.as_ref(),
        &children,
        strict,
        words,
    ) {
        Ok(check) => match &check.verdict {
            WorkflowVerdict::Unchecked { reason } => {
                eprintln!("frank: lane check: {reason}");
                LaneExit::Usage.into()
            }
            WorkflowVerdict::NoPlaybook => {
                eprintln!("frank: lane check: no playbook: line in the brief, so no workflow to check");
                LaneExit::Ok.into()
            }
            _ => {
                let written = check.lines.iter().try_for_each(daemon_out::line);
                daemon_out::code(
                    written,
                    if check.passed {
                        LaneExit::Ok
                    } else {
                        LaneExit::Failed
                    }
                    .into(),
                )
            }
        },
        Err(error) => {
            eprintln!("frank: lane check: {error:#}");
            LaneExit::Usage.into()
        }
    }
}

/// The workflow check of one transcript against the playbooks and seats this machine loads, with
/// the review line added. `seat` is the lane's seat name; `None`, as for a session file, counts as
/// a seat with a todo tool. `facts` is the daemon's view of the lane; `None` for a session file.
fn check_report(
    trust_override: Option<bool>,
    transcript: &Path,
    seat: Option<&str>,
    facts: Option<&LaneFacts>,
    children: &[Result<PathBuf, String>],
    strict: bool,
    words: usize,
) -> anyhow::Result<check::Check> {
    let generation = Generation::load(Arc::new(Setup::load(trust_override)?))?;
    let setup = &generation.setup;
    let mut warnings = Vec::new();
    let playbooks = setup.playbooks_collecting(&mut warnings)?;
    for warning in warnings {
        eprintln!("{warning}");
    }
    let seats = frank_loader::Seats::load_with(
        &setup.role_roots(),
        &generation::plugin_agent_dirs(setup)?,
    );
    let seat = seat.and_then(|name| seats.seats.iter().find(|candidate| candidate.name == name));
    let subject = check::Subject {
        transcript,
        playbooks: &playbooks,
        skills: &generation.skills,
        seat_has_todo: frank_tools_lanes::tools::task::seat_has_todo(&generation, seat)?,
        active: facts.is_some_and(|facts| facts.active),
        factory: generation.settings().get::<frank_settings::factory::FactorySettings>().enabled,
        research_online: generation.settings().get::<frank_settings::research::ResearchSettings>().online,
        children,
    };
    let mut outcome = check::check(&subject, strict, words);
    let (line, missing) = review_line(setup, facts);
    outcome.lines.push(line);
    outcome.passed &= !(strict && missing);
    let presets = &setup.loaded.settings.get::<TaskSettings>().presets;
    let workers = workers_line(transcript, &seats, presets, facts);
    outcome.passed &= !(strict && workers.gap);
    outcome.lines.push(workers.line);
    Ok(outcome)
}

/// The transcript of each child lane the lane's transcript says it started, or why it is unchecked.
/// `rows` is the daemon's lanes, `None` when no daemon answers.
fn child_transcripts(transcript: &Path, rows: Option<&[LaneRow]>) -> Vec<Result<PathBuf, String>> {
    let Ok(text) = read_transcript_text(transcript) else {
        return Vec::new();
    };
    frank_tools_lanes::tools::task::started_lanes(&text)
        .into_iter()
        .map(|id| {
            let Some(rows) = rows else {
                return Err("no daemon answer".to_owned());
            };
            let Some(row) = rows.iter().find(|row| row.lane == id) else {
                return Err(format!("{id} is not in the daemon"));
            };
            row.transcript
                .as_ref()
                .map(|path| resolve_transcript(path).unwrap_or_else(|| path.clone()))
                .ok_or_else(|| format!("{id} has no transcript"))
        })
        .collect()
}

/// A transcript's text, plain or compressed: the sweep renames an idle `.jsonl` to `.jsonl.zst`, so the
/// recorded path may name a file that is no longer there.
fn read_transcript_text(path: &Path) -> anyhow::Result<String> {
    let resolved = resolve_transcript(path).unwrap_or_else(|| path.to_path_buf());
    let bytes = frank_session::session::store_caps::read_transcript(&resolved)?;
    String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", resolved.display()))
}

/// The `workers:` line: the brief's `Workers:` line against the spawns this lane started.
/// The parser is `frank-tools-lanes::tools::task::workers`, the same one the task tool enforces at spawn.
fn workers_line(
    transcript: &Path,
    seats: &frank_loader::Seats,
    presets: &BTreeMap<String, LaunchPreset>,
    facts: Option<&LaneFacts>,
) -> frank_tools_lanes::tools::task::WorkersAudit {
    let text = match read_transcript_text(transcript) {
        Ok(text) => text,
        Err(error) => {
            return frank_tools_lanes::tools::task::WorkersAudit {
                line: format!("workers: unchecked ({error})"),
                gap: false,
            };
        }
    };
    let names: Vec<String> = seats.seats.iter().map(|seat| seat.name.clone()).collect();
    let children: Vec<frank_tools_lanes::tools::task::ChildSpawn> = facts
        .map(|facts| {
            facts
                .others
                .iter()
                .filter(|row| {
                    row.kind == frank_rpc::protocol::RowKind::Lane
                        && row.parent.as_deref() == Some(facts.lane.as_str())
                })
                .map(|row| frank_tools_lanes::tools::task::ChildSpawn {
                    seat: row.seat.clone(),
                    model: row.model.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    frank_tools_lanes::tools::task::audit_transcript(&text, &names, presets, &children)
}

/// The daemon's view of a lane for its review and workflow lines: the lane, its head, whether it is still running, and the other rows its reviewer children are found among.
struct LaneFacts {
    lane: String,
    head: Option<String>,
    active: bool,
    others: Vec<LaneRow>,
}

/// The `review:` line and whether it is a gap. A session file names no lane. A git failure leaves
/// the review unchecked: the line says so, and it is not a gap.
fn review_line(setup: &Setup, facts: Option<&LaneFacts>) -> (String, bool) {
    let Some(facts) = facts else {
        return (
            "review: unchecked (a session file names no lane)".to_string(),
            false,
        );
    };
    let lanes = setup.loaded.settings.get::<LanesSettings>();
    let reviewers: Vec<String> = facts
        .others
        .iter()
        .filter(|row| {
            row.parent.as_deref() == Some(facts.lane.as_str()) && row.seat == lanes.review_seat
        })
        .map(|row| row.lane.clone())
        .collect();
    let review = match facts.head.as_deref() {
        Some(head) => check::review_of_head(
            Path::new("."),
            &lanes.review_base,
            head,
            &reviewers,
            &lanes.review_paths,
        ),
        None => Ok(check::review(&check::ReviewSubject {
            changed: &[],
            reviewers: &reviewers,
            ui_paths: &lanes.review_paths,
        })),
    };
    match review {
        Ok(review) => (review.line(), review.missing()),
        Err(error) => {
            let first = format!("{error:#}");
            let why = first.lines().next().unwrap_or_default();
            (format!("review: unchecked ({why})"), false)
        }
    }
}

/// The lane's report: the reply the row's report line `line` points at (`row_report`), whole. A row
/// with no matching reply (an older row, a failure notice, a lane that died before it settled) and a
/// yield seat fall back to the transcript scan (`shown_report`).
fn final_report(
    session: &SessionManager,
    line: Option<&str>,
    fallback_boundary: Option<&str>,
    start: Option<u64>,
    settled_at: Option<u64>,
    live: bool,
) -> anyhow::Result<Option<String>> {
    let (start, settled_at) = if live { (None, None) } else { (start, settled_at) };
    match frank_session::session::lane_report::row_report_run(
        session,
        line,
        frank_lanes::children::one_line,
        start,
        settled_at,
    )? {
        Some(report) => Ok(Some(report)),
        None => frank_session::session::lane_report::shown_report_run(
            session,
            fallback_boundary,
            start,
            settled_at,
        ),
    }
}
