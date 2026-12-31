//! The panel's wire types: the `frank.panel/1` snapshot and the events that carry it.
//! A number the harness does not know is absent from the document, never zero.

use std::borrow::Cow;
use std::collections::BTreeMap;

use frank_types::loader::LoadedManifest;
use serde::{Deserialize, Serialize};

use frank_types::hook::{HookEvent, HookOutcome};
use frank_types::{AgentEvent, LaneState, LaneTool, Message};

mod lane_tier; pub use lane_tier::LaneTier; mod patch; // LaneTier, and the frank.panel/1 document diff
mod token_bucket;
pub use patch::{Change, InboxPatch, ListPatch, PanelPatch, PatchError, Rows};
mod redact; pub use redact::redact_url; mod replies; pub use replies::ReplyLine;
pub mod attempts;
pub mod listed; pub use listed::{ListedLane, SETTLED_LIST_MS, listed_lanes};
pub mod project;

pub const SCHEMA: &str = "frank.panel/1";

/// One hour in milliseconds: the token series bucket width for a window of two days or less.
pub const HOUR_MS: u64 = 3_600_000;
/// One day in milliseconds: the token series bucket width beyond two days, and a UTC day.
pub const DAY_MS: u64 = 86_400_000;
/// One minute in milliseconds: the bucket width of the Usage tab's one-hour token range.
pub const MINUTE_MS: u64 = 60_000;

/// One Usage tab token range: its label, how far back it reaches from now, and its series bucket width.
pub struct TokenRangeSpec {
    pub label: &'static str,
    pub span_ms: u64,
    pub bucket_ms: u64,
}

/// The ranges the Usage tab's token graphs switch between, shortest first.
pub const TOKEN_RANGES: [TokenRangeSpec; 4] = [
    TokenRangeSpec {
        label: "1h",
        span_ms: HOUR_MS,
        bucket_ms: 5 * MINUTE_MS,
    },
    TokenRangeSpec {
        label: "12h",
        span_ms: 12 * HOUR_MS,
        bucket_ms: HOUR_MS,
    },
    TokenRangeSpec {
        label: "day",
        span_ms: DAY_MS,
        bucket_ms: HOUR_MS,
    },
    TokenRangeSpec {
        label: "week",
        span_ms: 7 * DAY_MS,
        bucket_ms: DAY_MS,
    },
];

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelState {
    pub schema: String,
    pub harness: HarnessInfo,
    pub session: SessionState,
    pub model: ModelInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenCounts>,
    /// Token usage over the window, read from the metrics index; absent when `panel.usageTokens` is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<SpeedInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextFill>,
    /// Todo phases from the session's todo roster; absent when the session has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos: Option<Vec<TodoPhaseView>>,
    /// The live asks of a registered root chat (open, waiting on the user, or paused after failed
    /// rounds), oldest first; absent when it has none. The Work tab and the portal list them so asks
    /// that rest while agents run stay in sight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks: Option<Vec<AskRowView>>,
    /// Background jobs; absent when there is nothing to show, never zero-length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Vec<JobInfo>>,
    /// The running background commands of every session and lane the daemon holds, oldest first; `jobs` is this
    /// document's session alone. Absent when none runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_jobs: Option<Vec<JobInfo>>,
    /// Running and finished `task` children; absent when there is nothing to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Vec<SubagentInfo>>,
    /// Settings keys with the value each resolves to and the layer that set it; absent until the
    /// Settings tab asks for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Vec<SettingView>>,
    /// Every configured hook, fired or not; absent when no extension declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<Vec<HookInfo>>,
    /// Agent lanes; absent when there is nothing to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<Vec<LaneInfo>>,
    /// The projects the panel knows, resolved once in the feed: canonical folder, member folders, display name and colour index. Absent in an older daemon's document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<ProjectInfo>>,
    /// Every daemon lane and every session's `task` child in one list, with `origin` saying which. A
    /// daemon document carries the agents the daemon holds; absent when empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentInfo>>,
    /// Recent hub sends for the IRC tab, oldest first, bounded by `msg.historyLimit`. This is hub
    /// traffic, not prompt text; absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub irc: Option<Vec<IrcMessage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineInfo>,
    /// The Agents tab's where-it-runs summary: the lanes each machine runs and the build steps each
    /// machine ran. Absent when the chat builds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_runs: Option<WhereRuns>,
    /// Sessions, newest activity first. A daemon document lists the sessions the daemon holds, loaded
    /// or not; a chat's document lists its saved sessions. Absent when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<SessionRowView>>,
    /// Waiting items: steering and follow-up messages, daemon turns, lane admission waits and build
    /// slot waiters. Absent when nothing waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<Vec<QueueItemView>>,
    /// The decision inbox: open items, urgent first. Absent when no item is open, so a user with
    /// nothing to decide sees the same HUD as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox: Option<InboxView>,
    /// The mail section: the hub messages sent to the root, newest first, bounded by
    /// `msg.historyLimit`. Absent when there is no mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<MailView>,
    /// The background activities this machine runs right now: update installs, landings and build
    /// slots. Absent when none runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activities: Option<Vec<ActivityView>>,
    /// The loaded extensions, their published tabs and the skills on offer. Absent when the
    /// harness has none of the three to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<ExtensionsView>,
    /// The configured rules for the Config page's Rules section. Absent when none are configured.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub rules: Option<Vec<RuleView>>,
    /// Spending over the `panel.usageWindowDays` window; absent when the window holds no request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageInfo>,
    /// The five-hour and weekly plan windows each account's usage endpoint reports, one entry per window. Absent when no
    /// endpoint publishes one, so a provider with no plan shows no limit rather than a zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_limits: Option<Vec<PlanLimit>>,
    /// The providers and accounts whose newest finished request failed. Empty when none did; absent
    /// when nobody read it, so a chat keeps its own list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_failures: Option<Vec<RequestFailure>>,
    /// The balance each provider last reported. Empty when none has one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_balances: Vec<ProviderBalance>,
    /// Journal counts for the Detail tab; absent when the session has no journal entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<DetailInfo>,
    /// The model catalog and the role rows; absent when the catalog and `modelRoles` are both empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<ModelsInfo>,
    /// The catalog rows the Providers tab lists; absent when none were read.
    #[serde(default, skip_serializing_if = "skips_empty_providers")]
    pub providers: Option<Vec<ProviderInfo>>,
    /// One entry per machine the Devices tab draws. Absent when the feed carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<DeviceInfo>>,
    /// The build slot queue: the holders that wait for a build slot or hold one, across every machine. Absent when no
    /// build waits or holds a slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_queue: Option<Vec<BuildTicket>>,
    /// The lanes landing now: each runs `tools/land-branch.sh`, holding the land lock or waiting for it. Absent until the daemon sends one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_heads: Option<Vec<LandHead>>,
    /// The gate builds waiting for a build slot: the `gate-*` tickets in the build queue. Absent until the daemon sends one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates_queued: Option<u32>,
    /// The daemon's task board tasks, one row each, oldest board first; absent when no board holds a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<Vec<UnitInfo>>,
    /// The daemon's lane pool: lanes running, lanes waiting for a build slot and the refill verdict.
    /// Absent when no pool is reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<PoolView>,
    /// The gate receipts the Units and Gates tabs list, newest first; absent when no gate has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_receipts: Option<Vec<GateReceipt>>,
    /// The proxied model calls the Proxy tab lists; absent when the feed reads none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyView>,
    /// Landings, gate step times, READY heads and schedules of the whole daemon; absent when all are empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet: Option<FleetInfo>,
    /// `frank panel` programs subscribed to the daemon's feed, as the daemon counts them; 0 in a chat's own document.
    #[serde(default)]
    pub panel_clients: usize,
}

impl Clone for PanelState {
    fn clone(&self) -> Self {
        PanelState {
            schema: self.schema.clone(),
            harness: self.harness.clone(),
            session: self.session.clone(),
            model: self.model.clone(),
            tokens: self.tokens.clone(),
            token_usage: self.token_usage.clone(),
            speed: self.speed.clone(),
            context: self.context.clone(),
            todos: self.todos.clone(),
            asks: self.asks.clone(),
            jobs: self.jobs.clone(),
            running_jobs: self.running_jobs.clone(),
            subagents: self.subagents.clone(),
            settings: self.settings.clone(),
            hooks: self.hooks.clone(),
            lanes: self.lanes.clone(),
            projects: self.projects.clone(),
            agents: self.agents.clone(),
            irc: self.irc.clone(),
            machine: self.machine.clone(),
            where_runs: self.where_runs.clone(),
            sessions: self.sessions.clone(),
            queue: self.queue.clone(),
            inbox: self.inbox.clone(),
            mail: self.mail.clone(),
            activities: self.activities.clone(),
            extensions: self.extensions.clone(),
            rules: self.rules.clone(),
            usage: self.usage.clone(),
            plan_limits: self.plan_limits.clone(),
            request_failures: self.request_failures.clone(),
            provider_balances: self.provider_balances.clone(),
            detail: self.detail.clone(),
            models: self.models.clone(),
            providers: self.providers.clone(),
            devices: self.devices.clone(),
            build_queue: self.build_queue.clone(),
            land_heads: self.land_heads.clone(),
            gates_queued: self.gates_queued,
            units: self.units.clone(),
            pool: self.pool.clone(),
            gate_receipts: self.gate_receipts.clone(),
            proxy: self.proxy.clone(),
            fleet: self.fleet.clone(),
            panel_clients: self.panel_clients,
        }
    }
}

/// What the daemon's fleet has landed, gated and scheduled. A list is absent when empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetInfo {
    /// The newest rows of `gate.landingsFile`, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landings: Vec<Landing>,
    /// Landings per local hour, reverts left out; oldest first, only hours with a landing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landings_per_hour: Vec<LandingHour>,
    /// Seconds each gate step takes, slowest median first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_steps: Vec<GateStepTime>,
    /// The median over gate runs of the sum of the run's step seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_p50_secs: Option<f32>,
    /// Top-level completed lanes that reported a `READY` head no landing names, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ready_heads: Vec<ReadyHead>,
    /// The daemon's recurring lane schedules, the next due first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<ScheduleView>,
}

