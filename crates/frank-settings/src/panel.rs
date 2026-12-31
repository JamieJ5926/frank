use super::*;
use frank_ext_wire::ext::tab_id_ok;
pub use crate::panel_scope::PanelAgentsScope;
#[path = "panel_tab.rs"]
mod panel_tab;

/// The `[panel]` table: the live panel `frank --panel` serves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PanelSettings {
    /// Whether a bare `frank` run starts the panel. `frank --panel` starts it regardless.
    pub enabled: bool,
    /// The address the panel binds. A wildcard address is refused.
    pub listen: String,
    /// Spaces the daemon's panel document tick, which publishes the machine and device sections, and sets the panel's keep-alive interval, in milliseconds. It also spaces the chat's panel snapshots in every phase, so a running turn or a background job's runtime keeps moving: the chat takes at most one snapshot per interval, and a phase change, a shown-tab change and a model, level or session change publish at once.
    pub sample_ms: u64,
    /// Most snapshots the panel keeps for its history graph.
    pub history_points: usize,
    /// Most recent sessions the Sessions tab lists. The listing is newest activity first; older sessions are not shown.
    pub sessions_shown: usize,
    /// The nvidia-smi command the machine section runs. Absent or failing, the panel shows no GPUs.
    pub nvidia_smi: String,
    /// Widest the docked side-panel column grows, in cells. The painter clamps it to the screen.
    pub dock_cols: usize,
    /// Maximum width of the minimised panel, including its border.
    pub hud_cols: usize,
    /// The transcript edge the minimised panel reserves its rows against.
    pub hud_place: PanelHudPlace,
    /// Which side panel design a chat draws: the classic tabs, or the redesign, which adds Home and keeps the live Agents tree.
    pub design: PanelDesign,
    /// Whether a float HUD card takes its columns from the transcript instead of overlaying it.
    pub hud_float_wrap: bool,
    /// Whether the minimised panel stays drawn while its tab has no rows.
    pub hud_show_empty: bool,
    /// Whether a `frank panel` program attached to the daemon hides the minimised panel's HUD card, so the transcript keeps its columns, unless a decision is open.
    pub hud_yields_to_panel: bool,
    /// Smallest docked side-panel column, in cells.
    pub min_cols: usize,
    /// Smallest chat width kept beside a docked side panel, in cells.
    pub chat_min_cols: usize,
    /// Width and height of the popup side panel, as a percent of the screen.
    pub popup_percent: usize,
    /// Height of the panel stacked under the chat while the Inbox reading view is open, as a percent of the body.
    pub reading_height_percent: usize,
    /// Rows kept for the chat (transcript and input) while the stacked panel is raised for reading.
    pub reading_chat_rows: usize,
    /// The mode a chat opens its side panel in.
    pub start_mode: PanelStartMode,
    /// The tab id a chat's side panel selects when it opens. A name not in `tabs` selects the first listed tab.
    pub start_tab: String,
    /// Whether the Inbox tab draws one full-width view at a time (the list, or the reading pane with its reply box).
    pub inbox_mobile: bool,
    /// Where `/issue` draws its card: a band at the bottom of the transcript, or a popup over the chat.
    pub issue_shape: PanelIssueShape,
    /// Whether the transcript's sidechat strip shows the `/issue` drawer's state. Off by default.
    pub sidechat_strip: bool,
    /// The glyph the sidechat strip draws before its label. Default the blue triangle.
    pub sidechat_glyph: String,
    /// Whether the pane that holds the keys draws its border in `focusAccent` and the others in `panelBorder`.
    pub focus_mark: bool,
    /// The side panel tabs in strip order, as tab ids: v2's own built-in id, one of the docked
    /// column's own `proxy`, `gates`, `units` and `irc`, or an extension tab's registry id
    /// `ext.<extension>.<tab>`. An unknown id, an empty list, or a repeated id fails the load.
    pub tabs: Vec<String>,
    /// Sizes of the strip's groups in `tabs` order. The last group is the collapsed More group. An
    /// empty list is one flat group.
    pub tab_groups: Vec<usize>,
    /// The settings ids the old column's Settings tab lists: the `panel.*` ids first, then the `fx.*` ids, then the rest, each group in list order. Each must be a registry id.
    pub settings_rows: Vec<String>,
    /// Most bytes of a skill's `SKILL.md` the panel's Selected Detail pane draws. `0` draws none.
    pub detail_preview_bytes: usize,
    /// Most bytes of a settled lane's report the panel document carries. The lane row keeps the
    /// full text, and `frank lane show` returns it. `0` leaves the field out of the document.
    pub settled_report_bytes: usize,
    /// Most bytes read from the end of the landings ledger and of the gate step timings for the
    /// panel's fleet section. `0` reads neither.
    pub fleet_tail_bytes: u64,
    /// Most landings, landing hours, gate steps, READY heads and schedules the fleet section lists,
    /// each. `0` lists none.
    pub fleet_rows: usize,
    /// Whether the chat's animations run. It is the master switch over every `fx.*` surface.
    pub motion: bool,
    /// The frame period while an animation is live, in milliseconds.
    pub fx_frame_ms: u64,
    /// Days of session journal the Usage tab aggregates. Zero draws the empty state.
    pub usage_window_days: u32,
    /// Journal-read gap for the Usage tab, in milliseconds. A turn end, a session change, and a new transcript view read at once.
    pub detail_refresh_ms: u64,
    /// Smallest gap, in milliseconds, between two reads of the Usage tab's token totals from the metrics index. Each read
    /// aggregates again only when the index's data version or the minute has moved, so while calls arrive it runs at this pace, not once per call.
    pub usage_token_refresh_ms: u64,
    /// How long, in seconds, the Usage tab's per-seat spend rows are held before a re-read from the metrics index. `0` reads them every time.
    pub usage_seat_hold_secs: u64,
    /// Newest request rows the Usage tab lists. `0` lists every request in the window.
    pub usage_rows: usize,
    /// Draws the Usage tab's token graph and its by-model and by-seat token tables, read from the metrics index.
    pub usage_tokens: bool,
    /// Most rows each of the Usage tab's per-hour, per-day and by-lane token lists draws. `0` draws every row.
    pub usage_token_rows: u32,
    /// The window the Usage tab's token graph totals over: `1h`, `12h`, `day` or `week`.
    pub usage_range: UsageRange,
    /// The style of the Usage tab's token graph: `stacked`, `stacked no cache`, `time`, `time no cache`, `grouped`, `line`, `spark` or `gauge`.
    pub usage_graph: UsageGraph,
    /// Seconds between reads of the Providers tab's credential sources while that tab is open.
    /// `0` reads once, when the tab opens, and only the tab's refresh key reads again.
    pub providers_probe_secs: u64,
    /// Most items a todo phase shows in the side panel before the rest collapse into a count row.
    /// `0` draws every item.
    pub todo_preview_rows: usize,
    /// Draws the Rules card in the chat: one row per rule an advisor note named, with its count and last matched text.
    pub rules_card: bool,
    /// Draws the per-model token total in the Models tab.
    pub models_show_usage: bool,
    /// Most lane rows the Lanes tab draws before the rest collapse into one count row. `0` draws every lane.
    pub lane_rows: usize,
    /// Most sibling lanes under one parent the tree view lists before they collapse into one summary row. `0` lists none.
    pub tree_collapse_threshold: usize,
    /// Milliseconds between polls of the Devices tab's machines. Values below 250 run at 250.
    pub device_poll_ms: u64,
    /// Seconds between reads of the machine's process list (the Devices tab's top process, process count and local models). `0` reads it on every device poll.
    pub process_poll_secs: u64,
    /// Milliseconds an ssh poll of a device may run before it is cut off and the device draws unreachable.
    pub ssh_timeout_ms: u64,
    /// Most stderr bytes kept from a failed ssh poll of a device.
    pub ssh_stderr_bytes: usize,
    /// Most agent rows the Agents tab draws before the rest collapse into one count row. `0` draws no
    /// agent rows and still draws the role headings.
    pub agent_rows: usize,
    /// Seconds a build-slot or gate wait lasts before the lane and its unit count as waiting in the Agents and Units tabs.
    /// Read only while `waiting_view` is on.
    pub waiting_secs: u64,
    /// Shows the Waiting view: a third Agents view on alt+s, a Waiting section on the Units board, and the waits
    /// `waiting_secs` names. `false` leaves all three out.
    pub waiting_view: bool,
    /// Seconds a running lane may go with no model or tool activity before the Agents tab shows it idle and stops counting it as working. 0 turns the check off.
    pub agents_idle_secs: u64,
    /// Seconds a panel client may stay silent before its connection thread gives up on it.
    pub read_timeout_secs: u64,
    /// Seconds a panel write may stall before its connection is dropped.
    pub write_timeout_secs: u64,
    /// Most bytes of one panel HTTP request head.
    pub head_limit_bytes: u64,
    /// Whether the Agents tab shows only the running, waiting, queued and stalled agents (`true`) or
    /// every agent, settled ones included (`false`).
    pub agents_active_only: bool,
    /// Density of the Agents tab: `cozy` draws each lane row's last tool call on a `↳` line, `compact` hides it.
    pub density: PanelDensity,
    /// Whether each unit row's tag reads `⟨seat · playbook⟩`, rather than `⟨seat⟩`.
    pub agents_playbook_tag: bool,
    /// Whether the Agents tree groups its rows under one header per playbook, rather than listing them in one run.
    pub agents_group_by_playbook: bool,
    /// Which lanes the Agents tab lists: those under the chat's start directory (`cwd`) or every lane (`all`).
    pub agents_scope: PanelAgentsScope,
    /// Minimum Agents and Home body width, in cells, for the tree beside the open lane's chat when `panel.agentsChatSplit` is on.
    pub wide_cols: usize,
    /// Whether terminal Agents prefers the tree beside the open lane's chat over chat alone.
    pub agents_chat_split: bool,
    /// Draws the one-line cpu, mem, gate and gpu strip at the foot of the Agents body.
    pub agents_meter: bool,
    /// The minimised panel's tabs, as tab ids, in the same format as `panel.tabs`. An empty list
    /// shows the column's selected tab with no tab row. A single entry shows the HUD without a tab row.
    pub hud_tabs: Vec<String>,
    /// The modes Ctrl-B and bare `/panel` step through, as mode words (`off`, `min`, `dock`, `pop`).
    pub cycle: Vec<String>,
    /// Most panel connections served at once; one more is closed without an answer. `0` is refused.
    pub max_connections: usize,
    /// The wait before the next subscribe attempt while no daemon answers, in milliseconds. `0` is refused.
    pub retry_ms: u64,
    /// Seconds the panel stays up with no daemon feed and no HTTP client before it exits. `0` is refused.
    pub idle_exit_secs: u64,
    /// Milliseconds between the panel's checks of whether it still has a reason to run. `0` is refused.
    pub abandoned_poll_ms: u64,
    /// The panel server's pause after a failed accept, in milliseconds. `0` is refused.
    pub accept_backoff_ms: u64,
    /// Milliseconds the closing panel server waits to connect to its own listener to wake the accept thread. `0` is refused.
    pub wake_timeout_ms: u64,
    /// Milliseconds the chat waits on each read or write while it asks what serves `panel.listen`, and the total `frank usage` waits for the daemon's forecast before it prints without one. `0` is refused.
    pub probe_timeout_ms: u64,
    /// Host names a request's Host header may carry besides the bound address and, on a loopback bind, the loopback names.
    pub allowed_hosts: Vec<String>,
    /// Whether the portal page is open to your own Tailscale devices, after signing in once (`true`), or only to this Mac (`false`).
    pub phone: bool,
    /// How long, in seconds, an answer can be undone before it is sent. `0` is refused.
    pub undo_secs: u64,
    /// How long, in minutes, a sign-in code works. `0` is refused.
    pub sign_in_minutes: u64,
    /// The notes files the Plan tab reads, as file names.
    pub plan_files: Vec<String>,
    /// Where each project's own notes are: one `<project folder>=<notes folder>` row per folder, with an optional `=<name>` after it.
    /// A project folder with discovered notes needs no row. A row of only `<project folder>` hides that project.
    pub notes: Vec<String>,
    /// Seconds between GitHub refreshes while Contributions is visible.
    pub contributions_refresh_secs: u64,
    /// Seconds after a read that Contributions counts as visible.
    pub contributions_visible_secs: u64,
    /// Most GitHub requests Contributions may make in a rolling hour.
    pub contributions_requests_per_hour: u64,
    /// Folders whose direct children are projects: a child folder with a notes folder (`vault` or `notes`, a symlink counts) directly holding a plan or index file is a project. The parents of folders a chat was opened in are always known. Absolute or `~/`-relative.
    pub projects_folders: Vec<String>,
    /// Most bytes of one message the portal page may send in one go. `0` is refused.
    pub body_limit_bytes: usize,
}

