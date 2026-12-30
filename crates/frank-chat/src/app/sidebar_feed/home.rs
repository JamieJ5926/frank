//! The Home tab's top half, built from the daemon feed: RUNNING, ACCOUNTS, QUEUE, DEVICES and WAITING,
//! separated by one blank row. The sidebar draws the HomeData it is handed and does not read `PanelState`.
//! A lane's TIME and TOK/S draw `-` when an older daemon omits them, and TOK/S also when the lane has no
//! recent output. The ACCOUNTS section lists only the accounts `accounts.homeAccounts` names. With no
//! OpenCode window in the metrics index, no failed OpenCode account and `opencode` listed, the
//! OpenCode row prints `not available: no opencode limits reported`. The QUEUE section reads the feed's
//! `land_heads` and `gates_queued`, then its `build_queue` tickets;
//! its running tickets sit in QUEUE and its
//! waiting ones in WAITING. The build queue is also what the Devices tab's build-queue box draws.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_archive::usage::mask_account;
use frank_panel_wire::{
    BuildTicket, DeviceInfo, DeviceTransport, JobInfo, LaneActivity, LaneInfo, PanelState, PlanLimit, PlanWindow,
};
use frank_settings::Settings;
use frank_settings::remote::RemoteSettings;
use frank_sidebar::running::{RunningView, set_running};
use frank_sidebar::{
    BuildRow, HomeAccount, HomeBuild, HomeData, HomeDevice, HomeLand, HomeLane, HomePlanWindow, HomeState,
    set_build_queue, set_home_data,
};
use frank_types::LaneState;

use super::agents::ActivityWord;
use crate::tab_mode::lane_view;

/// A value the wire does not carry yet.
const DASH: &str = "-";

/// `remote.unreachableGrace` in milliseconds, as this process loaded it: how long DEVICES keeps a machine that
/// stopped answering. No machine is dropped before it is recorded.
static UNREACHABLE_GRACE_MS: OnceLock<u64> = OnceLock::new();

/// Records `remote.unreachableGrace` for `home_data`. The setting applies to a new process, so the first one stands.
pub(crate) fn record_unreachable_grace(settings: &Settings) {
    UNREACHABLE_GRACE_MS.get_or_init(|| {
        settings
            .get::<RemoteSettings>()
            .unreachable_grace
            .saturating_mul(1000)
    });
}

/// The recorded `remote.unreachableGrace` in milliseconds; `None` until a settings load records it.
pub(super) fn unreachable_grace_ms() -> Option<u64> {
    UNREACHABLE_GRACE_MS.get().copied()
}

/// Publishes the Home top half, the Devices tab's build queue and the RUNNING counts for `document`.
/// The host calls it on each feed, before the feed's parts are taken out of the document. `waiting_view`
/// is `panel.waitingView`, as the Agents rows read it.
pub(crate) fn publish(document: &PanelState, waiting_view: bool) {
    set_home_data(home_data(document, waiting_view));
    set_build_queue(build_rows(document));
    set_running(running_view(document));
}

/// The RUNNING counts and today's settled lanes from the feed's pool tally. `None` when the feed carries
/// no tally (an older daemon), so the panel headers show `-` rather than zeros.
fn running_view(document: &PanelState) -> Option<RunningView> {
    let tally = document.pool.as_ref()?.tally.as_ref()?;
    Some(RunningView {
        count: frank_rpc::running::from_wire(tally),
        finished_today: tally.finished_today,
        failed_today: tally.failed_today,
    })
}

/// The daemon feed's `build_queue` section as the rows the Devices tab's build-queue box draws:
/// `None` when the document carries no `build_queue` field, `Some` with its whole list otherwise.
/// The tab-mode standalone hosts call this too, since their classic column has no Home tab.
pub(crate) fn build_rows(document: &PanelState) -> Option<Vec<BuildRow>> {
    document.build_queue.as_deref().map(|tickets| tickets.iter().map(build_row).collect())
}

/// One build ticket of the daemon feed's `build_queue` section as the Devices tab's box draws it.
fn build_row(ticket: &BuildTicket) -> BuildRow {
    BuildRow {
        holder: ticket.holder.clone(),
        command: ticket_command(ticket),
        machine: ticket.machine.clone(),
        waited_secs: ticket.waited_secs,
        held_secs: ticket.held_secs,
        reason: ticket.reason.clone(),
    }
}

