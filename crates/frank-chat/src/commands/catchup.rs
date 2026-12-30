//! `/catchup` and `/back`: what landed while the chat was away, and the way back to the view it
//! left. A row is a settled daemon lane or an inbox item newer than the chat-open stamp, listed in
//! the picker the chat already draws. `/back` pops the transcript view the open pushed.
//!
//! Source: jcode `crates/jcode-tui/src/tui/app/commands.rs` @ 746d995 (`handle_catchup_command`
//! and `handle_back_command`) for the command shape, and jcode
//! `crates/jcode-app-core/src/catchup.rs` @ 746d995 for the seen-state idea. Frank's rows come from
//! the daemon's lane rows and the inbox instead of jcode's session store, and the seen set is in
//! memory per chat instead of jcode's `catchup_seen.json`.

use std::collections::HashSet;
use std::future::Future;

use anyhow::Result;
use frank_rpc::client::UnixClient;
use frank_rpc::commands::inbox::InboxCall;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::LaneRow;
use frank_tui_chat::chat::SelectItem;
use frank_types::LaneState;
use frank_types::inbox::{InboxItem, InboxState};

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_state::state::{ChatState, Pick, PickRow, digest};

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::Catchup,
        timing: Timing::Immediate,
        name: "catchup",
        description: "Show what arrived while the chat was away",
        argument_hint: None,
        arguments: no_arguments,
    },
    CommandDef {
        command: Command::Back,
        timing: Timing::Immediate,
        name: "back",
        description: "Return the viewport to where you left it",
        argument_hint: None,
        arguments: no_arguments,
    },
];

/// `/catchup`: opens the picker over the lane results and inbox items newer than the chat-open
/// stamp, less the rows this chat already picked. With nothing new it says so and opens nothing.
pub(in crate) async fn run_catchup(ui: &mut Ui<'_>) -> Result<Next> {
    let path = ui.agent_dir.join("data").join(digest::LAST_OPEN_FILE);
    let last_open = match digest::read_last_open(&path) {
        Ok(last_open) => last_open,
        Err(error) => {
            ui.state
                .push_warning(format!("{}: {error:#}", path.display()));
            0
        }
    };
    let socket = ui.daemon.socket();
    let fetch = async {
        let mut client = UnixClient::connect(&socket).await?;
        let lanes = client.lanes().await?;
        let inbox = client.inbox(InboxCall::List { all: false }).await?;
        Ok::<_, anyhow::Error>((lanes, inbox))
    };
    let (lanes, inbox) = match under_deadline(fetch).await {
        Ok(rows) => rows,
        Err(error) => {
            ui.state.push_error(format!("catchup: {error:#}"));
            return Ok(Next::Idle);
        }
    };
    let rows: Vec<PickRow> = catchup_rows(&lanes, &inbox, last_open, &ui.state.catchup_seen);
    if rows.is_empty() {
        ui.state
            .push_notice("/catchup: nothing arrived since you last looked".to_owned());
        return Ok(Next::Idle);
    }
    ui.state.catchup_return.push(ui.state.scroll.clone());
    ui.state.open_pick(
        Pick::Catchup,
        rows,
        String::new(),
        String::new(),
        ui.look.picker_max_visible,
    );
    Ok(Next::Idle)
}

/// `/back`: puts the transcript back where it stood when `/catchup` opened, or says there is no
/// earlier view.
pub(in crate) async fn run_back(ui: &mut Ui<'_>) -> Result<Next> {
    match ui.state.catchup_return.pop() {
        Some(view) => ui.state.scroll = view,
        None => ui
            .state
            .push_notice("/back: no earlier view to return to".to_owned()),
    }
    Ok(Next::Idle)
}

/// Applies the row the `/catchup` picker chose: appends what it carries and, once the content is
/// in hand, marks the row seen, so a failed read leaves it listed for the next `/catchup`. The
/// row's data is read again from the daemon here, so no second copy lives on the chat state.
pub(in crate) async fn choose(daemon: &DaemonPaths, state: &mut ChatState, value: &str) {
    let socket = daemon.socket();
    let fetch = async {
        let mut client = UnixClient::connect(&socket).await?;
        if let Some(lane) = value.strip_prefix("lane:") {
            let rows = client.lanes().await?;
            return match rows.iter().find(|row| row.lane == lane) {
                Some(row) => Ok(Some(lane_notice(row))),
                None => Err(anyhow::anyhow!("lane {lane} is no longer listed")),
            };
        }
        if let Some(id) = value.strip_prefix("inbox:") {
            let items = client.inbox(InboxCall::List { all: false }).await?;
            return match items.iter().find(|item| item.id == id) {
                Some(item) => Ok(Some(inbox_notice(item))),
                None => Err(anyhow::anyhow!("inbox item {id} is no longer open")),
            };
        }
        Ok(None)
    };
    match under_deadline(fetch).await {
        Ok(Some(notice)) => {
            state.catchup_seen.insert(value.to_owned());
            state.push_notice(notice);
        }
        Ok(None) => {}
        Err(error) => state.push_error(format!("catchup: {error:#}")),
    }
    state.scroll.go_bottom();
}