impl Group for PanelSettings {
    type Doc = Settings;
    const KEY: &'static str = "panel";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# `enabled` starts the panel on every bare `frank` run; `frank --panel` starts it regardless.
# `sampleMs` spaces the daemon's panel document tick, which publishes the machine and device sections, and sets the keep-alive interval. It also spaces the chat's panel snapshots in every phase, so a running turn or a background job's runtime keeps moving: the chat takes at most one snapshot per interval, and a phase change, a shown-tab change and a model, level or session change publish at once.
enabled = true
listen = "127.0.0.1:7717"
sampleMs = 1000
historyPoints = 60
sessionsShown = 10
nvidiaSmi = "nvidia-smi"
# The side panel in the chat. `startMode` is the mode a chat opens in: off, min (HUD), dock or pop.
# `dockCols` is the widest the docked column grows; the painter keeps `chatMinCols` for the chat and `minCols` for the column.
# `popupPercent` sizes the popup box as a percent of the screen.
# While the Inbox reading view is open and the panel is stacked under the chat, it takes `readingHeightPercent` of the body height but leaves the chat `readingChatRows` rows, and is never shorter than usual.
dockCols = 60
hudCols = 50
wideCols = 96
agentsChatSplit = false
agentsMeter = true
# `hudPlace` is where the HUD sits: float (a card over the transcript's top-right corner, never over
# the scrollbar, input or footer), right (a column the transcript gives up, top-aligned), top or
# bottom (rows the transcript gives up). `hudShowEmpty` keeps it drawn while its tab has no rows.
# `hudFloatWrap = true` makes the float card take its columns from the transcript instead of overlaying it.
# A float card with no room for text beside it, as on a phone, takes rows at the top instead.
hudPlace = "float"
# A running chat picks `design` up (a settings-file edit is read by its look poll; `/panel design` writes the global choice and takes effect at once). `redesign` adds Home as the first tab and keeps the live Agents tree; `classic` keeps today's panel.
design = "classic"
hudFloatWrap = false
hudShowEmpty = false
# While a `frank panel` program is attached, the HUD card is not drawn and the transcript keeps its columns, unless a decision is open. `false` keeps it drawn.
hudYieldsToPanel = true
minCols = 30
chatMinCols = 40
popupPercent = 80
readingHeightPercent = 66
readingChatRows = 10
startMode = "min"
# `startTab` is the side panel tab a chat selects when it opens, by tab id. A name not in `tabs` selects the first listed tab.
startTab = "agents"
# `inboxMobile = true` draws the classic Inbox tab and the redesign's Work tab one full-width view at a time: the list, or the reading pane with its reply box. Off: the classic Inbox tab keeps the list and the reading pane side by side at 96 cells and wider and stacks the pane under the list below that; the Work tab draws its list, `r` on a row that takes free text opens its reading view with the `reply ›` line, one Esc returns to the list, and Enter on a row leaves the list in place.
inboxMobile = false
# `issueShape` is where `/issue` draws its card: `drawer` (a band at the bottom of the transcript) or `popup` (centred over the chat).
issueShape = "drawer"
# `sidechatStrip = true` draws the sidechat strip, one row for the `/issue` drawer, above the input.
sidechatStrip = false
# `sidechatGlyph` is the glyph the sidechat strip draws before its label.
sidechatGlyph = "▸"
# `focusMark = true` draws the border of the pane that holds the keys (the composer, the docked column, the popup card) in `focusAccent`, the others in `panelBorder`.
focusMark = true
# `tabs` is the strip order: v2's own panel tabs, the docked column's own (`proxy`, `gates`,
# `units`, `irc`), or an extension tab's `ext.<extension>.<tab>`. Each surface skips the ids it has
# no tab for, so the one list orders both.
# `inbox` is on by default (the user, 2026-11-09: "bro this is why we need the mail"); remove it to hide the tab.
tabs = ["agents", "inbox", "units", "todos", "devices", "usage", "models", "sessions", "extensions", "settings", "proxy", "irc", "rules"]
# `tabGroups` are the sizes of the strip's groups in `tabs` order: Work, Machine, then More. The last group is the collapsed More group. An empty list is one flat group.
tabGroups = [4, 2, 6]
# `settingsRows` are the settings ids the old column's Settings tab lists: the panel.* rows first, then the fx.* rows, then the rest, each group in list order. `frank panel` and the docked column read them. Each must be a registry id, or the settings load fails.
settingsRows = ["panel.tabs", "panel.hudTabs", "panel.dockCols", "panel.hudCols", "panel.agentsActiveOnly", "panel.agentsChatSplit", "panel.motion", "fx.tabSwitch.preset", "fx.panelOpen.preset", "fx.popupOpen.preset", "fx.startup.preset", "tui.vimMode", "tui.keyBurstMaxBytes", "tui.pasteMarkerLines", "tui.pasteMarkerChars"]
# `detailPreviewBytes` caps the `SKILL.md` text the Selected Detail pane draws for a skill row.
detailPreviewBytes = 4096
# `settledReportBytes` is the head of a settled lane's report the panel document carries. The lane
# row keeps the full text. `0` leaves the field out.
settledReportBytes = 200
# `fleetTailBytes` is how many bytes the panel's fleet section reads from the end of `gate.landingsFile` and of the gate step timings; `fleetRows` is the most landings, landing hours, gate steps, READY heads and schedules it lists, each.
fleetTailBytes = 262144
fleetRows = 40
# `providersProbeSecs` spaces reads of the Providers tab's credential sources while the tab is open. Each read runs every distinct credential command once and keeps only its exit status. `0` reads once, when the tab opens, and the tab's refresh key reads again.
providersProbeSecs = 10
# Items a todo phase shows in the side panel before the rest collapse into a count row; 0 draws every item.
todoPreviewRows = 3
# Draws the Rules card in the chat: one row per rule an advisor note named, with its count and last matched text.
rulesCard = true
# The terminal Models tab draws each model's token total when modelsShowUsage is true.
modelsShowUsage = true
# `usageWindowDays` is how many days of `call` records the Usage tab totals; 0 keeps nothing.
# `detailRefreshMs` is the smallest gap between two journal reads for the Usage tab; a turn end, a session change, and a new transcript view read at once.
# `usageRows` is the newest request rows the Usage tab and /panel.json list; 0 lists every request.
usageWindowDays = 1
detailRefreshMs = 1000
# `usageTokenRefreshMs` is the smallest gap between two reads of the Usage tab's token totals from the metrics index; a read runs at most once per this interval and aggregates again only when the index's data version (a committed write to a call row) or the minute has moved, one bounded read served by its `call_ts_tokens` index producing every range the tab shows.
usageTokenRefreshMs = 5000
# `usageSeatHoldSecs` is how long, in seconds, the Usage tab's per-seat spend rows are held before a re-read from the metrics index. Empty rows are retried when the index stamp changes; non-empty rows are held for this duration regardless of index changes; `0` reads them every time.
usageSeatHoldSecs = 300
usageRows = 200
# `usageTokens` draws the Usage tab's token graph and its by-model and by-seat token tables from the metrics index.
usageTokens = false
# `usageTokenRows` is the most rows each of the Usage tab's per-hour, per-day and by-lane token lists draws; `0` draws every row.
usageTokenRows = 8
# `usageRange` is the window the Usage tab's token graph totals: `1h`, `12h`, `day` or `week`.
# `usageGraph` is the style of the token graph: `stacked`, `stacked no cache`, `time`, `time no cache`, `grouped`, `line`, `spark` or `gauge`.
usageRange = "day"
usageGraph = "stacked"

# `motion` is the master switch over every `fx.*` surface: off plays no effect and stops the
# animation frame clock. `fxFrameMs` is the frame period while one runs, in milliseconds.
motion = true
fxFrameMs = 16
# Lane rows the Lanes tab draws before the rest collapse into a count row; 0 draws every lane.
laneRows = 10
# Sibling lanes under one parent the tree view lists before they collapse into a summary row; 0 lists none.
treeCollapseThreshold = 1
# Milliseconds between device polls; values below 250 run at 250.
devicePollMs = 2000
# Seconds between reads of the machine's process list; 0 reads it on every device poll.
processPollSecs = 10
# An ssh poll is cut off after `sshTimeoutMs` and its stderr kept to `sshStderrBytes`.
sshTimeoutMs = 15000
sshStderrBytes = 16384
# Agent rows the Agents tab draws before the rest collapse into one count row; 0 draws no agent rows
# and still draws the role headings.
agentRows = 12
# Seconds a build-slot or gate wait lasts before the lane and its unit count as waiting in the Agents and Units tabs. Read only while `waitingView` is on.
waitingSecs = 30
# Shows the Waiting view: a third Agents view on alt+s, a Waiting section on the Units board, and the waits `waitingSecs` names. Off leaves all three out.
waitingView = false
# Seconds a running lane may go with no model or tool activity before the Agents tab shows it idle and stops counting it as working; 0 turns the check off.
agentsIdleSecs = 600
# A panel client that stays silent past `readTimeoutSecs`, or stalls a write past `writeTimeoutSecs`, is dropped.
readTimeoutSecs = 5
writeTimeoutSecs = 2
# Most bytes of one panel HTTP request head. `0` is refused.
headLimitBytes = 8192
# Whether the Agents tab shows only the running, waiting, queued and stalled agents (`true`) or every agent, settled ones included.
agentsActiveOnly = false
# Density of the Agents tab. `cozy` draws a `↳` line with each lane row's last tool call; `compact` hides it.
density = "cozy"
# Whether each unit row's tag names its playbook (`⟨seat · playbook⟩`). Off keeps `⟨seat⟩`.
agentsPlaybookTag = false
# Whether the Agents tree groups its rows under one dim header per playbook (`feature ●3`). Off keeps the tree as it is.
agentsGroupByPlaybook = false
# Which lanes the Agents tab lists: `cwd` those under the chat's start directory, `all` every lane.
agentsScope = "cwd"
# `hudTabs` is the minimised panel's tab list, as tab ids. Empty shows the column's selected tab with no tab row; a single entry shows the HUD without a tab row.
# `inbox` is on by default in the HUD too (the user, 2026-11-09: "bro this is why we need the mail"); `rules` lists the Rules tab (ctrl+b).
# `agents` lists the running agents under the inbox in the HUD.
hudTabs = ["inbox", "agents", "rules"]
# `cycle` is the modes Ctrl-B and `/panel` step through, in order: off, min, dock or pop. At least
# two distinct modes; a bare step moves to the next listed mode after the current one.
cycle = ["min", "dock", "pop"]
# Most panel connections served at once; one more is closed without an answer. `0` is refused.
maxConnections = 64
# The wait before the next subscribe attempt while no daemon answers, in milliseconds. `0` is refused.
retryMs = 250
# The panel exits after `idleExitSecs` with no daemon and no HTTP client, checking every `abandonedPollMs`. `0` is refused.
idleExitSecs = 300
abandonedPollMs = 1000
# The panel server pauses `acceptBackoffMs` after a failed accept and waits `wakeTimeoutMs` to wake its accept thread when it closes; the chat allows `probeTimeoutMs` for each read or write while it asks what serves `listen`, and `frank usage` allows it in all for the daemon's forecast. `0` is refused.
acceptBackoffMs = 1000
wakeTimeoutMs = 1000
probeTimeoutMs = 1000
# Host names a request's Host header may carry besides the bound address and, on a loopback bind, the loopback names.
allowedHosts = []
# Whether the portal page is open to your own Tailscale devices, after signing in once (`true`), or only to this Mac (`false`).
phone = false
# How long, in seconds, an answer can be undone before it is sent. `0` is refused.
undoSecs = 6
# How long, in minutes, a sign-in code works. `0` is refused.
signInMinutes = 10
# The notes files the Plan tab reads.
planFiles = ["Finish plan.md", "Checklists.md"]
# Where each project's own notes are: one `<project folder>=<notes folder>` row per folder, both absolute or `~/`, with an optional `=<name>` after them; rows that share a notes folder are one project.
# A project folder with discovered notes needs no row. A row of only `<project folder>` hides that project.
notes = []
# Seconds between GitHub refreshes while Contributions is visible (60 to 86400).
contributionsRefreshSecs = 600
# Seconds after a read that Contributions counts as visible (5 to 3600).
contributionsVisibleSecs = 90
# Most GitHub requests Contributions may make in a rolling hour (10 to 40).
contributionsRequestsPerHour = 40
# Additional parents to check for projects with a plan or index directly in `vault` or `notes`. Absolute or `~/`-relative.
projectsFolders = []
# Most bytes of one message the portal page may send in one go. `0` is refused.
bodyLimitBytes = 65536
"#;
}