/// One landing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Landing {
    pub at_ms: u64,
    pub unit: String,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs: Option<u64>,
    /// The full READY heads a batch landing merged, read from its review cell; absent when it names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heads: Vec<String>,
    /// The lane ids the landing's lane cell names, comma-joined for a batch; absent when it names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<String>,
}

/// The landings of one local hour, which starts at `hour_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandingHour {
    pub hour_ms: u64,
    pub count: u32,
}

/// One gate step's run count and median and 90th percentile seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateStepTime {
    pub step: String,
    pub runs: u32,
    pub p50_secs: f32,
    pub p90_secs: f32,
}

/// One head a lane reported `READY` that has not landed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadyHead {
    pub lane: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_ms: Option<u64>,
}

/// One recurring lane schedule: `every_ms` for an interval, `cron` for a cron expression.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleView {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    pub next_due_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result: Option<ScheduleResultView>,
}

/// The last run of a command schedule row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleResultView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub output: String,
    pub at_ms: u64,
}

/// The lane pool's counts and its last refill verdict, as the top bar's pool segment shows them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolView {
    pub running: usize,
    pub waiting: usize,
    pub verdict: Option<PoolVerdict>,
    /// The running lanes by tier and today's settled ones. Absent from an older daemon, which counts none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tally: Option<LaneTally>,
}

/// The daemon's running lanes by tier, the part of them that waits, their count by machine, and the lanes it
/// settled since local midnight as completed or failed. `frank_rpc::running` turns it into the count readers print.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneTally {
    pub leads: usize,
    pub units: usize,
    pub workers: usize,
    pub waiting: usize,
    /// Running lanes by the machine name their rows carry; a row that names none is left out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, usize>,
    pub finished_today: usize,
    pub failed_today: usize,
}

/// Whether the pool admits another lane (`go`), or holds with the reason it gave.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum PoolVerdict {
    Go,
    Hold { reason: String },
}

/// One task on the daemon's task board, as the Units tab lists it. `parent` is the session whose
/// board holds the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitInfo {
    pub parent: String,
    pub id: String,
    pub title: String,
    pub state: UnitState,
    /// The lane, or the parent session, that claimed the task; absent when none has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimant: Option<String>,
    /// The stage the task's gate is in, such as `gate`; absent when the feed does not report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// How many attempts the task has made; absent when the feed does not count them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    /// The verdict of the task's last gate run; absent until one has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verdict: Option<String>,
    /// Why the task is blocked; absent when it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitState {
    Pending,
    Claimed,
    Done,
}

/// One gate run the Units and Gates tabs list: the task it gated, the host that ran it, the verdict
/// and when it finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateReceipt {
    pub unit: String,
    pub host: String,
    pub verdict: String,
    /// Milliseconds since the Unix epoch, when the gate finished.
    pub at_ms: u64,
    pub summary: String,
}

/// One hook an extension declared for one event: where it is configured, what it guards, how often
/// it ran, and its last run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookInfo {
    /// The extension's row name.
    pub name: String,
    pub event: HookEvent,
    /// The row's launch command, or its URL for an HTTP row.
    pub file: String,
    /// Whether `file` is an HTTP endpoint rather than a program.
    pub http: bool,
    /// The events the extension declares, which is what this hook stands in front of.
    pub guards: String,
    pub fired: u64,
    pub refused: u64,
    /// Runs of this hook that timed out this process; absent from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<u64>,
    /// The last run; absent until the hook fires once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<HookRun>,
    /// Whether the hook is switched on; absent when the feed does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The lane the hook is attached to; absent when it is not attached to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_id: Option<String>,
}

/// What one hook run did, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookRun {
    pub outcome: HookOutcome,
    /// The refusal text, set only for a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub elapsed_ms: u64,
    /// Milliseconds since the Unix epoch, when the run finished.
    pub at_ms: u64,
}

/// One HTTP attempt as the Usage tab lists it. `costNanoUsd` is absent when the attempt could not
/// be priced, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRequest {
    pub at_ms: u64,
    pub provider: String,
    pub model: String,
    /// The account label the attempt drew its key from, unmasked. A reader masks it for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
    /// False for an attempt that ended in an error or an abort.
    pub ok: bool,
    /// The failure reason, None for successful requests and for records written before this field
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One spending line: a group of requests with their own sums. An unknown count leaves the total
/// absent rather than short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTally {
    pub key: String,
    pub requests: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageInfo {
    pub window_days: u32,
    /// Oldest first, in journal order.
    pub requests: Vec<UsageRequest>,
    pub by_provider: Vec<UsageTally>,
    pub by_model: Vec<UsageTally>,
    pub by_account: Vec<UsageTally>,
    pub totals: UsageTally,
    /// The shown name of each account whose name differs from its label, keyed by label. A reader
    /// draws the name in place of the label and keeps the label as the key. Empty when none differs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub account_names: BTreeMap<String, String>,
}

/// One journal entry kind and how many of them the session holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordKindCount {
    pub kind: String,
    pub count: u64,
}

/// One answered turn: the messages it took and what it cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnCount {
    pub turn: u64,
    pub messages: u64,
    pub tool_calls: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
    /// Whether the turn's call succeeded; a turn with no call record is `ok`.
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetailInfo {
    pub kinds: Vec<RecordKindCount>,
    pub turns: Vec<TurnCount>,
}

/// An empty catalog leaves the wire the same as an absent one, so no key is sent for it.
fn skips_empty_providers(providers: &Option<Vec<ProviderInfo>>) -> bool {
    providers.as_ref().is_none_or(Vec::is_empty)
}

/// The model catalog and the role rows the Models tab draws. `show_usage` is the
/// `panel.modelsShowUsage` setting: false hides the usage column, and a row whose total is unknown
/// carries no `usageTokens` either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsInfo {
    pub show_usage: bool,
    pub models: Vec<ModelRowView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<RoleRowView>,
    /// One row per role folder and one per playbook, in draw order after the `roles` rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileRowView>,
}

/// One role folder or playbook, with the values that win under the loader's model precedence. Every
/// value carries the file that owns it, so an edit writes the file the value came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileRowView {
    pub kind: FileRowKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<CellView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileRowKind {
    Role,
    Playbook,
}

/// One value and the file that owns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CellView {
    pub value: String,
    pub owner: CellOwner,
}

/// The file a cell's value is written to: the role's `role.toml`, the active profile's
/// `profile.toml`, or the playbook's own frontmatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CellOwner {
    RoleToml,
    ProfileToml,
    Playbook,
}

/// One catalog row. `home` marks the model a new session starts on. A window, a total or a price
/// the harness does not know is absent from the document, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRowView {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub home: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_tokens: Option<u64>,
    /// Whether the row reasons; the catalog's `reasoning` flag defaults to false, so an unset flag arrives as `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    /// The input modalities the row accepts, as their wire names (`text`, `image`); empty when unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input: Vec<String>,
    /// The most output tokens one reply may ask for; absent when the row states none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// The account labels the row draws its key from; empty when the row names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    /// The input price in nano-USD per million tokens; absent when the row has no price, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price_nano_usd: Option<i64>,
    /// The output price in nano-USD per million tokens; absent when the row has no price, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price_nano_usd: Option<i64>,
}

/// One `modelRoles` row. `model` is absent when the role has no row yet, which the tab draws as an
/// empty cell the operator can set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleRowView {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The hub channel a message was posted to. `room` is absent for the default room (`msg.defaultRoom`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IrcChannel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    pub name: String,
}

/// One hub send the IRC tab shows: who sent it, who it went to, and whether it was delivered. A channel
/// post is one entry per member it went to; they share one `id` and carry the `channel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IrcMessage {
    pub id: String,
    pub from: String,
    pub to: String,
    pub body: String,
    pub ts_ms: u64,
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<IrcChannel>,
}

/// The proxied model calls the Proxy tab lists. The rows are Frank's proxy calls, oldest recorded first.
/// The whole `proxy` section is omitted when the snapshot is unavailable. An empty ring gives an empty `rows` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyView {
    pub rows: Vec<ProxyRow>,
}