/// A ticket's command as its row draws it. A gate coordinator's command runs on this Mac, so its row says
/// where its compile runs, or that none runs yet.
fn ticket_command(ticket: &BuildTicket) -> String {
    if !ticket.coord {
        return ticket.command.clone();
    }
    match ticket.machine.as_deref() {
        Some(machine) => format!("check run from this Mac, compiling on {machine}"),
        None => "check run from this Mac".to_owned(),
    }
}

/// The feed's plan limits grouped by account, in the order the feed gives them.
struct PlanGroup<'a> {
    provider: &'a str,
    /// The account label as the rows show it: masked, or the provider when the feed names no account.
    /// Display only; two accounts may show the same one.
    label: String,
    /// The account as the feed names it, unmasked: the identity rows are grouped and failures matched on.
    account: Option<&'a str>,
    limits: Vec<&'a PlanLimit>,
}

fn plan_groups(document: &PanelState) -> Vec<PlanGroup<'_>> {
    let mut groups: Vec<PlanGroup> = Vec::new();
    let now = now_ms();
    for limit in document.plan_limits.as_deref().unwrap_or_default() {
        // Home draws the five-hour and weekly windows only, and a window whose reset has passed is gone.
        if limit.window == PlanWindow::Other || limit.resets_at_ms.is_some_and(|at| at <= now) {
            continue;
        }
        match groups
            .iter()
            .position(|group| group.provider == limit.provider && group.account == limit.account.as_deref())
        {
            Some(index) => groups[index].limits.push(limit),
            None => groups.push(PlanGroup {
                provider: limit.provider.as_str(),
                label: limit.account.as_deref().map_or_else(|| limit.provider.clone(), mask_account),
                account: limit.account.as_deref(),
                limits: vec![limit],
            }),
        }
    }
    groups
}

/// The label a plan window's row shows: `5h` for the five-hour window, `wk` for the weekly one.
fn window_label(window: PlanWindow) -> &'static str {
    match window {
        PlanWindow::FiveHour => "5h",
        PlanWindow::Weekly => "wk",
        // `plan_groups` never passes it.
        PlanWindow::Other => "other",
    }
}

/// The remaining dollars of each OpenRouter balance line the feed reports.
fn openrouter_balances() -> Vec<f64> {
    frank_sidebar::current_balances()
        .into_iter()
        .filter(|line| line.provider == "openrouter")
        .map(|line| line.remaining)
        .collect()
}

/// A device's whole-machine CPU use; the wire sends none until the first poll answers.
fn cpu_percent(device: &DeviceInfo) -> Option<f64> {
    device.host.as_ref()?.cpu_percent
}

/// A build ticket's status word: `running` with its held time, `waiting` with its waited time and its reason
/// (`waiting 2:14, gate-host is short of memory`), else `-`.
fn build_status(ticket: &BuildTicket) -> String {
    match (ticket.held_secs, ticket.waited_secs) {
        (Some(secs), _) => format!("running {}", duration(secs.saturating_mul(1000))),
        (None, Some(secs)) => match &ticket.reason {
            Some(reason) => format!("waiting {}, {reason}", duration(secs.saturating_mul(1000))),
            None => format!("waiting {}", duration(secs.saturating_mul(1000))),
        },
        _ => DASH.to_owned(),
    }
}