/// The side panel's mode when a chat opens, from `panel.startMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelStartMode {
    Off,
    Min,
    Dock,
    Pop,
}

impl PanelStartMode {
    /// The word `/panel` takes for this mode, as `PanelMode::from_arm` reads it.
    pub fn arm(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Min => "min",
            Self::Dock => "dock",
            Self::Pop => "pop",
        }
    }
}

/// Where `/issue` draws its card, from `panel.issueShape`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelIssueShape {
    Drawer,
    Popup,
}

fn issue_shape_name(shape: PanelIssueShape) -> &'static str {
    match shape {
        PanelIssueShape::Drawer => "drawer",
        PanelIssueShape::Popup => "popup",
    }
}

/// Density of the Agents tab, from `panel.density`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelDensity {
    Cozy,
    Compact,
}

fn density_name(density: PanelDensity) -> &'static str {
    match density {
        PanelDensity::Cozy => "cozy",
        PanelDensity::Compact => "compact",
    }
}

/// Where the minimised panel sits against the transcript, from `panel.hudPlace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelHudPlace {
    Float,
    Right,
    Top,
    Bottom,
}

fn hud_place_name(place: PanelHudPlace) -> &'static str {
    match place {
        PanelHudPlace::Float => "float",
        PanelHudPlace::Right => "right",
        PanelHudPlace::Top => "top",
        PanelHudPlace::Bottom => "bottom",
    }
}

/// Which side panel design a chat draws, from `panel.design`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelDesign {
    #[default]
    Classic,
    Redesign,
}

impl PanelDesign {
    /// The value `panel.design` is written as.
    pub fn name(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Redesign => "redesign",
        }
    }
}

/// The Usage tab's token window, from `panel.usageRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageRange {
    #[serde(rename = "1h")]
    Hour,
    #[serde(rename = "12h")]
    TwelveHours,
    Day,
    Week,
}