/// One proxied model call: when it started, where it went and how it ended.
/// `status` is the downstream proxy HTTP status, not the upstream status. A streaming provider
/// failure has status 200 plus a short `error`. A failure before any HTTP response has no status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRow {
    pub at_ms: u64,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PanelState {
    /// The failing rows of `provider`; none when none failed or nobody read them.
    pub fn request_failures_of<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = &'a RequestFailure> + 'a {
        self.request_failures.iter().flatten().filter(move |failure| failure.provider == provider)
    }

    /// Takes the daemon feed's `agents`, `irc`, `units`, `inbox`, `mail`, `plan_limits`, `request_failures`, `build_queue`, `running_jobs` and `lanes` into this chat's own document. The chat's session
    /// lane stays first, then the daemon's roster follows without the lane the session already shows.
    /// The daemon's own row for that lane still hands over what only it meters — the tokens, the price,
    /// the failure, the report and the last tool call — because the chat's copy of its own lane is built from the turn in
    /// flight and knows none of them.
    /// Every other section stays the chat's own, so the chat's sessions, queue, settings, hooks, usage,
    /// detail, models, providers, extensions and devices are never replaced by the feed's.
    pub fn over_feed(mut self, feed: &PanelState) -> PanelState {
        self.agents.clone_from(&feed.agents); self.irc.clone_from(&feed.irc);
        self.asks.clone_from(&feed.asks);
        self.units.clone_from(&feed.units); self.pool.clone_from(&feed.pool);
        self.token_usage.clone_from(&feed.token_usage); self.inbox.clone_from(&feed.inbox);
        self.mail.clone_from(&feed.mail); self.gate_receipts.clone_from(&feed.gate_receipts);
        self.proxy.clone_from(&feed.proxy);
        self.fleet.clone_from(&feed.fleet);
        self.running_jobs.clone_from(&feed.running_jobs);
        self.request_failures.clone_from(&feed.request_failures);
        self.plan_limits.clone_from(&feed.plan_limits); self.build_queue.clone_from(&feed.build_queue);
        self.land_heads.clone_from(&feed.land_heads); self.gates_queued.clone_from(&feed.gates_queued);
        self.projects.clone_from(&feed.projects);
        self.panel_clients = feed.panel_clients;
        if let Some(roster) = &feed.lanes {
            let mut own = self.lanes.as_ref().and_then(|lanes| lanes.first().cloned());
            let own_id = own.as_ref().map(|lane| lane.id.clone());
            if let Some(metered) = roster.iter().find(|lane| Some(&lane.id) == own_id.as_ref())
                && let Some(own) = own.as_mut()
            {
                own.class.clone_from(&metered.class);
                own.owner.clone_from(&metered.owner);
                own.next_action.clone_from(&metered.next_action);
                own.tokens = metered.tokens;
                own.input_tokens = metered.input_tokens;
                own.output_tokens = metered.output_tokens;
                own.cached_tokens = metered.cached_tokens; own.cost_micros = metered.cost_micros;
                own.error.clone_from(&metered.error);
                own.failed = metered.failed; own.report.clone_from(&metered.report);
                own.last_tool.clone_from(&metered.last_tool); own.revivable = metered.revivable;
            }
            let mut lanes: Vec<LaneInfo> = own.into_iter().collect();
            lanes.extend(
                roster
                    .iter()
                    .filter(|lane| Some(&lane.id) != own_id.as_ref())
                    .cloned(),
            );
            self.lanes = Some(lanes);
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInfo {
    pub name: String,
    pub version: String,
    /// `frank-rpc/<PROTOCOL_VERSION>`.
    pub protocol: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    Idle,
    Reading,
    Generating,
    /// A turn is in flight and the row does not know whether it reads or streams.
    Running,
    Queued,
    /// A held session with no chat in memory.
    Unloaded,
    AwaitingApproval,
    WaitingOnAsk,
    Error,
    /// the last reply hit the output limit: it is cut off and resumable; not idle, not a failure
    CutOff,
    /// A phase word this build does not know, decoded from a newer daemon so the message still
    /// reads; it is never written.
    #[serde(other)]
    Unknown,
}

impl SessionPhase {
    /// The snake_case wire word, which is also the word `frank daemon ps` prints.
    pub fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Reading => "reading",
            Self::Generating => "generating",
            Self::Running => "running",
            Self::Queued => "queued",
            Self::Unloaded => "unloaded",
            Self::AwaitingApproval => "awaiting_approval",
            Self::WaitingOnAsk => "waiting_on_ask",
            Self::Error => "error",
            Self::CutOff => "cut_off",
            Self::Unknown => "unknown",
        }
    }

    /// A turn runs or waits on an answer, so a drain must wait for it.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Running
                | Self::Reading
                | Self::Generating
                | Self::AwaitingApproval
                | Self::WaitingOnAsk
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The session's display name, from its newest `session_info` entry. Absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `generating` while a turn streams, `reading` before its first content, `awaiting_approval`
    /// while a tool call waits on an approval, `waiting_on_ask` while an `ask` question waits for
    /// an answer, `error` when the last turn failed, `queued` when a message waits with no turn
    /// running, else `idle`.
    pub state: SessionPhase,
    pub turn: u64,
    /// Steering and follow-up messages waiting for a turn.
    pub queued: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_ms: Option<u64>,
    /// The retry waiting out its delay. Absent when none is scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryInfo>,
    /// The last compaction that landed. Absent until one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionInfo>,
}

/// A retry the session view shows while it waits. Cleared when the sequence ends or the retried
/// reply starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryInfo {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub error_message: String,
}

/// A compaction that landed, as the session view keeps the last one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionInfo {
    pub tokens_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
    pub timestamp: String,
}

/// The retry and compaction a session view folds from agent events. The chat and the daemon both
/// apply this, so a panel fed by either document sees the same facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMarks {
    pub retry: Option<RetryInfo>,
    pub compaction: Option<CompactionInfo>,
}

impl SessionMarks {
    /// Fold one event. A scheduled retry replaces the previous one and stays until the next
    /// user message or custom message that starts a turn. The feed keeps one document, so clearing the retry when it finishes would
    /// drop it before a reader saw it. A compaction stays as the last one that landed.
    pub fn apply(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                self.retry = Some(RetryInfo {
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay_ms: *delay_ms,
                    error_message: error_message.clone(),
                });
            }
            AgentEvent::MessageStart {
                message: Message::User(_) | Message::Custom(_),
            } => {
                self.retry = None;
            }
            AgentEvent::Compaction {
                tokens_before,
                tokens_after,
                timestamp,
            } => {
                self.compaction = Some(CompactionInfo {
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                    timestamp: timestamp.clone(),
                });
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// The model's context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCounts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostInfo {
    pub nano_usd: i64,
    /// Where the price came from, such as `catalog`.
    pub source: String,
}

/// One range of the Usage tab's token graphs: the calls in the `span_ms` before the feed's `now`, cut
/// into `bucket_ms` buckets, read with the same row cap as `TokenUsage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRange {
    /// The `TOKEN_RANGES` label: `1h`, `12h`, `day` or `week`.
    pub range: String,
    pub span_ms: u64,
    pub bucket_ms: u64,
    /// Every call in the range, failed calls included.
    pub totals: TokenTally,
    /// Oldest bucket first, zero where no call fell.
    pub series: Vec<TokenBucket>,
    /// One row per model read from the metrics index, most calls first, past `row_cap` folded into `other`.
    pub by_model: Vec<TokenTally>,
    /// The rows `by_model` folded into `other`, most used first; empty when nothing was folded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rest_models: Vec<TokenTally>,
    /// One row per seat, the same rows and cap as `by_model`; calls with no seat are keyed `unassigned`.
    #[serde(default)]
    pub by_seat: Vec<TokenTally>,
    /// The rows `by_seat` folded into `other`, most used first; empty when nothing was folded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rest_seats: Vec<TokenTally>,
    /// One row per lane, the same rows and cap as `by_model`; calls outside a lane are keyed `root`.
    #[serde(default)]
    pub by_lane: Vec<TokenTally>,
}

/// Token usage over `panel.usageWindowDays`, read from the metrics index (the rows `frank usage`
/// reads). Absent means the `panel.usageTokens` setting is off, `panel.usageWindowDays` is 0, or no call
/// falls in the window or in any of `TOKEN_RANGES`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    /// The window length in days, from `panel.usageWindowDays`.
    pub window_days: u32,
    /// Width of one `series` bucket in milliseconds: one hour for a window of two days or less, else one day.
    pub bucket_ms: u64,
    /// Every call in the window, failed calls included.
    pub totals: TokenTally,
    /// Oldest bucket first, read from the metrics index.
    pub series: Vec<TokenBucket>,
    /// One row per model read from the metrics index, keyed by the model served or requested.
    pub by_model: Vec<TokenTally>,
    /// One row per seat read from the metrics index; calls with no seat are keyed `unassigned`.
    pub by_seat: Vec<TokenTally>,
    /// One row per lane read from the metrics index, most calls first; calls outside a lane are keyed
    /// `root`, and lanes past `row_cap` are summed into one row keyed `other`.
    #[serde(default)]
    pub by_lane: Vec<TokenTally>,
    /// The `panel.usageTokenRows` cap the rows were read with; 0 keeps every row.
    #[serde(default)]
    pub row_cap: u32,
    /// One entry per `TOKEN_RANGES` range (the Usage tab's graphs); empty when the feed does not read them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<TokenRange>,
}

impl TokenUsage {
    /// The `series` buckets with at least one call, oldest first, keeping the newest `row_cap` of them.
    /// Empty unless `bucket_ms` is one hour.
    pub fn hour_rows(&self) -> Vec<TokenBucket> {
        if self.bucket_ms != HOUR_MS {
            return Vec::new();
        }
        let rows: Vec<TokenBucket> = self
            .series
            .iter()
            .filter(|b| b.calls > 0)
            .cloned()
            .collect();
        keep_newest(rows, self.row_cap)
    }

    /// The `series` buckets with at least one call per UTC day, oldest first, keeping the newest
    /// `row_cap` of them. An hour series folds into its days first; a day series is used as it is.
    /// Empty when `bucket_ms` is neither one hour nor one day.
    pub fn day_rows(&self) -> Vec<TokenBucket> {
        let days: Vec<TokenBucket> = match self.bucket_ms {
            DAY_MS => self.series.clone(),
            HOUR_MS => {
                let mut by_day: BTreeMap<u64, TokenBucket> = BTreeMap::new();
                for bucket in &self.series {
                    let index = bucket.at_ms / DAY_MS;
                    let day = by_day.entry(index).or_insert_with(|| TokenBucket {
                        at_ms: index * DAY_MS,
                        ..TokenBucket::default()
                    });
                    day.calls = day.calls.saturating_add(bucket.calls);
                    day.input = day.input.saturating_add(bucket.input);
                    day.output = day.output.saturating_add(bucket.output);
                    day.cache_read = day.cache_read.saturating_add(bucket.cache_read);
                    day.cache_write = day.cache_write.saturating_add(bucket.cache_write);
                    day.reasoning = day.reasoning.saturating_add(bucket.reasoning);
                    day.cost_nano_usd = match (day.cost_nano_usd, bucket.cost_nano_usd) {
                        (Some(sum), Some(cost)) => Some(sum.saturating_add(cost)),
                        (sum, None) => sum,
                        (None, cost) => cost,
                    };
                    day.ok_calls = match (day.ok_calls, bucket.ok_calls) {
                        (Some(sum), Some(ok)) => Some(sum.saturating_add(ok)),
                        (sum, None) => sum,
                        (None, ok) => ok,
                    };
                    for model in &bucket.by_model {
                        match day.by_model.iter_mut().find(|row| row.model == model.model) {
                            Some(row) => {
                                row.tokens = row.tokens.saturating_add(model.tokens);
                                row.calls = row.calls.saturating_add(model.calls);
                                row.cost_nano_usd = match (row.cost_nano_usd, model.cost_nano_usd) {
                                    (Some(sum), Some(cost)) => Some(sum.saturating_add(cost)),
                                    (sum, None) => sum,
                                    (None, cost) => cost,
                                };
                            }
                            None => day.by_model.push(model.clone()),
                        }
                    }
                }
                by_day.into_values().collect()
            }
            _ => return Vec::new(),
        };
        let rows: Vec<TokenBucket> = days.into_iter().filter(|b| b.calls > 0).collect();
        keep_newest(rows, self.row_cap)
    }
}