/// The Home tab's live sections as plain data, built from the same feed as the rows above.
fn home_data(document: &PanelState, waiting_view: bool) -> HomeData {
    let lanes = document.lanes.as_deref().unwrap_or_default();
    let builds: Option<Vec<HomeBuild>> = document
        .build_queue
        .as_deref()
        .map(|tickets| tickets.iter().map(|ticket| home_build(ticket, lanes)).collect());
    let now_ms = now_ms();
    let grace_ms = unreachable_grace_ms();
    let devices = document
        .devices
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|device| !grace_ms.is_some_and(|grace| device.gone(now_ms, grace)))
        .map(|device| home_device(device, builds.as_deref()))
        .collect();
    // Home has no revive tree, so a lane a revive replaced is dropped here: its successor is the row.
    let replaced: std::collections::HashSet<&str> =
        lanes.iter().filter_map(|lane| lane.revived_from.as_deref()).collect();
    HomeData {
        lanes: frank_panel_wire::listed_lanes(lanes, &lane_view::opened(), now_ms)
            .into_iter()
            .filter(|row| !replaced.contains(row.lane.id.as_str()))
            .map(|row| home_lane(row.lane, now_ms, waiting_view))
            .collect(),
        jobs: document.running_jobs.iter().flatten().map(home_job).collect(),
        accounts: home_accounts(document),
        land_heads: document.land_heads.as_deref().map(|heads| {
            heads
                .iter()
                .enumerate()
                .map(|(index, head)| HomeLand {
                    // The head's place in the feed's land list, from 1.
                    position: index as u32 + 1,
                    unit: head.unit.as_deref().unwrap_or(DASH).to_owned(),
                    lane: head.lane.clone(),
                    // `head.lane` may be a lander, so the daemon names the unit's own lane.
                    unit_lane: head.unit_lane.clone(),
                    // The sha is drawn in an 8-column cell, so it is cut to its short form.
                    sha: head.sha.as_deref().map_or_else(|| DASH.to_owned(), |sha| sha.chars().take(7).collect()),
                    status: head.status.as_deref().unwrap_or(DASH).to_owned(),
                    // A lane landing now is the Gate state, as `home_state` maps `ActivityWord::Land`.
                    state: HomeState::Gate,
                })
                .collect()
        }),
        builds,
        gates_queued: document.gates_queued,
        devices,
    }
}

/// The wall clock in unix milliseconds.
pub(super) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

fn home_lane(lane: &LaneInfo, now_ms: u64, waiting_view: bool) -> HomeLane {
    HomeLane {
        id: lane.id.clone(),
        name: lane.display_name.as_deref().or(lane.label.as_deref()).unwrap_or(&lane.id).to_owned(),
        project: lane.project.clone(),
        state: home_state(lane, waiting_view),
        running: lane.state == LaneState::Running,
        counted: lane.parent.is_some() || !lane.id.contains('/'),
        seat: lane.seat.clone(),
        model: lane.model.clone(),
        thinking: lane.thinking.clone(),
        // A settled lane runs from admission to its settle. A running one shows its working time: since its last
        // activity, as the Agents rows do, else since admission.
        elapsed_secs: match lane.settled_ms {
            Some(settled) => lane
                .started_ms
                .map(|started| (settled.saturating_sub(started) / 1000) as u32),
            None => lane
                .last_activity_ms
                .or(lane.started_ms)
                .map(|since| (now_ms.saturating_sub(since) / 1000) as u32),
        },
        // From admission to the settle, or to now while the lane runs: the order Devices lists running lanes in.
        running_secs: lane
            .started_ms
            .map(|started| (lane.settled_ms.unwrap_or(now_ms).saturating_sub(started) / 1000) as u32),
        tokens: lane.tokens.and_then(|tokens| u32::try_from(tokens).ok()),
        // The same field the Agents rows take their cost from.
        cost_micros: lane.cost_micros,
        tok_s: lane.output_per_sec,
        now: lane_now(lane),
        machine: (!lane.host.is_empty()).then(|| lane.host.clone()),
    }
}

/// A running background job as a RUNNING row: the first line of its command, its run time, and its id as NOW.
fn home_job(job: &JobInfo) -> HomeLane {
    HomeLane {
        id: job.id.clone(),
        name: frank_tui::clean_line(job.command.lines().next().unwrap_or_default()),
        project: None,
        state: HomeState::Job,
        running: true,
        counted: false,
        seat: DASH.to_owned(),
        model: None,
        thinking: None,
        elapsed_secs: job.runtime_ms.map(|ms| (ms / 1000) as u32),
        running_secs: job.runtime_ms.map(|ms| (ms / 1000) as u32),
        tokens: None,
        cost_micros: None,
        tok_s: None,
        now: job.id.clone(),
        machine: None,
    }
}