impl UsageRange {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::TwelveHours => "12h",
            Self::Day => "day",
            Self::Week => "week",
        }
    }
}

/// The Usage tab's token graph style, from `panel.usageGraph`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageGraph {
    Stacked,
    #[serde(rename = "stacked no cache")]
    StackedNoCache,
    Time,
    #[serde(rename = "time no cache")]
    TimeNoCache,
    Grouped,
    Line,
    Spark,
    Gauge,
}

impl UsageGraph {
    pub fn name(self) -> &'static str {
        match self {
            Self::Stacked => "stacked",
            Self::StackedNoCache => "stacked no cache",
            Self::Time => "time",
            Self::TimeNoCache => "time no cache",
            Self::Grouped => "grouped",
            Self::Line => "line",
            Self::Spark => "spark",
            Self::Gauge => "gauge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelTab {
    Todos,
    Devices,
    Lanes,
    Sessions,
    Queue,
    Usage,
    Models,
    Settings,
    Hooks,
    Extensions,
    Providers,
    Agents,
    Inbox,
    Rules,
}

pub(crate) fn check_tab_groups(path: &Path, layer: &toml::Table) -> Result<()> {
    let Some(value) = dotted(layer, "panel.tabGroups") else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        bail!(
            "panel.tabGroups in {} must be an array of positive integers",
            path.display()
        );
    };
    for item in items {
        ensure!(
            item.as_integer().is_some_and(|size| size >= 1),
            "panel.tabGroups in {}: {} is not a positive integer",
            path.display(),
            item
        );
    }
    Ok(())
}

/// The old Frank column's own tabs (`crates/sidebar`). `panel.tabs` names them beside
/// v2's panel tabs because the docked and popup column draws them; v2's own panel registry has no
/// tab for them, so the HUD and the `frank-panel` program skip them.
const COLUMN_TABS: [&str; 4] = ["proxy", "gates", "units", "irc"];

pub(crate) fn check_tabs(path: &Path, layer: &toml::Table) -> Result<()> {
    check_tab_groups(path, layer)?;
    let Some(value) = dotted(layer, "panel.tabs") else {
        return Ok(());
    };
    let names = tab_names();
    let Some(items) = value.as_array() else {
        bail!(
            "panel.tabs in {} must be an array of {} or an extension tab id ext.<extension>.<tab>",
            path.display(),
            names
        );
    };
    let mut tabs: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_str() else {
            bail!(
                "panel.tabs in {}: {} is not one of {} or an extension tab id ext.<extension>.<tab>",
                path.display(),
                item,
                names
            );
        };
        ensure!(
            tab_id(id),
            "panel.tabs in {}: {} is not one of {} or an extension tab id ext.<extension>.<tab>",
            path.display(),
            id,
            names
        );
        tabs.push(id);
    }
    ensure!(
        !tabs.is_empty(),
        "panel.tabs in {} is empty; name at least one of {} or an extension tab id ext.<extension>.<tab>",
        path.display(),
        names
    );
    for (index, tab) in tabs.iter().enumerate() {
        ensure!(
            !tabs[..index].contains(tab),
            "panel.tabs in {} repeats {}; each tab id appears at most once",
            path.display(),
            tab
        );
    }
    Ok(())
}

pub(crate) fn check_settings_rows(path: &Path, layer: &toml::Table) -> Result<()> {
    let Some(value) = dotted(layer, "panel.settingsRows") else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        bail!(
            "panel.settingsRows in {} must be an array of settings keys",
            path.display()
        );
    };
    for item in items {
        ensure!(
            item.as_str().is_some_and(|id| super::lookup(id).is_some()),
            "panel.settingsRows in {}: {} is not a settings key",
            path.display(),
            item
        );
    }
    Ok(())
}

/// A settings tab id: a built-in tab's id, an old column tab's id, or a registry id
/// `ext.<extension>.<tab>` that passes `tab_id_ok` as one whole string, the same test the
/// extension applies to its composed id.
fn tab_id(id: &str) -> bool {
    PanelTab::ALL.iter().any(|tab| tab.id() == id)
        || COLUMN_TABS.contains(&id)
        || (id.starts_with("ext.") && tab_id_ok(id))
}

pub(crate) fn check_hud_tabs(path: &Path, layer: &toml::Table) -> Result<()> {
    let Some(value) = dotted(layer, "panel.hudTabs") else {
        return Ok(());
    };
    let names = tab_names();
    let Some(items) = value.as_array() else {
        bail!(
            "panel.hudTabs in {} must be an array of {} or an extension tab id ext.<extension>.<tab>",
            path.display(),
            names
        );
    };
    let mut tabs: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_str() else {
            bail!(
                "panel.hudTabs in {}: {} is not one of {} or an extension tab id ext.<extension>.<tab>",
                path.display(),
                item,
                names
            );
        };
        ensure!(
            tab_id(id),
            "panel.hudTabs in {}: {} is not one of {} or an extension tab id ext.<extension>.<tab>",
            path.display(),
            id,
            names
        );
        tabs.push(id);
    }
    for (index, tab) in tabs.iter().enumerate() {
        ensure!(
            !tabs[..index].contains(tab),
            "panel.hudTabs in {} repeats {}; each tab id appears at most once",
            path.display(),
            tab
        );
    }
    Ok(())
}

/// Every built-in id `panel.tabs` accepts, for the settings error message.
fn tab_names() -> String {
    PanelTab::ALL
        .iter()
        .map(|tab| tab.id())
        .chain(COLUMN_TABS)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn check_cycle(path: &Path, layer: &toml::Table) -> Result<()> {
    let Some(value) = dotted(layer, "panel.cycle") else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        bail!(
            "panel.cycle in {} must be an array of off, min, dock or pop",
            path.display()
        );
    };
    let mut modes: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let Some(mode) = item.as_str() else {
            bail!(
                "panel.cycle in {}: {} is not one of off, min, dock or pop",
                path.display(),
                item
            );
        };
        ensure!(
            matches!(mode, "off" | "min" | "dock" | "pop"),
            "panel.cycle in {}: {} is not one of off, min, dock or pop",
            path.display(),
            mode
        );
        ensure!(
            !modes.contains(&mode),
            "panel.cycle in {} repeats {}; each mode appears at most once",
            path.display(),
            mode
        );
        modes.push(mode);
    }
    ensure!(
        modes.len() >= 2,
        "panel.cycle in {} must name at least two of off, min, dock or pop",
        path.display()
    );
    Ok(())
}

/// The `[login.anthropic]`, `[login.chatgpt]` and `[login.xai]` tables: the OAuth endpoints and clients that
/// `frank login` signs in with. Global layer only.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginSettings {
    /// Seconds the browser login waits for the sign-in callback before it gives up.
    pub callback_timeout_secs: u64,
    /// Seconds the callback listener waits on one connection before it drops it and keeps listening.
    pub callback_connection_secs: u64,
    /// Seconds one OAuth refresh request may run before it is cut off.
    pub refresh_request_secs: u64,
    /// Seconds a refresh waits for another process to release the store's lock file before it fails.
    pub refresh_lock_wait_secs: u64,
    /// Seconds after which a store's lock file is treated as left by a dead process and removed.
    pub refresh_lock_stale_secs: u64,
    /// Milliseconds between checks while a refresh waits for the store's lock file.
    pub refresh_lock_poll_ms: u64,
    pub anthropic: AnthropicLoginSettings,
    pub chatgpt: ChatgptLoginSettings,
    pub xai: XaiLoginSettings,
}

/// The `[login.anthropic]` keys. A login snapshots the endpoint and client keys into its store file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnthropicLoginSettings {
    pub authorize_url: String,
    pub token_url: String,
    pub client_id: String,
    pub scope: String,
    pub callback_port: u16,
    pub refresh_skew_secs: u64,
}

/// The `[login.chatgpt]` keys. A login snapshots the endpoint and client keys into its store file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatgptLoginSettings {
    pub authorize_url: String,
    pub token_url: String,
    pub client_id: String,
    pub scope: String,
    pub callback_port: u16,
    pub refresh_skew_secs: u64,
}

/// The `[login.xai]` device-code keys. A login snapshots the token URL, client id and scope into its
/// store file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct XaiLoginSettings {
    pub token_url: String,
    pub client_id: String,
    pub scope: String,
    pub refresh_skew_secs: u64,
    pub poll_interval_secs: u64,
    pub device_timeout_secs: u64,
}