/// The UTC label of a token row's start: `MM-DD HH:00` for an hour, `MM-DD` for a day. Both panel
/// painters draw these, so the labels have one owner.
pub fn hour_label(at_ms: u64) -> String {
    utc_label(at_ms, "%m-%d %H:00")
}

/// See [`hour_label`].
pub fn day_label(at_ms: u64) -> String {
    utc_label(at_ms, "%m-%d")
}

/// See [`hour_label`]: `MM-DD HH:MM` for a five-minute bucket.
pub fn minute_label(at_ms: u64) -> String {
    utc_label(at_ms, "%m-%d %H:%M")
}

fn utc_label(at_ms: u64, format: &str) -> String {
    let time: Option<chrono::DateTime<chrono::Utc>> = i64::try_from(at_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis);
    time.map_or_else(|| "-".to_owned(), |time| time.format(format).to_string())
}

/// The newest `cap` rows of `rows`, which are oldest first; `cap` of 0 keeps every row.
fn keep_newest(mut rows: Vec<TokenBucket>, cap: u32) -> Vec<TokenBucket> {
    let cap = cap as usize;
    if cap > 0 && rows.len() > cap {
        rows.drain(..rows.len() - cap);
    }
    rows
}

/// One keyed row of token usage, read from the metrics index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenTally {
    /// The model, seat or lane this row sums; for `totals` it is empty.
    pub key: String,
    pub calls: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    /// The cost in nano-dollars from the metrics index; absent when no call in the row has a price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
    /// Calls that ended without an error or an abort; absent when the metrics index does not count them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok_calls: Option<u64>,
    /// Paid-kind cost in nano-dollars: money the user pays per use; absent when the row did not read the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_cost_nano_usd: Option<i64>,
    /// Account-kind calls at list price in nano-dollars; never added to `paid_cost_nano_usd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_cost_nano_usd: Option<i64>,
    /// Input + output + cache tokens of the account-kind calls; absent when the row did not read the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_tokens: Option<u64>,
    /// The account use text (`cost_split::account_use_summary`); absent when the row did not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_use: Option<String>,
}

/// One time bucket of token usage, read from the metrics index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenBucket {
    /// Bucket start in epoch milliseconds.
    pub at_ms: u64,
    pub calls: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    /// The bucket's summed cost in nano-dollars; None when no call in the bucket has a known cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
    /// Calls that ended without an error or an abort; absent when the metrics index does not count them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok_calls: Option<u64>,
    /// The bucket's calls split by model, in the order the models first appear; absent when not read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model: Vec<TokenBucketModel>,
}

/// One model's share of a token bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenBucketModel {
    pub model: String,
    pub tokens: u64,
    pub calls: u64,
    /// The model's summed cost in nano-dollars; absent when no call of it has a known cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// The span `decode_tps` was measured over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFill {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_threads: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<DiskInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<GpuInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskInfo {
    pub mount: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_bytes_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_bytes_per_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub util_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_c: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_limit_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcie_gen: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcie_width: Option<u32>,
}

/// One catalog row as the Providers tab lists it: the model, the wire it speaks, the url it calls
/// and where its credential comes from. The credential itself never reaches the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    /// The row's `provider`.
    pub provider: String,
    /// The row's model id. `provider` and `id` together are the selector `/model` takes.
    pub id: String,
    /// The row's `api`.
    pub api: String,
    /// The row's `baseUrl`, redacted by [`redact_url`].
    pub base_url: String,
    pub credential: CredentialInfo,
    /// True on the row whose model the session uses, so its provider is the home provider.
    pub home: bool,
    /// True when the row's provider is listed in `disabledProviders`, so routing skips it.
    #[serde(default)]
    pub off: bool,
    /// The labels of every account configured for the row's provider; absent when it has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
}

/// Where a row's key comes from, and whether reading it worked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum CredentialInfo {
    /// A `credentialCommand` that ran and printed a key.
    Command,
    /// A `credentialCommand` that reads an environment variable, such as `printenv NAME`.
    Env,
    /// A login file, or a `claudeCodeOauth` command that printed a login.
    Login,
    /// No credential source: the row names no accounts and has no command, or its accounts are
    /// not in `accounts.toml`.
    Unset,
    /// A credential command that ended non-zero. `exitCode` is absent when a signal ended it.
    Failing {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
}

impl CredentialInfo {
    /// The word the Providers tab prints for this source, such as `command` or `failing 2`.
    pub fn text(&self) -> String {
        match self {
            Self::Command => "command".to_owned(),
            Self::Env => "env".to_owned(),
            Self::Login => "login".to_owned(),
            Self::Unset => "unset".to_owned(),
            Self::Failing { exit_code } => match exit_code {
                Some(code) => format!("failing {code}"),
                None => "failing".to_owned(),
            },
        }
    }
}

/// One machine the Devices tab draws: this machine first, then each `[machines.<name>]` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    /// The key the feed names the machine by: `local` for this machine, else its `[machines.<name>]` ssh destination.
    pub id: String,
    /// The label the tab draws. This machine's name, or the ssh destination of a remote host.
    pub name: String,
    pub transport: DeviceTransport,
    /// Whether the machine answered its last poll. A machine that did not answer draws `unreachable`.
    pub reachable: bool,
    /// The ssh error the last poll ended with. Absent when the machine answered or is this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When the machine last answered, in milliseconds since the Unix epoch. Absent until it has answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_ms: Option<u64>,
    /// How long the last poll took, in milliseconds. Absent for this machine and before a poll finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// The machine's samples. Absent until the first poll that answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostInfo>,
    /// Lanes running on this machine: its `local` lanes, or the lanes this daemon placed on a remote. Absent when the machine has no report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<usize>,
    /// The `[machines.<name>]` key this ssh device is configured as; absent for this machine and for an ssh host no row names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_key: Option<String>,
    /// The lane slots the machine runs, so `lanes` reads as `lanes / lane_slots_total`; absent when the feed does not report the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_slots_total: Option<u32>,
    /// A short line under the machine's name, such as its chip and core count; absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
}

impl DeviceInfo {
    /// Whether the machine has left at `now` (unix ms): its last poll failed and it last answered more than
    /// `grace_ms` ago. This machine never has, nor has one that has not answered yet.
    pub fn gone(&self, now: u64, grace_ms: u64) -> bool {
        self.transport != DeviceTransport::Local
            && !self.reachable
            && self
                .last_success_ms
                .is_some_and(|at| now.saturating_sub(at) > grace_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceTransport {
    Local,
    Ssh,
}

/// One machine's meter values. Every number is absent when the machine does not report it, never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    /// Whole-machine CPU use, from 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    /// Linux CPU pressure (`some avg10`): percent of the last 10 s in which a runnable task waited for a CPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pressure: Option<f64>,
    /// CPU use of each logical CPU, from 0 to 100, in CPU order. Empty until a second sample gives a rate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_per_core: Vec<f64>,
    /// Whole-machine CPU use over the last two minutes, oldest first, one sample per poll. Kept by the daemon. Empty until
    /// the second poll.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_history: Vec<f64>,
    /// Logical CPU cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<u32>,
    /// The one-minute load average.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_one: Option<f64>,
    /// The five-minute load average.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_five: Option<f64>,
    /// The fifteen-minute load average.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_fifteen: Option<f64>,
    /// Memory in use, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_used_bytes: Option<u64>,
    /// Total memory, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_total_bytes: Option<u64>,
    /// Swap in use, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_used_bytes: Option<u64>,
    /// Total swap, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_total_bytes: Option<u64>,
    /// Page cache, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_bytes: Option<u64>,
    /// The mount the disk meter reads, such as `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_mount: Option<String>,
    /// Used bytes on the disk meter's mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_used_bytes: Option<u64>,
    /// Total bytes on the disk meter's mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_total_bytes: Option<u64>,
    /// Free bytes on the disk meter's mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free_bytes: Option<u64>,
    /// Network receive rate, in bytes per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_rx_bytes_per_sec: Option<f64>,
    /// Network transmit rate, in bytes per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_tx_bytes_per_sec: Option<f64>,
    /// The last network receive rates, in bytes per second, oldest first, at most 16. Kept by the daemon, not measured by the machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_rx_history: Vec<f64>,
    /// The machine's GPUs. Absent or empty when it has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<GpuInfo>,
    /// The most CPU-hungry process. Absent when the machine reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<ProcessInfo>,
    /// The most CPU-hungry processes, busiest first, at most three. Empty when the machine reports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_processes: Vec<ProcessInfo>,
    /// Running processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<u32>,
    /// Models the machine serves locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_models: Option<u32>,
    /// Agents running on the machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<u32>,
    /// Gate slots held, from the machine's lock directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_slots_used: Option<u32>,
    /// Gate slots the machine offers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_slots_total: Option<u32>,
}

/// The process the machine's top meter names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    /// CPU use of the process, from 0 to 100 per core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    /// True when `cpu_percent` is the process's lifetime average (no earlier poll saw it), not its share over the poll window.
    #[serde(default)]
    pub cpu_lifetime: bool,
    /// Resident memory of the process, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_bytes: Option<u64>,
}

/// One holder in the build slot queue: a lane or session that waits for a build slot or holds one. A ticket
/// that waits carries `waited_secs`, one that holds a slot carries `held_secs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildTicket {
    /// The lane or session the ticket belongs to: its display name, else its id.
    pub holder: String,
    /// The agent the build belongs to: its display name, else its label, else its id, resolved from the build's cwd lane
    /// or else its holder. Absent when no lane matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The command the build runs, from the slot's `cmd` record, which keeps only the command's first two words,
    /// such as `cargo check`. Empty when the record names none; a waiting ticket names none.
    pub command: String,
    /// The machine the build runs on, `local` for this machine. Absent when the holder names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Seconds the ticket has waited for a slot. Absent once the ticket holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited_secs: Option<u64>,
    /// Seconds the ticket has held its slot. Absent while it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_secs: Option<u64>,
    /// Plain words why a waiting ticket waits, such as `gate-host is short of memory`. Absent for a held ticket and
    /// for one whose claim named no reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// True for a gate coordinator (class coord): its command runs on this machine, and `machine` is the machine its
    /// compile runs on, absent when none runs yet. Its slot is not a local build.
    #[serde(default)]
    pub coord: bool,
}