/// A lane's RUNNING state. The lane's state says whether it settled; a running lane's activity says
/// what it does now, and a running lane with no activity reads as idle. Unknown lanes read as done, as
/// the RUNNING rows above count them. The activity reads through `ActivityWord`, as the Agents rows do,
/// with the wait reason only while the Waiting view is on; Home's narrow column splits its plain work and
/// its build-slot wait further.
fn home_state(lane: &LaneInfo, waiting_view: bool) -> HomeState {
    match lane.state {
        LaneState::Failed => HomeState::Fail,
        LaneState::Budget => HomeState::Stall,
        LaneState::Completed | LaneState::Cancelled | LaneState::Unknown => HomeState::Done,
        LaneState::Running => match &lane.activity {
            None => HomeState::Idle,
            Some(activity) => {
                let reason = lane.wait_reason.as_deref().filter(|_| waiting_view);
                match ActivityWord::of(activity, reason) {
                    ActivityWord::Running if lane.streaming.is_some() || lane.live_reply_tail.is_some() => {
                        HomeState::Stream
                    }
                    ActivityWord::Running if lane.request.is_some() => HomeState::Request,
                    ActivityWord::Running | ActivityWord::Build => HomeState::Tool,
                    ActivityWord::Gate | ActivityWord::Land => HomeState::Gate,
                    ActivityWord::Wait if matches!(activity, LaneActivity::QueuedBuildSlot { .. }) => {
                        HomeState::Queue
                    }
                    ActivityWord::Wait | ActivityWord::Children | ActivityWord::Ask => HomeState::Wait,
                    // The daemon flags a retry only once its wait is over and the lane stayed quiet.
                    ActivityWord::Retry if lane.stalled => HomeState::Stall,
                    ActivityWord::Retry => HomeState::Retry,
                }
            }
        },
    }
}

/// The NOW column: the lane's action, or its error when it failed; `-` when the feed sends neither.
/// For a lane its budget stopped, the action's leading `settled` reads as its state word; the rest, such
/// as whether its uncommitted work was saved, is kept.
/// A running lane whose action is just `running` shows the latest line of the reply it is writing.
fn lane_now(lane: &LaneInfo) -> String {
    if lane.state == LaneState::Budget
        && let Some(rest) = lane.action.strip_prefix("settled")
    {
        return format!("{}{rest}", lane.state.as_str());
    }
    if lane.action == "running"
        && let Some(tail) = live_tail(lane)
    {
        return tail;
    }
    let text = if lane.failed { lane.error.as_deref() } else { Some(lane.action.as_str()) };
    text.filter(|text| !text.is_empty()).unwrap_or(DASH).to_owned()
}

/// The latest line of the reply a running lane is writing, safe to draw on a row.
pub(super) fn live_tail(lane: &LaneInfo) -> Option<String> {
    if lane.state != LaneState::Running || lane.failed {
        return None;
    }
    // The line is model text: a tab or an escape sequence in it would break the row.
    let tail = frank_tui::clean_line(&frank_tui::strip_terminal_sequences(lane.live_reply_tail.as_deref()?));
    let tail = tail.trim();
    (!tail.is_empty()).then(|| tail.to_owned())
}

/// Whether a failure reason is a usage limit, which `account_failure` in
/// crates/frank-archive/src/metrics/failures.rs words `limit used up` or `rate limited`.
fn usage_limit(reason: &str) -> bool {
    reason.ends_with("rate limited") || reason.ends_with("limit used up")
}