/// The daemon answer, under the same deadline the open digest gives the same call: the chat waits
/// inline, so a daemon that accepts and never answers must not hold the frame.
pub(in crate) async fn under_deadline<T>(
    fetch: impl Future<Output = Result<T, anyhow::Error>>,
) -> Result<T, anyhow::Error> {
    match tokio::time::timeout(frank_daemon_control::daemon_spawn::PROBE_TIMEOUT, fetch).await {
        Ok(rows) => rows,
        Err(_) => Err(anyhow::anyhow!(
            "the daemon did not answer within {:?}",
            frank_daemon_control::daemon_spawn::PROBE_TIMEOUT
        )),
    }
}

/// The id prefix of a unit report, which the daemon builds from the lane roster and stores nowhere,
/// so it takes no answer. The rest of the id is the lane's.
const UNIT_ID: &str = "unit:";

/// The lane and inbox rows newer than `last_open`, less the values `seen` holds, newest first.
/// A unit report is left out when its lane is one of the settled rows, picked or not.
fn catchup_rows(
    lanes: &[LaneRow],
    inbox: &[InboxItem],
    last_open: i64,
    seen: &HashSet<String>,
) -> Vec<PickRow> {
    let mut rows: Vec<(i64, PickRow)> = Vec::new();
    let mut settled: HashSet<&str> = HashSet::new();
    for row in lanes {
        let Some(word) = lane_word(row.state) else {
            continue;
        };
        let Some(at) = row
            .settled_at
            .and_then(|at| i64::try_from(at).ok())
            .filter(|at| *at >= last_open)
        else {
            continue;
        };
        settled.insert(&row.lane);
        let value = format!("lane:{}", row.lane);
        if seen.contains(&value) {
            continue;
        }
        let label = row.label.as_deref().unwrap_or("-");
        let text = format!("{word} {} {} {label}", row.lane, row.seat);
        rows.push((at, pick_row(value, text, word.to_owned())));
    }
    for item in inbox {
        if item.id.strip_prefix(UNIT_ID).is_some_and(|lane| settled.contains(lane)) {
            continue;
        }
        let at = i64::try_from(item.created / 1000)
            .ok()
            .filter(|at| *at >= last_open);
        let Some(at) = at else {
            continue;
        };
        let value = format!("inbox:{}", item.id);
        if seen.contains(&value) {
            continue;
        }
        rows.push((
            at,
            pick_row(
                value,
                item.title.clone(),
                inbox_word(&item.state).to_owned(),
            ),
        ));
    }
    rows.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    rows.into_iter().map(|(_, row)| row).collect()
}

/// The picker row for one result: `value` names it, `label` is the line drawn, and `description`
/// carries the state word.
fn pick_row(value: String, label: String, description: String) -> PickRow {
    PickRow {
        item: SelectItem {
            hint: None,
            directory: false,
            value,
            label: label.clone(),
            description: Some(description.clone()),
        },
        search: format!("{label} {description}").to_lowercase(),
        default: false,
        current: false,
    }
}

/// The word a settled lane's result is drawn with, `None` for a state this list does not show.
fn lane_word(state: LaneState) -> Option<&'static str> {
    match state {
        LaneState::Completed => Some("READY"),
        LaneState::Failed => Some("failed"),
        LaneState::Cancelled => Some("cancelled"),
        LaneState::Budget => Some("budget"),
        LaneState::Running | LaneState::Unknown => None,
    }
}

/// The lane's state word, id, seat and label, then the first line of its report.
fn lane_notice(row: &LaneRow) -> String {
    let word = lane_word(row.state).unwrap_or("settled");
    let label = row.label.as_deref().unwrap_or("-");
    let first = row
        .report
        .as_deref()
        .and_then(|report| report.lines().next())
        .unwrap_or("-");
    format!("{word} {} {} {label}\n{first}", row.lane, row.seat)
}

/// The state word of an inbox item.
fn inbox_word(state: &InboxState) -> &'static str {
    match state {
        InboxState::Open => "open",
        InboxState::Answered { .. } => "answered",
        InboxState::Defaulted { .. } => "defaulted",
        InboxState::Dismissed { .. } => "dismissed",
    }
}

/// The inbox item as the chat prints it: its id and title, its body, its options when it has any,
/// and the `/reply` line that answers it while it is open. A unit report gets no `/reply` line.
pub(in crate) fn inbox_notice(item: &InboxItem) -> String {
    let mut lines = vec![format!("[{}] {}", item.id, item.title), item.body.clone()];
    if !item.options.is_empty() {
        let labels: Vec<&str> = item.options.iter().map(|option| option.label.as_str()).collect();
        lines.push(format!("options: {}", labels.join(" | ")));
    }
    if item.is_open() && !item.id.starts_with(UNIT_ID) {
        lines.push(format!("/reply {} <answer>", item.id));
    }
    lines.join("\n")
}