/// One lane landing now, as the Home QUEUE section lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandHead {
    /// The landing lane's id.
    pub lane: String,
    /// The label of the lane being landed, or of the landing lane when its command names no lane branch.
    /// Absent when neither is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The id of the lane being landed, or of the landing lane when its command names no lane branch.
    /// Absent when the command names several lanes, or the daemon is older.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_lane: Option<String>,
    /// The sha on the `READY` line of the landed lane's report, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// The word of the landing lane's activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// The plan window a usage endpoint reports: the five-hour session window, the weekly window or another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanWindow {
    FiveHour,
    Weekly,
    /// Any window that is neither five-hour nor weekly, such as a provider's rolling or monthly window, or a weekly window under another label.
    Other,
}

/// One plan window's use for one provider account: the share of the window spent and when it resets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanLimit {
    pub window: PlanWindow,
    pub provider: String,
    /// The account label the window belongs to, unmasked. A reader masks it for display. Absent when the provider has one account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The share of the window spent, from 0 to 100.
    pub used_percent: f64,
    /// When the window resets, in milliseconds since the Unix epoch. Absent when the endpoint does not name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<u64>,
    /// Why the account's last finished request failed, such as `402 limit`. Absent when it succeeded or is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// A provider account whose newest finished request failed with a spent limit, a rate limit or a
/// refused login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestFailure {
    pub provider: String,
    /// The account label, unmasked. Absent when the request was sent with no account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The status and reason, such as `429 rate limited`.
    pub reason: String,
}

/// A provider's newest balance reading, as the Usage tab draws the amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderBalance {
    pub provider: String,
    /// The amount left, such as `$41.20`.
    pub remaining: String,
}

/// One live ask of a registered root chat: the text the user typed, where it stands, and how many
/// times the user asked for it. Closed asks are left out of the document. The list carries the live
/// asks of every loaded root chat, so an ask of one chat stays in sight while another one is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskRowView {
    pub id: String,
    /// The ask's text, one line.
    pub text: String,
    /// `open`, `waiting` or `paused`.
    pub phase: String,
    /// How many times the user asked for it.
    pub times_asked: u32,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// The one line the ask left when it paused, absent while it runs or waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The root chat the ask belongs to: its root label, or the chat's own name; absent when no
    /// chat is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
}

/// One named phase of the todo list, with its items in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoPhaseView {
    pub phase: String,
    pub items: Vec<TodoItemView>,
}

/// One todo item and its state. `blocker` is set only when the item is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItemView {
    pub text: String,
    pub status: TodoItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoItemStatus {
    Pending,
    InProgress,
    Completed,
    Abandoned,
    Blocked,
}

/// One background job. `runtime_ms` and `exit_code` are absent until known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobInfo {
    pub id: String,
    pub command: String,
    pub state: JobState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Exited,
    TimedOut,
    Cancelled,
}

/// One `task` child. `model` is absent when the child reported none; `duration_ms` is the time
/// the child has run so far, absent before its first refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentInfo {
    pub id: String,
    pub seat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: SubagentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// One settings key as the panel lists it. A credential key's `value` is `set` or `unset`, never
/// the credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingView {
    pub id: String,
    /// The key's table: the first segment of its dotted id, `general` for a bare key.
    pub table: String,
    /// The registry category's label, such as `Appearance & motion`.
    #[serde(default)]
    pub category: String,
    /// Where a write to this key lands: empty for an ordinary row, `global`, or `profile:<name>`
    /// for the two toggle rows.
    #[serde(default)]
    pub write_to: String,
    pub value: String,
    pub default: String,
    pub source: SettingSource,
    /// `true` when `value` is masked: the key holds a credential.
    pub credential: bool,
    /// The key's one-line description; absent when the registry has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// When a changed value takes effect, such as `next lane`; absent when it applies at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies: Option<String>,
}

/// The layer a settings key's value came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingSource {
    Builtin,
    App,
    Global,
    Project,
    /// A profile's `[settings]`, named by the profile in the chain that set the key.
    Profile(String),
    /// The `--config` overlay file, which lays over every layer for one run.
    Overlay,
}

impl SettingSource {
    /// The layer's name as the document writes it: `profile:<name>` for a profile.
    pub fn label(&self) -> Cow<'static, str> {
        match self {
            Self::Builtin => Cow::Borrowed("builtin"),
            Self::App => Cow::Borrowed("app"),
            Self::Global => Cow::Borrowed("global"),
            Self::Project => Cow::Borrowed("project"),
            Self::Profile(name) => Cow::Owned(format!("profile:{name}")),
            Self::Overlay => Cow::Borrowed("overlay"),
        }
    }
}

/// The decision inbox as the HUD strip and the Inbox tab show it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxView {
    /// Open items, all of them (the strip shows the first few).
    pub open: usize,
    /// Open items marked urgent.
    pub urgent: usize,
    /// Open items, urgent first, then soonest deadline first.
    pub items: Vec<InboxLine>,
    /// Answered, defaulted and dismissed items the store keeps. Absent when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled: Vec<InboxLine>,
    /// Root-chat assistant replies, newest first. Absent when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<ReplyLine>,
    /// The ids of the mail messages left out of the `mail` section because an item tells their report. Absent
    /// when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub told_mail: Vec<String>,
}

/// One open inbox item as the HUD and the Inbox tab show it.
/// The fields after `decide_by_ms` are serde-defaulted because a minor-29 daemon's rows omit them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxLine {
    pub id: String,
    /// `decision`, `question`, `demo`, `report` or `setting`.
    pub kind: String,
    pub title: String,
    pub urgent: bool,
    /// Option labels in order; the digit keys pick by position.
    pub options: Vec<String>,
    /// Each option's note, in `options` order; `None` for an option with no note. Empty when there are no options.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub option_notes: Vec<Option<String>>,
    /// The option taken at the deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_option: Option<String>,
    /// Whether the question takes several options.
    #[serde(default)]
    pub multi: bool,
    /// Deadline, unix milliseconds.
    pub decide_by_ms: u64,
    /// Who posted the item: the root, a session or a lane.
    #[serde(default)]
    pub from_kind: InboxFrom,
    /// The posting session or lane's id; absent for the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_id: Option<String>,
    /// The posting lane's label, the name its spawn gave it; absent for a session, the root or an unlabelled lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_label: Option<String>,
    /// The project the item belongs to; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// When the item was posted, unix milliseconds.
    #[serde(default)]
    pub created_ms: u64,
    /// The item's body, cut to `msg.pointerExcerptChars` characters.
    #[serde(default)]
    pub body: String,
    /// The item's picture path, when it carries an image attachment; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// The picture's caption; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_caption: Option<String>,
    /// Replies posted on the item so far.
    #[serde(default)]
    pub replies: usize,
    /// Where the item stands: open, answered, defaulted or dismissed.
    #[serde(default)]
    pub state: InboxLineState,
    /// The option or text the user answered with; absent until answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// When the item was answered, unix milliseconds; absent until answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at_ms: Option<u64>,
    /// Who closed the item with its answer, such as a chat session or the portal device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by: Option<String>,
    /// Why an answer was recorded but could not be delivered to the chat that asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered: Option<String>,
    /// Whether the chat has shown the item to the user; only the chat sets it, so absent in the daemon document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    /// The unit's review, verifier verdict, gate result and failure, on an item that reports a lane; `body` is then
    /// the lane's own report. Absent on any other item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Box<UnitReport>>,
    /// Whether a person must act on the item: any item that is not a lane report, or a report whose BLOCKED reason
    /// only a person clears (see `person_blocked`). Such an item is in the Needs you folder; every other is not.
    #[serde(default)]
    pub person: bool,
}

/// What the daemon's records say about one unit, keyed by the unit's lane. A part with no record is absent. The
/// texts are excerpts in the panel document and whole in the answer to a `Show` call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitReport {
    /// How the lane ended: `READY`, `ROUTINE` or `BLOCKED` as its report opens, else `COMPLETED`, `FAILED`,
    /// `OUT OF BUDGET` or `CANCELLED`. Absent once the daemon no longer lists the lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The commit the unit reported, else the last one its branch was seen at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Why the lane ended without finishing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The reviewers' verdicts, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<UnitVerdict>,
    /// The verifiers' verdicts, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verifiers: Vec<UnitVerdict>,
    /// The newest gate run on `head`: `PASS`, `FAIL` or `UNFINISHED`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<UnitResult>,
    /// `landed`, or `stopped` when the landing was refused or is unconfirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<UnitResult>,
}