/// The ACCOUNTS section: one entry per listed account with its plan windows and its failure, including
/// each failed account with no plan window, the listed OpenRouter balances, then the OpenCode row from
/// the metrics index. An account is listed when `accounts.homeAccounts` names its provider or its
/// unmasked name. Failures come from the document's `request_failures`. An OpenCode account of the
/// feed gets an entry only when it failed, since the OpenCode row already shows the healthy windows. A failed
/// account's note also lists its index windows other than the weekly the feed gives, and the OpenCode
/// row leaves that account out; the row is dropped when that leaves it no window. A usage-limit failure
/// draws its spent windows as plain rows, or one `lim` window, and no note.
fn home_accounts(document: &PanelState) -> Vec<HomeAccount> {
    let index = match frank_sidebar::current_source() {
        frank_sidebar::PlanLimitSource::Fixed(limits) => limits,
        frank_sidebar::PlanLimitSource::None => Vec::new(),
    };
    let homes = super::usage::home_accounts();
    let listed = |provider: &str, account: Option<&str>| {
        homes.iter().any(|entry| entry == provider || Some(entry.as_str()) == account)
    };
    // The account keys of the failed OpenCode accounts; a feed row with no account has the empty key.
    let mut failed_opencode: Vec<&str> = Vec::new();
    let mut groups = plan_groups(document);
    // A failed account with no plan window of its own still shows its reason.
    for failure in document.request_failures.iter().flatten() {
        let (provider, account) = (failure.provider.as_str(), failure.account.as_deref());
        if !groups.iter().any(|group| group.provider == provider && group.account == account) {
            let label = account.map_or_else(|| failure.provider.clone(), mask_account);
            groups.push(PlanGroup { provider, label, account, limits: Vec::new() });
        }
    }
    let mut accounts: Vec<HomeAccount> = groups
        .into_iter()
        .filter_map(|group| {
            if !listed(group.provider, group.account) {
                return None;
            }
            let failure = document
                .request_failures_of(group.provider)
                .find(|failure| failure.account.as_deref() == group.account)
                .map(|failure| failure.reason.as_str());
            if failure.is_none() && group.provider == "opencode" {
                return None;
            }
            let mut windows: Vec<HomePlanWindow> = group.limits.iter().map(|limit| home_window(limit)).collect();
            // An OpenCode group is here only when it failed. The wire has no rolling or monthly window.
            if group.provider == "opencode" {
                let key = group.account.unwrap_or_default();
                failed_opencode.push(key);
                let extra = opencode_windows(&index, |limit| limit.window != "opencode_weekly" && limit.account == key);
                windows.extend(extra);
            }
            let limited = failure.is_some_and(usage_limit);
            if limited {
                windows.retain(|window| window.percent >= 100);
                if windows.is_empty() {
                    windows.push(HomePlanWindow {
                        label: "lim".to_owned(),
                        percent: 100,
                        reset: DASH.to_owned(),
                    });
                }
            }
            // The sidebar stretches the bars over the whole row and draws the note after them, so a failed
            // account's reason would fall off the right edge: its windows go into the note as text instead.
            let note = match failure {
                Some(reason) if !limited => windows.drain(..).fold(reason.to_owned(), |mut note, window| {
                    note.push_str(&format!(" · {} {}%", window.label, window.percent));
                    // `reset_text` gives `-` when the feed names no reset time.
                    if window.reset != DASH {
                        note.push_str(&format!(" ↻{}", window.reset));
                    }
                    note
                }),
                _ => String::new(),
            };
            Some(HomeAccount {
                provider: group.provider.to_owned(),
                name: group.label,
                windows,
                note,
                failed: failure.is_some() && !limited,
            })
        })
        .collect();
    for remaining in openrouter_balances().into_iter().filter(|_| listed("openrouter", None)) {
        accounts.push(HomeAccount {
            name: "openrouter".to_owned(),
            provider: "openrouter".to_owned(),
            windows: Vec::new(),
            note: format!("balance ${remaining:.2}"),
            failed: false,
        });
    }
    let opencode = opencode_windows(&index, |limit| {
        !failed_opencode.contains(&limit.account.as_str()) && listed("opencode", Some(limit.account.as_str()))
    });
    let opencode_empty = opencode.is_empty();
    if !opencode_empty || (failed_opencode.is_empty() && listed("opencode", None)) {
        accounts.push(HomeAccount {
            name: "opencode".to_owned(),
            provider: "opencode".to_owned(),
            windows: opencode,
            note: if opencode_empty { "not available: no opencode limits reported".to_owned() } else { String::new() },
            failed: false,
        });
    }
    accounts
}

/// The OpenCode plan windows of `limits`, the rows the chat last published from the metrics index,
/// that `keep` accepts. A window with no used share is left out.
fn opencode_windows(
    limits: &[frank_sidebar::PlanLimit],
    keep: impl Fn(&frank_sidebar::PlanLimit) -> bool,
) -> Vec<HomePlanWindow> {
    limits
        .iter()
        .filter(|limit| limit.provider == "opencode" && keep(limit))
        .filter_map(|limit| {
            let used = limit.used?;
            let reset = limit
                .resets_at
                .as_deref()
                .and_then(|text| text.parse::<u64>().ok())
                .and_then(|secs| secs.checked_mul(1000));
            // A window whose reset has passed is gone, as `plan_groups` drops it.
            if reset.is_some_and(|at| at <= now_ms()) {
                return None;
            }
            Some(HomePlanWindow {
                // The row cuts a label to three cells.
                label: match limit.window.as_str() {
                    "opencode_rolling" => "rol".to_owned(),
                    "opencode_weekly" => "wk".to_owned(),
                    "opencode_monthly" => "mo".to_owned(),
                    other => other.to_owned(),
                },
                percent: (used * 100.0).round().clamp(0.0, 100.0) as u32,
                reset: reset_text(reset),
            })
        })
        .collect()
}