impl Group for LoginSettings {
    type Doc = Settings;
    const KEY: &'static str = "login";
    const ROWS: &'static [SettingMeta] = LOGIN_ROWS;
    const DEFAULTS: &'static str = r#"# The browser login's callback: how long it waits for the sign-in, and how long one connection may stall.
callbackTimeoutSecs = 300
callbackConnectionSecs = 10
# Seconds one OAuth refresh request may run before it is cut off.
refreshRequestSecs = 30
# Seconds a refresh waits for another process to release the store's lock file before it fails.
refreshLockWaitSecs = 30
# Seconds after which a store's lock file is treated as left by a dead process and removed.
refreshLockStaleSecs = 60
# Milliseconds between checks while a refresh waits for the store's lock file.
refreshLockPollMs = 25
# `frank login anthropic` OAuth endpoints and client, from CLIProxyAPI internal/auth/claude/. A login
# snapshots these into its store file, so a refresh needs no settings. Global layer only.
[anthropic]
authorizeUrl = "https://claude.ai/oauth/authorize"
tokenUrl = "https://platform.claude.com/v1/oauth/token"
clientId = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
scope = "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"
callbackPort = 54545
refreshSkewSecs = 300
# `frank login chatgpt` OAuth endpoints and client. A login snapshots these into its store file, so a
# refresh needs no settings. Global layer only.
[chatgpt]
authorizeUrl = "https://auth.openai.com/oauth/authorize"
tokenUrl = "https://auth.openai.com/oauth/token"
clientId = "app_EMoamEEZ73f0CkXaXp7hrann"
scope = "openid profile email offline_access"
callbackPort = 1455
refreshSkewSecs = 300
# The device-code login `frank login xai` uses, from the reference repository pa-ai oauth xai.rs. A login
# snapshots tokenUrl, clientId and scope into its store file. Global layer only.
[xai]
tokenUrl = "https://auth.x.ai/oauth2/token"
clientId = "b1a00492-073a-47ea-816f-4c329264a828"
scope = "openid profile email offline_access grok-cli:access api:access"
refreshSkewSecs = 300
pollIntervalSecs = 5
deviceTimeoutSecs = 900
"#;
}