/// What is wrong with a unit in the few words a list row has room for; see [`UnitReport::trouble`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitTrouble {
    /// The failing parts, then the missing ones, such as `review FAIL · verifier, gate missing`.
    pub text: String,
    /// Whether a part failed, and not only is missing.
    pub failed: bool,
}

/// One reviewer's or verifier's verdict on a unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitVerdict {
    /// The lane that gave it.
    pub lane: String,
    /// The verdict word, such as `PASS` or `FAIL`; absent when the lane settled without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word: Option<String>,
    /// The commit the lane named as the one it judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The lane's report, findings included.
    #[serde(default)]
    pub text: String,
}

/// One result word and what is behind it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitResult {
    pub word: String,
    #[serde(default)]
    pub text: String,
}

impl UnitReport {
    /// The outcome in one line, such as `READY 1d1c6ce47 · review FAIL · verifier PASS · gate PASS`. Several
    /// verdicts of one kind are listed newest first.
    pub fn outcome_line(&self) -> String {
        let mut parts = Vec::new();
        match (&self.outcome, &self.head) {
            (Some(outcome), Some(head)) => parts.push(format!("{outcome} {}", short_head(head))),
            (Some(outcome), None) => parts.push(outcome.clone()),
            (None, _) => {}
        }
        for (name, verdicts) in [("review", &self.reviews), ("verifier", &self.verifiers)] {
            if !verdicts.is_empty() {
                let words: Vec<&str> = verdicts.iter().map(UnitVerdict::word_or_none).collect();
                parts.push(format!("{name} {}", words.join(", ")));
            }
        }
        for (name, result) in [("gate", &self.gate), ("landing", &self.landing)] {
            if let Some(result) = result {
                parts.push(format!("{name} {}", result.word));
            }
        }
        parts.join(" · ")
    }

    /// The rejecting review and verdict, the red gate and the parts with no result, for a list row; `None` when all
    /// is well. Only a unit that finished (`READY` or `COMPLETED`) misses a part: any other outcome ended without the
    /// need for one. A landed unit misses no gate. A refused landing is not named, since its item's title says it.
    pub fn trouble(&self) -> Option<UnitTrouble> {
        let judges = [("review", &self.reviews), ("verifier", &self.verifiers)];
        let mut parts: Vec<String> = judges
            .iter()
            .filter_map(|(name, verdicts)| {
                let word = verdicts.iter().find_map(UnitVerdict::rejection)?;
                Some(format!("{name} {word}"))
            })
            .collect();
        let gate = self.gate.as_ref().map(|gate| gate.word.as_str());
        if gate == Some("FAIL") {
            parts.push("gate FAIL".to_owned());
        }
        let failed = !parts.is_empty();
        if matches!(self.outcome.as_deref(), Some("READY" | "COMPLETED")) {
            let mut missing: Vec<&str> = judges
                .iter()
                .filter(|(_, verdicts)| verdicts.iter().all(|verdict| verdict.word.is_none()))
                .map(|(name, _)| *name)
                .collect();
            let landed = self.landing.as_ref().is_some_and(|landing| landing.word == "landed");
            if !landed && matches!(gate, None | Some("UNFINISHED")) {
                missing.push("gate");
            }
            if !missing.is_empty() {
                parts.push(format!("{} missing", missing.join(", ")));
            }
        }
        (!parts.is_empty()).then(|| UnitTrouble { text: parts.join(" · "), failed })
    }

    /// The parts nobody recorded, as `missing: review, gate result`; `None` when every part is there. `report`
    /// is the lane's own report.
    pub fn missing_line(&self, report: &str) -> Option<String> {
        let missing: Vec<&str> = [
            (report.trim().is_empty(), "report"),
            (self.reviews.is_empty(), "review"),
            (self.verifiers.is_empty(), "verifier verdict"),
            (self.gate.is_none(), "gate result"),
        ]
        .into_iter()
        .filter_map(|(absent, name)| absent.then_some(name))
        .collect();
        (!missing.is_empty()).then(|| format!("missing: {}", missing.join(", ")))
    }

    /// The whole story as text: the outcome line, the missing parts, then a section for each part there is,
    /// with the lane's own `report` last.
    pub fn story(&self, report: &str) -> String {
        let mut story = self.outcome_line();
        if let Some(missing) = self.missing_line(report) {
            if !story.is_empty() {
                story.push('\n');
            }
            story.push_str(&missing);
        }
        let mut section = |heading: &str, text: &str| {
            story.push_str("\n\n");
            story.push_str(heading);
            let text = text.trim();
            if !text.is_empty() {
                story.push('\n');
                story.push_str(text);
            }
        };
        if let Some(failure) = &self.failure {
            section("FAILURE", failure);
        }
        for (name, verdicts) in [("REVIEW", &self.reviews), ("VERIFIER", &self.verifiers)] {
            for verdict in verdicts {
                let mut heading = format!("{name} {} · {}", verdict.word_or_none(), verdict.lane);
                if let Some(head) = &verdict.head {
                    heading.push_str(" · on ");
                    heading.push_str(short_head(head));
                }
                section(&heading, &verdict.text);
            }
        }
        for (name, result) in [("GATE", &self.gate), ("LANDING", &self.landing)] {
            if let Some(result) = result {
                section(&format!("{name} {}", result.word), &result.text);
            }
        }
        if !report.trim().is_empty() {
            section("REPORT", report);
        }
        story
    }
}

impl UnitVerdict {
    fn word_or_none(&self) -> &str {
        self.word.as_deref().unwrap_or("no verdict")
    }

    /// The verdict word when it rejects the unit.
    fn rejection(&self) -> Option<&str> {
        self.word.as_deref().filter(|word| matches!(*word, "FAIL" | "FINDINGS" | "INCORRECT" | "BLOCKED"))
    }
}

/// The first nine characters of a commit id.
fn short_head(head: &str) -> &str {
    head.get(..9).unwrap_or(head)
}

impl InboxLine {
    /// An open item the user can answer. A report never is; a question takes free text; any other kind
    /// (decision, setting, demo) needs options.
    pub fn answerable(&self) -> bool {
        self.kind != "report" && (!self.options.is_empty() || self.kind == "question")
    }
}

/// Whether a lane's BLOCKED `report` waits for a person: the first line that starts with `BLOCKED` (leading `*` and
/// spaces ignored, a `Playbook:` line may come before it) has a reason, after the word and any `:`, `*` or spaces,
/// that starts with `human-decision`, `destructive-git` or `credential`, in any case.
pub fn person_blocked(report: &str) -> bool {
    let Some(reason) = report
        .lines()
        .find_map(|line| line.trim_start_matches(['*', ' ']).strip_prefix("BLOCKED"))
    else {
        return false;
    };
    let reason = reason.trim_start_matches([':', '*', ' ']);
    ["human", "destructive-git", "credential"]
        .into_iter()
        .any(|word| reason.get(..word.len()).is_some_and(|head| head.eq_ignore_ascii_case(word)))
}

/// Who posted an inbox item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InboxFrom {
    #[default]
    Root,
    Session,
    Lane,
}

/// Where an inbox item stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InboxLineState {
    #[default]
    Open,
    Answered,
    Defaulted,
    Dismissed,
}

/// The mail section of the panel: hub messages sent to the root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailView {
    /// Newest first.
    pub items: Vec<MailLine>,
}

/// One mail message as the mail section shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailLine {
    pub id: String,
    /// The sender's hub name; absent when the sender is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The sender lane's label, the name its spawn gave it; absent when the sender is not a labelled lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_label: Option<String>,
    /// Whether the sender is a lane; a reply to such a message goes to the lane.
    pub from_lane: bool,
    /// The body's excerpt.
    pub text: String,
    /// When the message was sent, unix milliseconds.
    pub time_ms: u64,
    /// Whether the chat has shown the message to the user; only the chat sets it, so absent in the daemon document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
}

/// One session row of the Sessions tab and of a daemon document's `sessions`. `name` is absent when
/// the session has none. Fields the daemon cannot know for a row are absent, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRowView {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The session's first user message, flattened to one line; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_message: Option<String>,
    pub state: SessionPhase,
    pub last_event_ms: u64,
    /// Absent when the row's source does not count messages, as a daemon row does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_count: Option<u64>,
    /// The session's working directory.
    pub project: String,
    /// The repository folder `project` belongs to: the main checkout the daemon names for its cwd, the folder
    /// Agents groups a lane by. Absent when the row names none; the Sessions tab then groups by `project`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The session's total tokens; absent while the session is unloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<i64>,
    /// Agents and lanes whose parent is this session and that have not settled.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub children: u32,
    /// An `ask` question of this session waits for an answer; `state` is not changed by it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asking: bool,
    /// The short commit of the process that serves this session's turns: the daemon's, or that of
    /// the other process holding the transcript's write lease. Only the `Sessions` answer carries
    /// it, and it is absent when that process recorded none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Set only for a session the daemon holds as a registered root (`frank roots add`): the Agents
    /// tab names the row by the label. Absent for every other session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<RootView>,
}

/// A session the daemon holds as a registered root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootView {
    /// The name the root is registered under.
    pub label: String,
    /// The session file holding the transcript, as the daemon's machine names it; absent when the
    /// session saves nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// One waiting item. Its kind says what it waits for, and `text` is the whole display line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItemView {
    pub kind: QueueKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    /// A steering message waiting for the running turn.
    Steering,
    /// A follow-up message waiting for the turn to end.
    FollowUp,
    /// A turn waiting for a running slot in the daemon.
    DaemonTurn,
    /// A lane waiting on its group's admission semaphore.
    Lane,
    /// A build waiting for a build slot.
    BuildSlot,
}

/// What one background activity on this machine is: an update install, a landing, or a plain build
/// holding a `tools/build-slot.sh` slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// A `frank update` build or install.
    Update,
    /// A landing: its `land.lock` or its `gate-*` build slot.
    Gate,
    /// Any other holder of a build slot.
    Build,
}