fn home_window(limit: &PlanLimit) -> HomePlanWindow {
    HomePlanWindow {
        label: window_label(limit.window).to_owned(),
        // The share spent, rounded to the nearest percent, as the Usage tab draws it.
        percent: limit.used_percent.round().clamp(0.0, 100.0) as u32,
        reset: reset_text(limit.resets_at_ms),
    }
}

/// The time until a plan window resets, in the form the Usage tab uses: `5d 1h`, `2h 14m`, `45m` or
/// `<1m`. `-` when the feed names no reset time.
fn reset_text(resets_at_ms: Option<u64>) -> String {
    let Some(resets_at_ms) = resets_at_ms else {
        return DASH.to_owned();
    };
    let left = resets_at_ms.saturating_sub(now_ms()) / 1000;
    if left < 60 {
        return "<1m".to_owned();
    }
    let (days, hours, minutes) = (left / 86_400, left % 86_400 / 3_600, left % 3_600 / 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// The owner a build ticket's holder shows as: the display name of the lane the holder names, else its label,
/// else its id; `None` when no lane in the feed is the holder.
fn holder_owner(holder: &str, lanes: &[LaneInfo]) -> Option<String> {
    lanes
        .iter()
        .find(|lane| {
            lane.id == holder || lane.label.as_deref() == Some(holder) || lane.display_name.as_deref() == Some(holder)
        })
        .map(|lane| lane.display_name.as_deref().or(lane.label.as_deref()).unwrap_or(&lane.id).to_owned())
}

fn home_build(ticket: &BuildTicket, lanes: &[LaneInfo]) -> HomeBuild {
    HomeBuild {
        lane: ticket.holder.clone(),
        command: ticket_command(ticket),
        status: build_status(ticket),
        running: ticket.held_secs.is_some(),
        machine: ticket.machine.clone(),
        owner: ticket.owner.clone().or_else(|| holder_owner(&ticket.holder, lanes)),
        held_secs: ticket.held_secs,
        reason: ticket.reason.clone(),
        waited_secs: ticket.waited_secs,
    }
}

fn home_device(device: &DeviceInfo, builds: Option<&[HomeBuild]>) -> HomeDevice {
    let host = device.host.as_ref();
    HomeDevice {
        name: device.name.clone(),
        home: device.transport == DeviceTransport::Local,
        reachable: device.reachable,
        reported: host.is_some(),
        cpu: cpu_percent(device).map(|cpu| cpu as u32),
        // Memory in use as a percent of the machine's memory, rounded down.
        mem: host
            .and_then(|host| host.ram_used_bytes.zip(host.ram_total_bytes))
            .filter(|&(_, total)| total > 0)
            .and_then(|(used, total)| u32::try_from(used.saturating_mul(100) / total).ok()),
        gpu: host.and_then(|host| host.gpus.first()).and_then(|gpu| gpu.util_percent),
        // Disk in use as a percent of the machine's disk, rounded down.
        disk: host
            .and_then(|host| host.disk_used_bytes.zip(host.disk_total_bytes))
            .filter(|&(_, total)| total > 0)
            .and_then(|(used, total)| u32::try_from(used.saturating_mul(100) / total).ok()),
        gate_run: host.and_then(|host| host.gate_slots_used),
        gate_total: host.and_then(|host| host.gate_slots_total),
        gate_queued: HomeBuild::gate_queued(builds, &device.id, device.transport == DeviceTransport::Local),
    }
}

/// A span of time as `2.9s` under ten seconds, else `m:ss`, or `h:mm:ss` from an hour. A copy of
/// `frank_panel_tabs::duration`, which this crate cannot reach.
fn duration(ms: u64) -> String {
    if ms < 10_000 {
        return format!("{:.1}s", ms as f64 / 1000.0);
    }
    let secs = ms / 1000;
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        hours => format!("{hours}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    }
}