pub const LOGIN_ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "login.callbackTimeoutSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds `frank login anthropic` waits for the browser to finish the sign-in before it gives up. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.callbackConnectionSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds the login callback waits on one connection before it drops that connection and keeps listening. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.refreshRequestSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds one OAuth refresh request for Anthropic or xAI may run before it is cut off. Must stay below login.refreshLockStaleSecs. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.refreshLockWaitSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds a refresh waits for another process to release the store's `<store>.lock` file before it fails. Must be at least 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.refreshLockStaleSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "60",
        doc: "A `<store>.lock` file older than this many seconds is treated as left by a dead process and removed. Must be at least 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.refreshLockPollMs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "25",
        doc: "Milliseconds between checks while a refresh waits for that lock. Must be at least 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.anthropic.authorizeUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://claude.ai/oauth/authorize",
        doc: "Authorize URL that `frank login anthropic` opens for the sign-in. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.anthropic.tokenUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://platform.claude.com/v1/oauth/token",
        doc: "Token URL for the code exchange and for each token refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.anthropic.clientId",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
        doc: "OAuth client id sent with the sign-in, the code exchange and each refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.anthropic.scope",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload",
        doc: "Space-separated OAuth scopes requested at sign-in and at each refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.anthropic.callbackPort",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "54545",
        doc: "Localhost port that `frank login anthropic` listens on for the browser redirect. The redirect URI is `http://localhost:<port>/callback`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.anthropic.refreshSkewSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds before an access token's expiry at which a request refreshes it first. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.chatgpt.authorizeUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://auth.openai.com/oauth/authorize",
        doc: "Authorize URL that `frank login chatgpt` opens for the sign-in. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.chatgpt.tokenUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://auth.openai.com/oauth/token",
        doc: "Token URL for the code exchange and for each token refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.chatgpt.clientId",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "app_EMoamEEZ73f0CkXaXp7hrann",
        doc: "OAuth client id sent with the sign-in, the code exchange and each refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.chatgpt.scope",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "openid profile email offline_access",
        doc: "Space-separated OAuth scopes requested at sign-in and at each refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.chatgpt.callbackPort",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "1455",
        doc: "Localhost port that `frank login chatgpt` listens on for the browser redirect. The redirect URI is `http://localhost:<port>/auth/callback`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.chatgpt.refreshSkewSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds before an access token's expiry at which a request refreshes it first. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.xai.tokenUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://auth.x.ai/oauth2/token",
        doc: "Token URL for the xAI device-code login's token exchange and for each token refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.xai.clientId",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "b1a00492-073a-47ea-816f-4c329264a828",
        doc: "OAuth client id the xAI device-code login sends with the device request, the token exchange and each refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.xai.scope",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "openid profile email offline_access grok-cli:access api:access",
        doc: "Space-separated OAuth scopes the xAI device-code login requests at sign-in and at each refresh. A login snapshots it into its store file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.xai.refreshSkewSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds before an access token's expiry at which a request refreshes it first. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.xai.pollIntervalSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds the xAI device-code login waits between polls of the token URL for the approval. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "login.xai.deviceTimeoutSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "900",
        doc: "Seconds the xAI device-code login waits for the code to be approved before it gives up. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "panel.enabled",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Starts the live panel on every bare `frank` run. `frank --panel` starts it regardless.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.listen",
        category: Category::Panel,
        ty: SettingTy::Str,
        default: "127.0.0.1:7717",
        doc: "Address the panel binds. A wildcard address is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.sampleMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Spaces the daemon's panel document tick, which publishes the machine and device sections; the tick runs only while a panel is attached, so an idle daemon does not wake for it. It sets the panel's keep-alive interval, in milliseconds. It also spaces the chat's panel snapshots in every phase, so a running turn or a background job's runtime keeps moving: the chat takes at most one snapshot per interval, and a phase change, a shown-tab change and a model, level or session change publish at once.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.historyPoints",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "60",
        doc: "Most snapshots the panel keeps for its history graph.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.sessionsShown",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most recent sessions the Sessions tab lists. The listing is newest activity first; older sessions are not shown.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.modelsShowUsage",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Draws the per-model token total in the terminal Models tab. `false` hides the usage column and leaves every model row. The total is the sum of the input, output, cache-read and cache-write tokens the metrics index counted for the model, and a model with no counted call shows none.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.nvidiaSmi",
        category: Category::Panel,
        ty: SettingTy::Str,
        default: "nvidia-smi",
        doc: "The nvidia-smi command the panel's machine section runs for GPU load, memory, temperature, power and PCIe. A host without it reports no GPUs.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.dockCols",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "60",
        doc: "Widest the docked side-panel column grows, in cells. The panel clamps it so the chat keeps `panel.chatMinCols` cells and the column keeps `panel.minCols`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.hudCols",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "50",
        doc: "Maximum width, in cells, of the minimised panel including its border. The HUD is clipped to the transcript.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.hudPlace",
        category: Category::Panel,
        ty: SettingTy::Enum(&["float", "right", "top", "bottom"]),
        default: "float",
        doc: "Where the minimised panel sits: `float` (a card over the transcript's top-right corner, never over the scrollbar, input or footer), `right` (a column at the transcript's right, top-aligned, that the transcript gives up for its full height), `top` (rows above the transcript) or `bottom` (rows between the transcript and the input). Only `float` covers transcript text, and it clears the cells under the card. `right` falls back to `top` when the chat would drop under `panel.chatMinCols`, and `float` does too when `panel.hudFloatWrap` is on. An overlaying `float` card falls back to `top` when it would leave fewer than 12 cells (the narrowest card) of text beside it, as on a phone. With panel.hudFloatWrap on, float takes its columns from the transcript instead.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.design",
        category: Category::Panel,
        ty: SettingTy::Enum(&["classic", "redesign"]),
        default: "classic",
        doc: "Which side panel design a chat draws. A running chat picks a change up: a settings-file edit is read by the chat's look poll, and `/panel design` writes the global choice and takes effect at once. `classic` (the default) is today's panel. `redesign` adds Home as the first tab and keeps the live Agents tree, drawn from the same agents data; every other tab keeps its classic renderer. Set `classic` to switch back.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.hudFloatWrap",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether a float HUD card takes its columns from the transcript, so the transcript wraps at the width left of the card. Off (the default) the card floats over the transcript's top-right corner and the transcript keeps its full width. Only `float` reads it; `right`, `top` and `bottom` are unchanged.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.hudShowEmpty",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Keeps the minimised panel drawn while its tab has no rows, as an empty card. Off hides the card until the tab has rows.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.hudYieldsToPanel",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "true",
        doc: "While a `frank panel` program is attached to the daemon, the minimised panel's HUD card is not drawn (the transcript keeps its columns) unless a decision is open; `false` keeps the HUD drawn beside it. Ctrl-B, `/panel` and the docked and popup modes are unchanged.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.minCols",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "30",
        doc: "Smallest width, in cells, the docked side-panel column may be.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.chatMinCols",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "40",
        doc: "Smallest chat width, in cells, kept beside a docked side panel. A screen narrower than this plus three cells stacks the panel under the chat.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.popupPercent",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "80",
        doc: "Width and height of the popup side panel, as a percent of the screen.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.readingHeightPercent",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "66",
        doc: "Height of the panel stacked under the chat while the Inbox reading view is open, as a percent of the body height. The panel is never shorter than its normal stacked height.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.readingChatRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "10",
        doc: "Rows kept for the chat (transcript and input) while the stacked panel is raised for the Inbox reading view.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.startMode",
        category: Category::Panel,
        ty: SettingTy::Enum(&["off", "min", "dock", "pop"]),
        default: "min",
        doc: "The side panel's mode when a chat opens: `off` (closed), `min` (floating HUD), `dock` (docked column) or `pop` (popup box). Ctrl-B and `/panel` change it for the session.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.startTab",
        category: Category::Panel,
        ty: SettingTy::Str,
        default: "agents",
        doc: "The side panel tab a chat selects when it opens, by tab id (`agents`, `inbox`, `todos`, and so on, as `panel.tabs` names them). A name not in `panel.tabs` selects the first listed tab.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.inboxMobile",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "The classic Inbox tab and the redesign's Work tab draw one full-width view at a time: the list, or the reading pane with its reply box. Off: the classic Inbox tab keeps the list and the reading pane side by side at 96 cells and wider and stacks the pane under the list below that; the Work tab draws its list, `r` on a row that takes free text opens its reading view with the `reply ›` line, one Esc returns to the list, and Enter on a row leaves the list in place.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.issueShape",
        category: Category::Panel,
        ty: SettingTy::Enum(&["drawer", "popup"]),
        default: "drawer",
        doc: "Where /issue draws its card: drawer = a band at the bottom of the transcript; popup = centred over the chat.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.sidechatStrip",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Draws the sidechat strip: one row naming the /issue drawer's state (idle, or kept with the logged line count), shown with panel.issueShape = drawer.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.focusMark",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Draws the border of the pane that holds the keys (the chat composer, the docked column, the popup card) in the focusAccent theme colour and the other panes in panelBorder.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.sidechatGlyph",
        category: Category::Panel,
        ty: SettingTy::Str,
        default: "▸",
        doc: "The glyph the sidechat strip draws before its label (the /issue drawer's row). Shown with panel.issueShape = drawer and panel.sidechatStrip on.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.detailPreviewBytes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "4096",
        doc: "Most bytes of a skill's `SKILL.md` the panel's Selected Detail pane draws. `0` draws no preview lines.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.settledReportBytes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "200",
        doc: "Most bytes of a settled lane's report the panel document carries. The full text stays on the lane, and `frank lane show LANE --json` returns it. `0` leaves the field out.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.fleetTailBytes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "262144",
        doc: "Most bytes read from the end of `gate.landingsFile` and of the gate step timings for the panel document's fleet section. `0` reads neither.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.fleetRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "40",
        doc: "Most landings, landing hours, gate steps, READY heads and schedules the panel document's fleet section lists, each. `0` lists none.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.tabs",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: r#"["agents", "inbox", "units", "todos", "devices", "usage", "models", "sessions", "extensions", "settings", "proxy", "irc", "rules"]"#,
        doc: "The side panel's tabs, in strip order: v2's own `todos`, `devices`, `lanes`, `agents`, `inbox`, `usage`, `models`, `sessions`, `queue`, `settings`, `hooks`, `extensions` and `providers`, the docked column's `proxy`, `gates`, `units` and `irc`, or an extension tab's id `ext.<extension>.<tab>`, checked as one string of 1 to 32 bytes of lowercase letters, digits, `_`, `-` or `.` including the `ext.` prefix. The docked and popup side panel draws its tabs in this order and skips the v2 ids its own column has no tab for (`lanes`); the HUD and the `frank-panel` program draw the v2 ids and skip `proxy`, `gates`, `units` and `irc`. The ids `session`, `jobs`, `subagents`, `machine` and `detail` were removed; a value naming one fails the settings load as an unknown id does. `]` and `[` move between the tabs of whichever of the two is on screen, and every loaded extension tab joins that walk after them: the HUD leaves out an extension tab the list does not name, while the column draws every loaded one. An id of neither form fails the settings load.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.settingsRows",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: r#"["panel.tabs", "panel.hudTabs", "panel.dockCols", "panel.hudCols", "panel.agentsActiveOnly", "panel.agentsChatSplit", "panel.motion", "fx.tabSwitch.preset", "fx.panelOpen.preset", "fx.popupOpen.preset", "fx.startup.preset", "tui.vimMode", "tui.keyBurstMaxBytes", "tui.pasteMarkerLines", "tui.pasteMarkerChars"]"#,
        doc: "The settings ids the old column's Settings tab lists: the panel.* rows first, then the fx.* rows, then the rest, each group in list order. Each must be a registry id, or the settings load fails.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.tabGroups",
        category: Category::Panel,
        ty: SettingTy::List("int"),
        default: "[4, 2, 6]",
        doc: "Sizes of the side panel strip's groups, in `panel.tabs` order: the first group is Work, the next Machine, and the last is More. The last group is the collapsed More group: it shows as `⋯More` until one of its tabs is selected, then as `⋯<tab>`. Each size is a positive integer. `[]` draws the strip as one flat group with the old `+N more` window.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.motion",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Runs the chat's animations. It is the master switch over every `fx.*` surface: off plays no effect and stops the frame clock, so an idle chat wakes for nothing.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.fxFrameMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "16",
        doc: "The frame period while an `fx.*` effect is live, in milliseconds. The default draws about 60 frames a second.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageWindowDays",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1",
        doc: "Days of the session's `call` records the Usage tab totals. `0` keeps nothing, so the tab draws its empty state and the `usage` section is omitted.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.detailRefreshMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Smallest gap, in milliseconds, between two journal reads for the Usage tab while a turn runs or the chat idles. A turn end, a session change, and a new transcript view read the journal at once, whatever this says, so a finished turn shows without waiting. A slower refresh keeps a long journal off the repaint path.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageTokenRefreshMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "5000",
        doc: "Smallest gap, in milliseconds, between two reads of the Usage tab's token totals from the metrics index while the daemon feeds a panel. A read aggregates again only when the index's data version or the minute has moved, so a busy daemon reads at most once per this interval; the totals show at most this late. `0` reads on every change.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageSeatHoldSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "300",
        doc: "How long, in seconds, the Usage tab's per-seat spend rows are held before a re-read from the metrics index. Empty rows are retried when the index stamp changes; non-empty rows are held for this duration regardless of index changes. `0` reads the rows every time.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "200",
        doc: "Newest request rows the Usage tab lists. The provider, model and account groups and the totals still cover every request in the window. `0` lists every request.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageTokens",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Shows the Usage tab's token graph and the by-model and by-seat token tables, read from the metrics index. Off, the tab keeps its look and the daemon does not read the index for tokens.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageTokenRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "8",
        doc: "Most rows each of the Usage tab's per-hour, per-day and by-lane token lists draws. `0` draws every row.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageRange",
        category: Category::Panel,
        ty: SettingTy::Enum(&["1h", "12h", "day", "week"]),
        default: "day",
        doc: "The window the Usage tab's token graph totals over: `1h`, `12h`, `day` or `week`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.usageGraph",
        category: Category::Panel,
        ty: SettingTy::Enum(&[
            "stacked",
            "stacked no cache",
            "time",
            "time no cache",
            "grouped",
            "line",
            "spark",
            "gauge",
        ]),
        default: "stacked",
        doc: "The style of the Usage tab's token graph: `stacked` (one column per model), `time` (one column per bucket), each with `no cache` (cache read left out), `grouped`, `line`, `spark` or `gauge`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.providersProbeSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds between reads of the Providers tab's credential sources while that tab is open. Each read runs every distinct credential command once, keeps only its exit status, and never keeps the key. `0` reads once, when the tab opens, and the tab's refresh key reads again.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.todoPreviewRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "3",
        doc: "Most items a todo phase shows in the side panel before the rest collapse into a count row. `0` draws every item.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.rulesCard",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Draws the Rules card in the chat: one row per rule an advisor note named, with its count and last matched text.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.laneRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most lane rows the Lanes tab draws before the rest collapse into one count row. `0` draws every lane.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.treeCollapseThreshold",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1",
        doc: "Most children one parent may have and still be listed in the tree view. A parent with more folds all its children into one summary row. `0` folds every parent.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.devicePollMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds between polls of the Devices tab's machines. Values below 250 run at 250. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.processPollSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds between reads of the machine's process list (the Devices tab's top process, process count and local models). 0 reads it on every device poll. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.sshTimeoutMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "15000",
        doc: "Milliseconds an ssh poll of a device may run before it is cut off and the device draws unreachable. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.sshStderrBytes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "16384",
        doc: "Most stderr bytes kept from a failed ssh poll of a device. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentRows",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "12",
        doc: "Most agent rows the Agents tab draws before the rest collapse into one count row. `0` draws no agent rows and still draws the role headings.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.waitingSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "30",
        doc: "How long a build-slot or gate wait lasts before the lane and its unit count as waiting in the Agents and Units tabs. Read only while `panel.waitingView` is on.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.waitingView",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Shows the Waiting view: the Agents tab's alt+s cycle gains a Waiting view, the Units board gains a Waiting section, and a build-slot or gate wait past `panel.waitingSecs` reads as waiting, and a gate run holding a build slot reads as gating. Off keeps the Agents tab's two-state alt+s flip and leaves waits out of both tabs. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsIdleSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "600",
        doc: "Seconds a running lane may go with no model or tool activity before the Agents tab shows it idle and stops counting it as working. 0 turns the check off.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.readTimeoutSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds a panel client may stay silent before its connection thread gives up on it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.writeTimeoutSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds a panel write may stall before its connection is dropped. Drop waits at most this long on a client that stopped reading.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.headLimitBytes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "8192",
        doc: "Most bytes of one panel HTTP request head. `0` is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsActiveOnly",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Shows only the running, waiting, queued and stalled agents in the Agents tab, or every agent, settled ones included. It covers the docked and popup side panel and `frank --tab Agents`; the standalone `frank-panel` keeps every row. The `app.chat.panelSettledToggle` key flips it in the chat, and with `panel.waitingView` on it cycles All, Active and Waiting.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.wideCols",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "96",
        doc: "Minimum Agents and Home body width, in cells, for the tree beside the open lane's chat when `panel.agentsChatSplit` is on. If the setting is off or the body is narrower, the open lane's chat fills the body. On Home the width counts the AGENTS area below the rule, which is the only part the split covers.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsChatSplit",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Prefers the Agents and Home trees beside the open lane's chat in the terminal when there is room. On Home the split covers only the AGENTS area below the rule. Off keeps the normal chat-only view.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsMeter",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Draws the one-line cpu, mem, gate and gpu strip at the foot of the Agents body. false hides it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.density",
        category: Category::Panel,
        ty: SettingTy::Enum(&["cozy", "compact"]),
        default: "cozy",
        doc: "Density of the Agents tab. cozy draws a live ↳ line with each lane row's last tool call; compact hides it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsPlaybookTag",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Writes each unit row's playbook in its tag as `⟨seat · playbook⟩`, with `-` when the brief names none. `false` keeps the tag as `⟨seat⟩`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsGroupByPlaybook",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Groups the Agents tree's rows under one dim header per bare playbook name, the name then its count (`feature ●3`), sorted by name. Rows with no playbook, `-`, `none` or an empty one, go under one `no playbook` header last. `false` keeps the tree as it is.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.agentsScope",
        category: Category::Panel,
        ty: SettingTy::Enum(&["cwd", "all"]),
        default: "cwd",
        doc: "Which lanes the Agents tab lists: `cwd` lists the lanes whose project or owning session cwd is the chat's start directory or under it, with their descendants, and one header per project when that directory holds several; `all` lists every lane.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.hudTabs",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: r#"["inbox", "agents", "rules"]"#,
        doc: "The minimised panel's tabs, as tab ids, in the same format as `panel.tabs`. An empty list shows the column's selected tab with no tab row, as the HUD did before tabs existed. A single entry shows the HUD without a tab row.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.cycle",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: r#"["min", "dock", "pop"]"#,
        doc: "The modes Ctrl-B and `/panel` step through, in order, as `off`, `min`, `dock` or `pop`. Name at least two distinct modes, each at most once. A step moves to the next listed mode after the current one; a current mode that is not listed steps to the first listed mode. The default steps min, dock, pop and back to min, so `off` is not in the cycle until listed.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.maxConnections",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "64",
        doc: "Most panel connections served at once; one more is closed without an answer. `panel.maxConnections` defaults to 64, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.retryMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "250",
        doc: "The wait before the next subscribe attempt while no daemon answers, in milliseconds. `panel.retryMs` defaults to 250, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.idleExitSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds the `frank-panel` program stays up with no daemon feed and no HTTP client before it exits. `panel.idleExitSecs` defaults to 300, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.abandonedPollMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds between the panel's checks of whether it still has a reason to run: its agent directory is there and it has not been idle past `panel.idleExitSecs`. `panel.abandonedPollMs` defaults to 1000, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.acceptBackoffMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1000",
        doc: "The panel server's pause after a failed accept, in milliseconds, so a persistent error does not spin. `panel.acceptBackoffMs` defaults to 1000, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.wakeTimeoutMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds the closing panel server waits to connect to its own listener to wake the accept thread. `panel.wakeTimeoutMs` defaults to 1000, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.probeTimeoutMs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds the chat waits on each read or write while it asks what serves `panel.listen` before it starts a panel, and the total `frank usage` waits for the daemon's forecast before it prints without one. `panel.probeTimeoutMs` defaults to 1000, and `0` is refused.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.allowedHosts",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Host names a request's Host header may carry besides the bound address and, on a loopback bind, the loopback names. `panel.allowedHosts` defaults to an empty list.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.phone",
        category: Category::Panel,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the portal page is open to your own Tailscale devices, after signing in once (`true`), or only to this Mac (`false`). `panel.phone` defaults to false.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.undoSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "6",
        doc: "How long, in seconds, an answer can be undone before it is sent. `panel.undoSecs` defaults to 6, and `0` is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.signInMinutes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "10",
        doc: "How long, in minutes, a sign-in code works. `panel.signInMinutes` defaults to 10, and `0` is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.planFiles",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: r#"["Finish plan.md", "Checklists.md"]"#,
        doc: "The notes files the Plan tab reads, as file names. `panel.planFiles` defaults to `Finish plan.md` and `Checklists.md`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.notes",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "A project folder with discovered notes needs no row. A row of only `<project folder>` hides that project. To specify notes, use `<project folder>=<notes folder>` with an optional `=<name>` after it. Paths must be absolute or `~/`-relative and a supplied name must not be empty. Rows sharing a notes folder are one project: the first existing folder gives its key, folder and colour, and the later folders count for it. `panel.notes` defaults to an empty list.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.projectsFolders",
        category: Category::Panel,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Folders whose direct children are projects: a child folder with a notes folder (`vault` or `notes`, a symlink counts) directly holding a plan or index file is a project. The parents of folders a chat was opened in are always known. Absolute or `~/`-relative.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.contributionsRefreshSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "600",
        doc: "Seconds between GitHub refreshes while Contributions is visible (60 to 86400). Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.contributionsVisibleSecs",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "90",
        doc: "Seconds after a read that Contributions counts as visible (5 to 3600). Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.contributionsRequestsPerHour",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "40",
        doc: "Most GitHub requests Contributions may make in a rolling hour (10 to 40). Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "panel.bodyLimitBytes",
        category: Category::Panel,
        ty: SettingTy::Int,
        default: "65536",
        doc: "Most bytes of one message the portal page may send in one go. `panel.bodyLimitBytes` defaults to 65536, and `0` is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