/// One machine-wide background activity, for the chat footer's activity segment. `started_ms` is
/// epoch milliseconds on the daemon's machine; a remote chat shows its elapsed off by the clock
/// skew between the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityView {
    pub kind: ActivityKind,
    pub started_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub lock_started_ms: Option<u64>, // lock start when a lock shares the row; started_ms is the slot grant
    /// The build machine a remote claim runs on, when the slot's claim went to the build machine;
    /// the landing gate's clippy and test slots can go remote too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

/// The loaded extensions, the tabs they published and the skills on offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionsView {
    pub loaded: Vec<LoadedExtensionView>,
    pub skills: Vec<SkillView>,
    pub tabs: Vec<ExtensionTabView>,
    /// This host runs no chat, so the loaded extensions are unknown and `loaded` is empty.
    #[serde(default)]
    pub loaded_unknown: bool,
}

/// One configured rule, as the Config page's Rules section lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleView { pub name: String, pub description: String, pub always_apply: bool, pub source: String }

/// One connected extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedExtensionView {
    /// The harness that supplied it: `frank`, `mcp`, `ts`, `python`, `js`, `browser`.
    pub harness: String,
    pub name: String,
    /// What it declared: `2 tools`, `1 hook`, `1 command`, comma-joined.
    pub provides: String,
    /// `running` or `failed: <reason>`.
    pub state: String,
}

/// One skill on offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillView {
    pub name: String,
    /// `frank` for a skill the run loaded, else the harness name.
    pub source: String,
    pub description: String,
    /// The `SKILL.md`'s path, `~/`-shortened when under the home directory.
    pub path: String,
}

/// One panel tab an extension published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionTabView {
    /// `ext.<extension>.<declared id>`, the registry id.
    pub id: String,
    pub title: String,
    /// The rows the extension published, one per line.
    pub body: String,
}

/// One project as the feed resolved it: the canonical folder every reader keys it by, the folders that belong to it, the
/// name it shows and its colour index into `project::PROJECT_PALETTE`. `chat` is the registered chat that stands for the
/// project, absent when no chat is registered in it. `notes` is its notes folder, when it has one; `parked` is whether
/// its plan says it is parked, absent from an older daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    pub folder: String,
    pub folders: Vec<String>,
    pub name: String,
    pub colour: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
}

/// One agent lane, in the producer's own order. `depth` counts the parent chain above the lane, 0
/// for a lane with no parent. The chat lists the session's own lane first and each `task` child
/// under it at depth 1. The daemon lists its roster in admission order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneInfo {
    pub id: String,
    /// The name the spawn gave the lane, absent when none was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The one name every reader shows for the lane: its label, else its id. Absent when the daemon sent no name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The playbook the lane's brief named, without its `.md`; absent when the brief names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<String>,
    /// The lane this one hangs under; absent for a lane with no parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The lane this one revived. A revive makes a new lane that names the lane it replaced; the daemon sends the
    /// name only once the revive started (it ran, or left a transcript), and a peer's name carries its machine. The
    /// Agents tab draws the newest lane of a revive chain once, in place of the lanes it replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revived_from: Option<String>,
    /// Nesting depth: 0 is the session's own lane.
    pub depth: u16,
    pub seat: String, #[serde(default)] pub tier: LaneTier, // from its seat and parent at admission; an older producer's rows read as `worker`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The lane's effective thinking level after clamping, as `ThinkingLevel::name()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// The step a running lane is on. Absent on a lane that does not step, on one that is not running and on
    /// a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<LaneStep>,
    pub state: LaneState,
    /// The price in millionths of a US dollar, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micros: Option<u64>,
    /// The grand total the lane spent: input, output, cache reads and cache writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Prompt tokens the provider had not cached. Absent when the daemon did not meter the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// The reply's own tokens. Absent when the daemon did not meter the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Prompt tokens the provider served from its cache. Absent when the daemon did not meter the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// When the lane was admitted, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    /// When the lane settled, in milliseconds since the Unix epoch. Absent while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_ms: Option<u64>,
    /// Unix milliseconds of the lane's last activity: its last event (stream chunk, tool event or turn end),
    /// its open model request's last chunk or send. Absent when none is known (settled lane, no event since
    /// the daemon started, or a row an older daemon wrote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<u64>,
    /// Recent output tokens per second, rounded to nearest: output tokens the daemon counted over the last
    /// minute's finished replies, divided by the time they took, tool time included. Absent with no recent output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_sec: Option<u32>,
    /// The lane's last lifecycle word, such as `generating` or `completed`.
    pub action: String,
    /// The last tool call the lane started; absent until it starts one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<LaneTool>,
    /// What the lane is doing now, while it runs; absent once it settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<LaneActivity>,
    /// Why the lane waits, when the daemon knows it beyond `activity`: a provider slot it is queued for, or
    /// the stalled child its wait is blocked on. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_reason: Option<String>,
    /// True while the daemon reads the running lane as stalled, the flag `frank status` counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stalled: bool,
    /// The failure the lane settled with, one line, absent when it settled clean.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// True when the lane ended `failed` with an error line. The row's failure mark reads this one flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// True once the lane settled and its launcher has its result: a delivered line in the launcher's children
    /// ledger. False while the lane runs, for a lane no `task` call launched, and on an older daemon's row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered: bool,
    /// The report the lane submitted when it settled, absent until it has one. In the daemon's
    /// panel document a settled lane carries only a head (`panel.settledReportBytes`); the full
    /// text stays on the lane row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// True for a lane that ended `failed`, `cancelled` or `budget` and saved a session, so
    /// `frank lane revive` can continue it.
    #[serde(default)]
    pub revivable: bool,
    /// The lane's session file, once the lane has built its chat. Absent until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<std::path::PathBuf>,
    /// The assistant text of the lane's message in progress, absent between messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<String>,
    /// The last non-empty line of `streaming`, its last `msg.pointerExcerptChars` characters. Absent between messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_reply_tail: Option<String>,
    /// The end of `streaming`, its last `Subscribe.reply_chars` characters without trailing whitespace, in place
    /// of `streaming` for a subscriber that draws rows and did not ask for this lane's text. It can start inside a
    /// word, and the line that opened a code block stands in front when the cut left that block open. Absent
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_rows: Option<String>,
    /// The machine the lane runs on, as the lane list names it: `local` for this machine. Empty on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// The main checkout root of the lane's cwd; absent when the lane has no cwd.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The cwd of the session that owns the lane; absent when that session is not loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// The chat session that owns the lane: the chat whose task call spawned it or its live root chat. Absent on an operator-spawned lane with no owning chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The model request the lane has open, present only while `lanes.requestProgress` is on and a request is in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<AgentRequest>,
    /// The installed-behavior class of the request this lane belongs to, as `frank status`
    /// names it (`unfinished`, `unknown`, `regressed`, `restored`, `retained`, `new`).
    /// Absent when the archive has no grouped request for this lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The seat responsible for the request's next step, as the status derivation names it
    /// when it has one. `frank status --json` does not emit this field yet; the producer of
    /// this wire field must agree the shape with that derivation. Absent when the archive has
    /// no grouped request for this lane or the derivation names no owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The next step for the request, as the status derivation names it from its class and
    /// missing proof; same producer-agreement note as `owner`. Absent when the archive has no
    /// grouped request for this lane or the derivation names no next action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    /// Percent of one core the lane's live child processes use, rounded to a whole number. Absent
    /// while the lane is settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
    /// Resident memory of the lane's live child processes, in MiB. Absent when `cpu` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss: Option<u64>,
    /// The branch a write lane commits to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The full sha of the last commit the branch was seen at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// The id of a lane a `[machines]` peer runs that this daemon holds no row for: the peer's name, `/`, then
/// the lane id the peer gave it. `LaneInfo::is_peer` reads the same shape back.
pub fn peer_lane_id(machine: &str, lane: &str) -> String {
    format!("{machine}/{lane}")
}

impl LaneInfo {
    /// Whether a lane is still inside the panels' bound at `now` (unix ms): a running lane always is, a settled
    /// one for `SETTLED_LIST_MS` after it settled. The web Agents page lists by it, and `listed_lanes` starts from it.
    pub fn listed_at(&self, now: u64) -> bool {
        !self.state.is_settled()
            || self
                .settled_ms
                .is_some_and(|at| now.saturating_sub(at) < SETTLED_LIST_MS)
    }