/// `sampleMs`, `maxConnections` and `retryMs` must be at least 1: a zero spacing, connection cap or
/// retry wait would stop the panel, so the load refuses it and names the key.
pub fn check(settings: &Settings) -> Result<()> {
    let panel = settings.get::<PanelSettings>();
    ensure!(panel.sample_ms >= 1, "panel.sampleMs must be at least 1, got 0");
    ensure!(
        panel.max_connections >= 1,
        "panel.maxConnections must be at least 1, got 0"
    );
    ensure!(panel.retry_ms >= 1, "panel.retryMs must be at least 1, got 0");
    ensure!(panel.idle_exit_secs >= 1, "panel.idleExitSecs must be at least 1, got 0");
    ensure!(panel.abandoned_poll_ms >= 1, "panel.abandonedPollMs must be at least 1, got 0");
    ensure!(panel.accept_backoff_ms >= 1, "panel.acceptBackoffMs must be at least 1, got 0");
    ensure!(panel.wake_timeout_ms >= 1, "panel.wakeTimeoutMs must be at least 1, got 0");
    ensure!(panel.probe_timeout_ms >= 1, "panel.probeTimeoutMs must be at least 1, got 0");
    ensure!(panel.undo_secs >= 1, "panel.undoSecs must be at least 1, got 0");
    ensure!(panel.sign_in_minutes >= 1, "panel.signInMinutes must be at least 1, got 0");
    ensure!(panel.body_limit_bytes >= 1, "panel.bodyLimitBytes must be at least 1, got 0");
    ensure!(
        (60..=86400).contains(&panel.contributions_refresh_secs),
        "panel.contributionsRefreshSecs must be between 60 and 86400, got {}",
        panel.contributions_refresh_secs
    );
    ensure!(
        (5..=3600).contains(&panel.contributions_visible_secs),
        "panel.contributionsVisibleSecs must be between 5 and 3600, got {}",
        panel.contributions_visible_secs
    );
    ensure!(
        (10..=40).contains(&panel.contributions_requests_per_hour),
        "panel.contributionsRequestsPerHour must be between 10 and 40, got {}",
        panel.contributions_requests_per_hour
    );
    for row in &panel.notes {
        let mut sides = row.splitn(3, '=').map(str::trim);
        if row.trim().is_empty() {
            bail!("panel.notes row {row:?} must be `<project folder>` to hide a project, `<project folder>=<notes folder>` or `<project folder>=<notes folder>=<name>`");
        }
        for side in sides.by_ref().take(2) {
            ensure!(
                Path::new(side).is_absolute() || side.starts_with("~/"),
                "panel.notes row {row:?}: {side:?} must be an absolute path or `~/`-relative"
            );
        }
        if let Some(name) = sides.next() {
            ensure!(
                !name.is_empty(),
                "panel.notes row {row:?}: the name after the second `=` is empty"
            );
        }
    }
    for folder in &panel.projects_folders {
        ensure!(
            Path::new(folder).is_absolute() || folder.starts_with("~/"),
            "panel.projectsFolders entry {folder:?} must be an absolute path or `~/`-relative"
        );
    }
    Ok(())
}

/// The `login.*` keys: the global `[login]` table that `frank login` reads. `value` falls through to it.
fn login_value(settings: &Settings, id: &str) -> Option<String> {
    let login = settings.get::<LoginSettings>();
    Some(match id {
        "login.callbackTimeoutSecs" => login.callback_timeout_secs.to_string(),
        "login.callbackConnectionSecs" => login.callback_connection_secs.to_string(),
        "login.refreshRequestSecs" => login.refresh_request_secs.to_string(),
        "login.refreshLockWaitSecs" => login.refresh_lock_wait_secs.to_string(),
        "login.refreshLockStaleSecs" => login.refresh_lock_stale_secs.to_string(),
        "login.refreshLockPollMs" => login.refresh_lock_poll_ms.to_string(),
        "login.anthropic.authorizeUrl" => login.anthropic.authorize_url.clone(),
        "login.anthropic.tokenUrl" => login.anthropic.token_url.clone(),
        "login.anthropic.clientId" => login.anthropic.client_id.clone(),
        "login.anthropic.scope" => login.anthropic.scope.clone(),
        "login.anthropic.callbackPort" => login.anthropic.callback_port.to_string(),
        "login.anthropic.refreshSkewSecs" => login.anthropic.refresh_skew_secs.to_string(),
        "login.chatgpt.authorizeUrl" => login.chatgpt.authorize_url.clone(),
        "login.chatgpt.tokenUrl" => login.chatgpt.token_url.clone(),
        "login.chatgpt.clientId" => login.chatgpt.client_id.clone(),
        "login.chatgpt.scope" => login.chatgpt.scope.clone(),
        "login.chatgpt.callbackPort" => login.chatgpt.callback_port.to_string(),
        "login.chatgpt.refreshSkewSecs" => login.chatgpt.refresh_skew_secs.to_string(),
        "login.xai.tokenUrl" => login.xai.token_url.clone(),
        "login.xai.clientId" => login.xai.client_id.clone(),
        "login.xai.scope" => login.xai.scope.clone(),
        "login.xai.refreshSkewSecs" => login.xai.refresh_skew_secs.to_string(),
        "login.xai.pollIntervalSecs" => login.xai.poll_interval_secs.to_string(),
        "login.xai.deviceTimeoutSecs" => login.xai.device_timeout_secs.to_string(),
        _ => return None,
    })
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let panel = settings.get::<PanelSettings>();
    Some(match id {
        "panel.enabled" => panel.enabled.to_string(),
        "panel.listen" => panel.listen.clone(),
        "panel.sampleMs" => panel.sample_ms.to_string(),
        "panel.historyPoints" => panel.history_points.to_string(),
        "panel.sessionsShown" => panel.sessions_shown.to_string(),
        "panel.nvidiaSmi" => panel.nvidia_smi.clone(),
        "panel.dockCols" => panel.dock_cols.to_string(),
        "panel.hudCols" => panel.hud_cols.to_string(),
        "panel.hudPlace" => hud_place_name(panel.hud_place).to_owned(),
        "panel.design" => panel.design.name().to_owned(),
        "panel.hudFloatWrap" => panel.hud_float_wrap.to_string(),
        "panel.hudShowEmpty" => panel.hud_show_empty.to_string(),
        "panel.hudYieldsToPanel" => panel.hud_yields_to_panel.to_string(),
        "panel.minCols" => panel.min_cols.to_string(),
        "panel.chatMinCols" => panel.chat_min_cols.to_string(),
        "panel.popupPercent" => panel.popup_percent.to_string(),
        "panel.readingHeightPercent" => panel.reading_height_percent.to_string(),
        "panel.readingChatRows" => panel.reading_chat_rows.to_string(),
        "panel.startMode" => panel.start_mode.arm().to_owned(),
        "panel.startTab" => panel.start_tab.clone(),
        "panel.inboxMobile" => panel.inbox_mobile.to_string(),
        "panel.issueShape" => issue_shape_name(panel.issue_shape).to_owned(),
        "panel.sidechatStrip" => panel.sidechat_strip.to_string(),
        "panel.sidechatGlyph" => panel.sidechat_glyph.clone(),
        "panel.focusMark" => panel.focus_mark.to_string(),
        "panel.detailPreviewBytes" => panel.detail_preview_bytes.to_string(),
        "panel.settledReportBytes" => panel.settled_report_bytes.to_string(),
        "panel.fleetTailBytes" => panel.fleet_tail_bytes.to_string(),
        "panel.fleetRows" => panel.fleet_rows.to_string(),
        "panel.tabs" => panel.tabs.join(","),
        "panel.settingsRows" => panel.settings_rows.join(","),
        "panel.tabGroups" => panel
            .tab_groups
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(","),
        "panel.motion" => panel.motion.to_string(),
        "panel.fxFrameMs" => panel.fx_frame_ms.to_string(),
        "panel.usageWindowDays" => panel.usage_window_days.to_string(),
        "panel.detailRefreshMs" => panel.detail_refresh_ms.to_string(),
        "panel.usageTokenRefreshMs" => panel.usage_token_refresh_ms.to_string(),
        "panel.usageSeatHoldSecs" => panel.usage_seat_hold_secs.to_string(),
        "panel.usageRows" => panel.usage_rows.to_string(),
        "panel.usageTokens" => panel.usage_tokens.to_string(),
        "panel.usageTokenRows" => panel.usage_token_rows.to_string(),
        "panel.usageRange" => panel.usage_range.name().to_owned(),
        "panel.usageGraph" => panel.usage_graph.name().to_owned(),
        "panel.providersProbeSecs" => panel.providers_probe_secs.to_string(),
        "panel.todoPreviewRows" => panel.todo_preview_rows.to_string(),
        "panel.rulesCard" => panel.rules_card.to_string(),
        "panel.modelsShowUsage" => panel.models_show_usage.to_string(),
        "panel.laneRows" => panel.lane_rows.to_string(),
        "panel.treeCollapseThreshold" => panel.tree_collapse_threshold.to_string(),
        "panel.devicePollMs" => panel.device_poll_ms.to_string(),
        "panel.processPollSecs" => panel.process_poll_secs.to_string(),
        "panel.sshTimeoutMs" => panel.ssh_timeout_ms.to_string(),
        "panel.sshStderrBytes" => panel.ssh_stderr_bytes.to_string(),
        "panel.agentRows" => panel.agent_rows.to_string(),
        "panel.waitingSecs" => panel.waiting_secs.to_string(),
        "panel.waitingView" => panel.waiting_view.to_string(),
        "panel.agentsIdleSecs" => panel.agents_idle_secs.to_string(),
        "panel.readTimeoutSecs" => panel.read_timeout_secs.to_string(),
        "panel.writeTimeoutSecs" => panel.write_timeout_secs.to_string(),
        "panel.headLimitBytes" => panel.head_limit_bytes.to_string(),
        "panel.agentsActiveOnly" => panel.agents_active_only.to_string(),
        "panel.wideCols" => panel.wide_cols.to_string(),
        "panel.agentsChatSplit" => panel.agents_chat_split.to_string(),
        "panel.agentsMeter" => panel.agents_meter.to_string(),
        "panel.density" => density_name(panel.density).to_owned(),
        "panel.agentsPlaybookTag" => panel.agents_playbook_tag.to_string(),
        "panel.agentsGroupByPlaybook" => panel.agents_group_by_playbook.to_string(),
        "panel.agentsScope" => panel.agents_scope.name().to_owned(),
        "panel.hudTabs" => panel.hud_tabs.join(","),
        "panel.cycle" => panel.cycle.join(","),
        "panel.maxConnections" => panel.max_connections.to_string(),
        "panel.retryMs" => panel.retry_ms.to_string(),
        "panel.idleExitSecs" => panel.idle_exit_secs.to_string(),
        "panel.abandonedPollMs" => panel.abandoned_poll_ms.to_string(),
        "panel.acceptBackoffMs" => panel.accept_backoff_ms.to_string(),
        "panel.wakeTimeoutMs" => panel.wake_timeout_ms.to_string(),
        "panel.probeTimeoutMs" => panel.probe_timeout_ms.to_string(),
        "panel.allowedHosts" => panel.allowed_hosts.join(","),
        "panel.phone" => panel.phone.to_string(),
        "panel.undoSecs" => panel.undo_secs.to_string(),
        "panel.signInMinutes" => panel.sign_in_minutes.to_string(),
        "panel.planFiles" => panel.plan_files.join(","),
        "panel.notes" => panel.notes.join(","),
        "panel.contributionsRefreshSecs" => panel.contributions_refresh_secs.to_string(),
        "panel.contributionsVisibleSecs" => panel.contributions_visible_secs.to_string(),
        "panel.contributionsRequestsPerHour" => panel.contributions_requests_per_hour.to_string(),
        "panel.projectsFolders" => panel.projects_folders.join(","),
        "panel.bodyLimitBytes" => panel.body_limit_bytes.to_string(),
        _ => return login_value(settings, id),
    })
}