    /// Whether this row is a peer's lane: its id is `peer_lane_id` of its host.
    pub fn is_peer(&self) -> bool {
        !self.host.is_empty()
            && self
                .id
                .strip_prefix(self.host.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// The side a lane that steps between two models stands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaneStep {
    /// The cheaper model its seat steps down to (`task.stepDown`).
    Down,
    /// The seat's own model.
    Up,
}

impl LaneStep {
    /// The mark the panel draws before the lane's model.
    pub fn mark(self) -> &'static str {
        match self {
            Self::Down => "↓",
            Self::Up => "↑",
        }
    }
}

/// What a running lane is doing right now: one value of the Agents tab's closed set. The daemon derives it
/// from the lane's open tool calls, its build-slot and queue records and its scheduled retry, so the chat's
/// HUD and column, `frank panel`, the web panel and `frank status --all` read the same value. A settled lane
/// carries none. `text` (its `word` and `detail`) is the one text every reader shows for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LaneActivity {
    /// A model request, or a tool call that is not a wait, is in flight; with `job`, the call in flight waits on
    /// a background job. The job wait rides on this kind, not one of its own: an unknown `kind` fails the whole
    /// document in an older reader, which instead ignores `job` and reads `working`.
    Working {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<JobWait>,
    },
    /// The lane's `task` wait is open on these children, by the keys its call names.
    WaitingChildren { children: Vec<String> },
    /// The lane's build waits for a build slot; `ahead` live tickets sort before its own. `gate` marks a check
    /// run's wait for the slot, and `reason` names why the wait stands, when a reason is known.
    QueuedBuildSlot {
        ahead: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gate: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The lane's build holds a build slot. `machine` is the build machine when it runs remote.
    Building {
        step: BuildStep,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        since_ms: u64,
    },
    /// The lane's gate holds a build slot for one of its steps.
    Gating { step: BuildStep, since_ms: u64 },
    /// The lane's landing runs `tools/land-branch.sh`: it holds the land lock or waits for it.
    Landing,
    /// A transient provider failure waits out its retry delay: `attempt` of `max_attempts`, after `delay_ms`.
    WaitingProvider {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error: String,
    },
    /// The lane's `ask` question waits for the user's answer.
    WaitingUser,
}

impl LaneActivity {
    /// The short word every reader shows for this state. `reason` is the lane row's `wait_reason`: a plain
    /// working lane that has one reads `waiting`. A job wait reads the class of its job.
    pub fn word(&self, reason: Option<&str>) -> &str {
        match self {
            Self::Working { job: Some(job) } => job.what.as_deref().unwrap_or("job"),
            Self::Working { job: None } if reason.is_some() => "waiting",
            Self::Working { job: None } => "working",
            Self::WaitingChildren { children } if children.len() == 1 => "helper",
            Self::WaitingChildren { .. } => "helpers",
            Self::QueuedBuildSlot { gate: true, .. } => "gate q",
            Self::QueuedBuildSlot { gate: false, .. } => "queued",
            Self::Building { step, .. } => step.word(),
            Self::Gating { .. } => "gating",
            Self::Landing => "landing",
            Self::WaitingProvider { .. } => "provider",
            Self::WaitingUser => "asks you",
        }
    }

    /// The detail after the word, or none. A hold or a check run carries its seconds, counted to `now_ms`; a job
    /// wait carries its job id only, since the wait does not tick. `reason` is the lane row's `wait_reason`: the whole
    /// detail of a plain working lane, less a leading `waiting `, which its word already says; the last part for a
    /// wait on helpers or on the provider, and for a queued build that names no reason of its own.
    pub fn detail(&self, reason: Option<&str>, now_ms: u64) -> Option<String> {
        match self {
            Self::Working { job: Some(job) } => job.id.clone(),
            Self::Working { job: None } => {
                reason.map(|reason| reason.strip_prefix("waiting ").unwrap_or(reason).to_owned())
            }
            Self::WaitingChildren { children } if children.is_empty() => reason.map(str::to_owned),
            Self::WaitingChildren { children } => Some(with_part(children.join(", "), reason)),
            Self::QueuedBuildSlot {
                ahead, reason: own, ..
            } => {
                let detail = own.as_deref().or(reason);
                match (*ahead, detail) {
                    (ahead, Some(detail)) if ahead > 0 => {
                        Some(with_part(format!("{ahead} ahead"), Some(detail)))
                    }
                    (ahead, None) if ahead > 0 => Some(format!("{ahead} ahead")),
                    (_, Some(detail)) => Some(detail.to_owned()),
                    (_, None) => Some("next".to_owned()),
                }
            },
            Self::Building {
                machine, since_ms, ..
            } => Some(format!(
                "{} · {}s",
                machine.as_deref().unwrap_or("here"),
                age_secs(*since_ms, now_ms)
            )),
            Self::Gating { step, since_ms } => Some(format!(
                "{} · {}s",
                step.word(),
                age_secs(*since_ms, now_ms)
            )),
            Self::WaitingProvider {
                attempt,
                max_attempts,
                error,
                ..
            } => {
                let retry = format!("retry {attempt}/{max_attempts}");
                let first = error
                    .lines()
                    .next()
                    .map(str::trim)
                    .filter(|line| !line.is_empty());
                Some(with_part(with_part(retry, first), reason))
            }
            Self::Landing | Self::WaitingUser => None,
        }
    }

    /// The word and its detail on one line: `word`, or `word · detail` when there is a detail.
    pub fn text(&self, reason: Option<&str>, now_ms: u64) -> String {
        let word = self.word(reason);
        match self.detail(reason, now_ms) {
            Some(detail) => format!("{word} · {detail}"),
            None => word.to_owned(),
        }
    }

    /// Whether a lane doing this counts as waiting, given its row's `wait_reason`: it waits for a build slot, its
    /// landing, the provider, the user or a background job, or it works and names a reason. A lane that waits only
    /// on its own children does not, since they are counted themselves.
    pub fn waits(&self, reason: Option<&str>) -> bool {
        match self {
            Self::QueuedBuildSlot { .. }
            | Self::Landing
            | Self::WaitingProvider { .. }
            | Self::WaitingUser
            | Self::Working { job: Some(_) } => true,
            Self::Working { job: None } => reason.is_some(),
            Self::WaitingChildren { .. } | Self::Building { .. } | Self::Gating { .. } => false,
        }
    }
}

/// `detail`, then ` · ` and `part` where there is one.
fn with_part(detail: String, part: Option<&str>) -> String {
    match part {
        Some(part) => format!("{detail} · {part}"),
        None => detail,
    }
}

/// Whole seconds from `since_ms` to `now_ms`, never negative.
fn age_secs(since_ms: u64, now_ms: u64) -> u64 {
    now_ms.saturating_sub(since_ms) / 1000
}

/// A background job a lane's open `jobs` or `wait` call waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobWait {
    /// The job id the call names; absent when it names none and waits on the newest job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// When the call started, in milliseconds since the Unix epoch.
    pub since_ms: u64,
    /// The class of the job's command, the word a reader shows for the wait: `test run`, `build`, `compile`,
    /// `lint`, `checks`, `landing`, `copy`, `sleeping`, `bench`, `soak`, `probe`, `frank`,
    /// `message`, or `job` for any other command. Absent reads as `job`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what: Option<String>,
}

/// The command class of a build a lane runs: `cargo build`, `cargo check`, `cargo clippy`, `cargo test`
/// (and `nextest`), or any other command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BuildStep {
    Build,
    Check,
    Clippy,
    Test,
    Other,
}

impl BuildStep {
    /// The word for a build of this class.
    pub fn word(self) -> &'static str {
        match self {
            Self::Build | Self::Other => "building",
            Self::Check => "checking",
            Self::Clippy => "clippy",
            Self::Test => "testing",
        }
    }
}

/// The model request a lane has open: how long it has waited, and the bytes sent and received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRequest {
    pub waiting_ms: u64,
    pub bytes_out: u64,
    pub bytes_in: u64,
}

/// The Agents tab's where-it-runs summary: lanes per machine, and build steps per machine with the
/// local steps a refused remote spawn fell back to. Counted by the chat from the build slot's
/// `wait.log`, so a machine with no lane and no step is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhereRuns {
    /// One row per machine that runs a lane, `local` first then by name.
    pub lanes: Vec<HostCount>,
    /// One row per machine that ran a build step, `local` first then by name.
    pub builds: Vec<HostSteps>,
}

/// One machine and how many lanes it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCount {
    pub host: String,
    /// The glyph the machine draws, empty when none is configured.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub glyph: String,
    pub count: usize,
}

/// One machine and the build steps it ran, by command class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSteps {
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub glyph: String,
    pub clippy: usize,
    pub test: usize,
    pub other: usize,
    /// The local steps a refused remote spawn fell back to; they are also counted in the classes.
    pub fallback: usize,
}

/// Which surface an agent came from: a `task` call in a session, or a daemon lane
/// (`frank lane spawn`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOrigin {
    #[default]
    Task,
    Lane,
}

/// One agent in the daemon's tree: a `task` child, kept after it settles so its last state shows
/// until the next publish. `parent` is the session that spawned it, absent when unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub id: String,
    /// The name the spawn gave the agent, the `task` item's name or `frank lane spawn --label`.
    /// Absent when none was given, and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The agent (role) that ran the child, such as `explorer` or `frank`.
    pub role: String,
    pub state: SubagentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<std::path::PathBuf>,
    /// The daemon lane the child runs on, which `frank lane cancel` and `Op::LaneCancel` name. It is
    /// not the child's `id`, the label its `task` call gave it. Absent until the child has a lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// Where the agent came from. A document from before this field reads as `task`.
    #[serde(default)]
    pub origin: AgentOrigin,
    pub last_event: Option<String>,
    /// The last tool call the agent started; absent until it starts one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<LaneTool>,
    /// What the agent's lane is doing now, while it runs; absent for a `task` child with no lane and once it settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<LaneActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// What this agent's role loaded, filled by whichever side builds the document. A role the loader does not know is `Some` with no parts and the reason in `diagnostics`. Absent only when the document was built without role sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded: Option<LoadedManifest>,
    /// The machine the agent runs on: a lane's machine name, `local` on this machine. Empty for a `task` child, which has no host of its own.
    #[serde(default)]
    pub host: String,
    /// The glyph the Agents tab draws before the agent's name, from the machine's configured glyph. Empty when none is configured.
    #[serde(default)]
    pub glyph: String,
    /// The model request the agent's lane has open. Absent unless `lanes.requestProgress` is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<AgentRequest>,
    /// The request class this agent's lane belongs to, as on `LaneInfo::class`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The chat session that started the agent: the `session` its lane carries, as on `LaneInfo::session`. Absent when no chat owns it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The seat responsible for the request's next step, as on `LaneInfo::owner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The request's next step, as on `LaneInfo::next_action`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// A model id with its thinking level: `provider/model:thinking`, or the model alone when it has no
/// level. The host root row and a lane row read it alike.
pub fn model_with_thinking(model: &str, thinking: Option<&str>) -> String {
    match thinking.filter(|thinking| !thinking.trim().is_empty()) {
        Some(thinking) => format!("{model}:{thinking}"),
        None => model.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PanelEvent {
    Hello {
        schema: String,
        history_points: usize,
    },
    State(Box<PanelState>),
    Bye {
        reason: String,
    },
}

