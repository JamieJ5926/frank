//! The panel's numbers. `measures` turns one reply's usage and timing into the figures the panel
//! shows, and `snapshot` builds the `frank.panel/1` document. Both are pure: the caller supplies
//! the clock readings and the live stream count. The one exception is the proxy rows: `snapshot`
//! returns them from a cache that a background task refreshes, and never waits on the proxy.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use frank_lanes::children::ChildResult;
use frank_panel_wire::{
    AgentInfo, AskRowView, CompactionInfo, ContextFill, DeviceInfo, ExtensionsView, FileRowView, HarnessInfo,
    JobInfo, LaneInfo, ModelInfo, PanelState, ProviderInfo, ProxyView, RetryInfo, RoleRowView,
    RuleView, SCHEMA, SessionPhase, SessionState, SettingView, SubagentInfo, TodoPhaseView,
};
use frank_types::{Message, StopReason, Timing, Usage, tokens_per_second};
use serde::Deserialize;
use serde_json::Value;

use frank_archive::usage::{DetailSnapshot, UsageSnapshot};
use frank_session::session::SessionListing;
use frank_tool_api::todo::{TodoPhase, phases_in};
use frank_tools_lanes::tools::task::{TaskDetails, agents, tail};

mod detail;
mod entries;
mod hooks;
mod models;
mod queue;
mod session;
mod sessions;
mod units;
mod usage;

use entries::{
    detail_section, hooks_section, models_section, queue_section, sessions_section, speed,
    token_counts, usage_section,
};
pub use units::units_section;

/// The text streamed so far in the turn that runs now, and the time since its first content.
pub struct LiveDecode {
    pub chars: u64,
    pub elapsed_ms: u64,
}

pub struct PanelSession {
    pub phase: SessionPhase,
    pub turn: u64,
    pub queued: usize,
    pub started_at_ms: Option<u64>,
    pub live: Option<LiveDecode>,
    pub retry: Option<RetryInfo>,
    pub compaction: Option<CompactionInfo>,
}

/// How a finished assistant reply ended, from its stop reason. Both the chat and the daemon feed read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyEnd {
    Clean,
    CutOff,
    Failed,
}

impl ReplyEnd {
    pub fn of(stop: StopReason) -> Self {
        match stop {
            StopReason::Length => Self::CutOff,
            StopReason::Pending | StopReason::Error => Self::Failed,
            StopReason::Stop
            | StopReason::Pause
            | StopReason::ToolUse
            | StopReason::Aborted
            | StopReason::Refusal => Self::Clean,
        }
    }
}

/// The end a transcript leaves its session in: the last assistant reply's, unless a user or custom
/// message came after it. A session reloaded from its transcript shows the phase its live turn left.
pub fn seeded_end(messages: &[Message]) -> Option<ReplyEnd> {
    messages.iter().rev().find_map(end_of).flatten()
}

/// The end one message leaves its session in, read newest first: a reply's end, `None` after a user or custom message, and no answer for any other message.
pub fn end_of(message: &Message) -> Option<Option<ReplyEnd>> {
    match message {
        Message::Assistant(reply) => Some(Some(ReplyEnd::of(reply.stop_reason))),
        Message::User(_) | Message::Custom(_) => Some(None),
        _ => None,
    }
}

/// The inputs both sides fill from their own state.
pub struct PhaseInputs {
    pub active: bool,
    pub awaiting_approval: bool,
    pub waiting_on_ask: bool,
    pub reply_open: bool,
    pub queued: bool,
    /// The last finished assistant reply's end; `None` when the session has none since its last user message.
    pub last_end: Option<ReplyEnd>,
}

/// The session phase the panel and the daemon's document both show.
pub fn phase(i: PhaseInputs) -> SessionPhase {
    if i.active {
        return if i.awaiting_approval {
            SessionPhase::AwaitingApproval
        } else if i.waiting_on_ask {
            SessionPhase::WaitingOnAsk
        } else if i.reply_open {
            SessionPhase::Generating
        } else {
            SessionPhase::Reading
        };
    }
    match i.last_end {
        Some(ReplyEnd::Failed) => SessionPhase::Error,
        Some(ReplyEnd::CutOff) => SessionPhase::CutOff,
        _ if i.queued => SessionPhase::Queued,
        _ => SessionPhase::Idle,
    }
}

/// The last reply that finished normally: its token counts and its call timing.
#[derive(Debug)]
pub struct ReplyFacts {
    pub usage: Usage,
    pub timing: Timing,
}

/// One catalog row as the Models tab shows it: the `/model` row's provider, id and name, its
/// context window, the tokens the metrics index counted for it, and the row's remaining catalog
/// fields for the model table.
pub struct CatalogModel {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub window_tokens: Option<u64>,
    pub usage_tokens: Option<u64>,
    pub reasoning: Option<bool>,
    pub input: Vec<String>,
    pub max_tokens: Option<u32>,
    pub accounts: Vec<String>,
    pub input_price_nano_usd: Option<i64>,
    pub output_price_nano_usd: Option<i64>,
}

pub struct PanelInputs<'a> {
    pub protocol: String,
    pub session_id: Option<String>,
    /// The session's display name, absent when it has none.
    pub session_name: Option<String>,
    pub session: PanelSession,
    pub last_event_ms: Option<u64>,
    pub model_id: String,
    pub provider: Option<String>,
    pub thinking_level: Option<String>,
    pub window_tokens: Option<u64>,
    /// Characters per token of the live estimate: the `[compaction] charsPerToken` setting.
    pub chars_per_token: u64,
    pub last_reply: Option<ReplyFacts>,
    pub todos: &'a [TodoPhaseView],
    /// The live asks of a registered root chat, oldest first. Empty for a chat that has none.
    pub asks: &'a [AskRowView],
    pub jobs: &'a [JobInfo],
    /// Session listings, newest activity first; the Sessions tab shows the first `sessions_shown`.
    pub sessions: &'a [SessionListing],
    /// Steering messages waiting for the running turn, in queue order.
    pub steering: &'a [String],
    /// Follow-up messages waiting for a turn, in queue order.
    pub follow_up: &'a [String],
    /// Most listings the Sessions tab shows, from `panel.sessionsShown`.
    pub sessions_shown: usize,
    pub subagents: &'a [SubagentInfo],
    /// The Settings tab's rows, absent until the tab asks for them.
    pub settings: Option<Vec<SettingView>>,
    /// The extensions section, built by the caller once per publish.
    pub extensions: Option<&'a ExtensionsView>,
    /// The configured rules the Config page's Rules section lists.
    pub rules: Option<&'a [RuleView]>,
    /// The session's spending over the window; the caller rebuilds it on the `panel.detailRefreshMs`
    /// interval and at each turn end.
    pub usage: Option<&'a UsageSnapshot>,
    /// The journal counts the Detail tab draws, rebuilt on the same interval.
    pub detail: Option<&'a DetailSnapshot>,
    /// `panel.usageRows`: the newest request rows the `usage` section lists. `0` lists every one.
    pub usage_rows: usize,
    /// The Providers tab's rows, which the chat reads while that tab is selected. `None` for every
    /// other tab, so a document of a chat with another tab open carries no credential source.
    pub providers: Option<Vec<ProviderInfo>>,
    /// Every catalog row, in catalog order, read through `Runtime::catalog_models`.
    pub catalog: &'a [CatalogModel],
    /// The role rows, already in the order the tab draws them.
    pub roles: &'a [RoleRowView],
    /// The file rows, one per role folder and one per playbook, in the order the tab draws them.
    pub files: &'a [FileRowView],
    /// The `(provider, id)` a new session starts on, marked `home` in the models section.
    pub default_model: Option<(String, String)>,
    /// The `panel.modelsShowUsage` setting.
    pub models_show_usage: bool,
    /// Agent lanes in the producer's order, the chat's own lane first. Empty when there is nothing to show.
    pub lanes: &'a [LaneInfo],
    /// Session ids alive now: loaded in the daemon, of any project, and the chat's own. A Claimed task
    /// whose claimant is one of them stays open in the Units section.
    pub live_sessions: &'a [String],
    pub devices: &'a [DeviceInfo],
    pub agents: &'a [AgentInfo],
}

/// The figures one reply yields. A figure is `None` when its inputs are unknown or its window is
/// zero.
pub struct Measures {
    pub total_tokens: Option<u64>,
    pub cost_nano_usd: Option<i64>,
    pub ttft_ms: Option<u64>,
    pub decode_tps: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub total_tps: Option<f64>,
    pub decode_window_ms: Option<u64>,
}

pub fn measures(usage: &Usage, timing: Timing) -> Measures {
    let ttft_ms = timing.ttft_ms();
    let decode_window_ms = timing.decode_ms().filter(|ms| *ms > 0);
    Measures {
        total_tokens: usage.total_tokens,
        cost_nano_usd: usage.cost.total().map(|cost| cost.0),
        ttft_ms,
        decode_tps: tokens_per_second(usage.output, decode_window_ms),
        prefill_tps: tokens_per_second(prompt_tokens(usage), ttft_ms),
        total_tps: tokens_per_second(usage.output, timing.total_ms()),
        decode_window_ms,
    }
}

pub fn snapshot(inputs: &PanelInputs) -> PanelState {
    let last = inputs
        .last_reply
        .as_ref()
        .map(|reply| (&reply.usage, measures(&reply.usage, reply.timing)));
    let live = inputs
        .session
        .live
        .as_ref()
        .filter(|_| inputs.session.phase == SessionPhase::Generating);
    PanelState {
        schema: SCHEMA.to_owned(),
        harness: HarnessInfo {
            name: "frank".to_owned(),
            version: frank_types::build_id().version.to_owned(),
            protocol: inputs.protocol.clone(),
        },
        session: SessionState {
            id: inputs.session_id.clone(),
            name: inputs.session_name.clone(),
            state: inputs.session.phase,
            turn: inputs.session.turn,
            queued: inputs.session.queued,
            started_at_ms: inputs.session.started_at_ms,
            last_event_ms: inputs.last_event_ms,
            retry: inputs.session.retry.clone(),
            compaction: inputs.session.compaction.clone(),
        },
        model: ModelInfo {
            id: inputs.model_id.clone(),
            provider: inputs.provider.clone(),
            thinking_level: inputs.thinking_level.clone(),
            window_tokens: inputs.window_tokens,
        },
        tokens: last
            .as_ref()
            .map(|(usage, measured)| token_counts(usage, measured)),
        token_usage: None,
        speed: speed(
            live,
            inputs.chars_per_token,
            last.as_ref().map(|(_, measured)| measured),
        ),
        context: last.as_ref().map(|(_, measured)| ContextFill {
            used_tokens: measured.total_tokens,
            limit_tokens: inputs.window_tokens,
        }),
        todos: (!inputs.todos.is_empty()).then(|| inputs.todos.to_vec()),
        asks: (!inputs.asks.is_empty()).then(|| inputs.asks.to_vec()),
        jobs: (!inputs.jobs.is_empty()).then(|| inputs.jobs.to_vec()),
        running_jobs: None,
        subagents: (!inputs.subagents.is_empty()).then(|| inputs.subagents.to_vec()),
        settings: inputs.settings.clone(),
        hooks: hooks_section(),
        lanes: (!inputs.lanes.is_empty()).then(|| inputs.lanes.to_vec()),
        agents: (!inputs.agents.is_empty()).then(|| inputs.agents.to_vec()),
        projects: None,
        machine: None,
        where_runs: None,
        sessions: sessions_section(
            inputs.sessions,
            inputs.sessions_shown,
            inputs.session_id.as_deref(),
            inputs.session.phase,
        ),
        queue: queue_section(inputs.steering, inputs.follow_up),
        inbox: None,
        mail: None,
        activities: None,
        extensions: inputs.extensions.cloned(),
        rules: inputs.rules.map(<[RuleView]>::to_vec),
        usage: inputs
            .usage
            .and_then(|snapshot| usage_section(snapshot, inputs.usage_rows)),
        detail: inputs.detail.and_then(detail_section),
        models: models_section(inputs),
        providers: inputs.providers.clone(),
        devices: (!inputs.devices.is_empty()).then(|| inputs.devices.to_vec()),
        irc: None,
        units: units_section(inputs.lanes, inputs.live_sessions),
        pool: None,
        build_queue: None,
        land_heads: None,
        gates_queued: None,
        fleet: None,
        gate_receipts: None,
        plan_limits: None,
        request_failures: None,
        provider_balances: Vec::new(),
        proxy: proxy_section(),
        panel_clients: 0,
    }
}

/// The discovery record the running proxy writes in the agent dir.
const PROXY_ENDPOINT_FILE: &str = "proxy-rows.endpoint";
/// Most bytes of the proxy's rows answer that the panel reads.
const PROXY_BODY_CAP: usize = 64 * 1024;
/// Time allowed for one read of the proxy, from connect to the last body byte.
const PROXY_TIMEOUT: Duration = Duration::from_secs(2);
/// Least time between two refreshes: the default `panel.sampleMs`.
const PROXY_SAMPLE: Duration = Duration::from_millis(1000);

/// The rows the last refresh read, and when the refresh that read them started.
struct ProxyCache {
    started: Option<Instant>,
    view: Option<ProxyView>,
}

static PROXY_CACHE: Mutex<ProxyCache> = Mutex::new(ProxyCache {
    started: None,
    view: None,
});
static PROXY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct ClearProxyInFlight;

impl Drop for ClearProxyInFlight {
    fn drop(&mut self) {
        PROXY_IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// The proxy rows `snapshot` carries. It never waits on the proxy: it returns the cached rows and,
/// when a refresh is due and none is running, starts one on the tokio runtime.
fn proxy_section() -> Option<ProxyView> {
    let mut cache = PROXY_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let view = cache.view.clone();
    let due = cache.started.is_none_or(|at| at.elapsed() >= PROXY_SAMPLE);
    if due
        && PROXY_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        cache.started = Some(Instant::now());
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(refresh_proxy_rows(ClearProxyInFlight));
            }
            Err(_) => PROXY_IN_FLIGHT.store(false, Ordering::Release),
        }
    }
    view
}

/// One refresh: reads the proxy the agent dir's record names and stores the result, `None` too.
async fn refresh_proxy_rows(_clear: ClearProxyInFlight) {
    let view = match proxy_agent_dir() {
        Some(dir) => fetch_proxy_rows(&dir).await,
        None => None,
    };
    PROXY_CACHE.lock().unwrap_or_else(PoisonError::into_inner).view = view;
}

/// The agent dir this process runs against, or `None` when the settings do not load.
fn proxy_agent_dir() -> Option<PathBuf> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys).ok()?;
    frank_config::app::process_agent_dir(&app).ok()
}

/// The proxy's recent calls, read from the running proxy that `<agent_dir>/proxy-rows.endpoint`
/// names. `None` on any failure: no record, an address that is not loopback, a refused or slow
/// answer, a body over the cap, or rows that do not parse.
pub async fn fetch_proxy_rows(agent_dir: &Path) -> Option<ProxyView> {
    #[derive(Deserialize)]
    struct Endpoint {
        addr: String,
        instance: String,
    }
    let path = agent_dir.join(PROXY_ENDPOINT_FILE);
    // stat follows symlinks and does not block; a FIFO or other non-file is refused before any read.
    if !tokio::fs::metadata(&path).await.ok()?.is_file() {
        return None;
    }
    let text = tokio::fs::read_to_string(&path).await.ok()?;
    let endpoint: Endpoint = serde_json::from_str(&text).ok()?;
    let addr: SocketAddr = endpoint.addr.parse().ok()?;
    if !addr.ip().is_loopback() {
        return None;
    }
    let client = frank_ai::reqwest::Client::builder()
        .no_proxy()
        .redirect(frank_ai::reqwest::redirect::Policy::none())
        .timeout(PROXY_TIMEOUT)
        .build()
        .ok()?;
    let mut response = client
        .get(format!("http://{addr}/_frank/proxy/rows"))
        .header("X-Frank-Proxy-Instance", endpoint.instance)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > PROXY_BODY_CAP {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// The panel's rules section rows: each configured rule's name, description, always-apply flag and
/// source file.
pub fn rule_views(rules: &[frank_loader::rules::RuleFile]) -> Vec<RuleView> {
    rules
        .iter()
        .map(|rule| RuleView {
            name: rule.name.clone(),
            description: rule.description.clone(),
            always_apply: rule.always_apply,
            source: rule.source.display().to_string(),
        })
        .collect()
}

/// The prompt-side tokens of a reply: input, cache read and cache write. `None` unless all three
/// are known, the rule `ModelCost::rates_for` follows, so a partial count gives no rate.
fn prompt_tokens(usage: &Usage) -> Option<u64> {
    Some(usage.input? + usage.cache_read? + usage.cache_write?)
}

/// The latest `todo` list and `task` rows a session's tool results reported: the side panel's todo
/// and subagent sections. The chat and the daemon feed both fold their tool results through this type.
#[derive(Debug, Default)]
pub struct Rosters {
    pub todos: Vec<TodoPhase>,
    pub subagents: Vec<ChildResult>,
}

impl Rosters {
    /// Keeps the roster a `todo` or `task` result carries. A failed result leaves it as it was. A
    /// `task` progress tick's transcript list sets each running child's path, so a daemon-fed roster
    /// has the path before the child settles.
    pub fn record(&mut self, tool_name: &str, is_error: bool, details: Option<&Value>) {
        if is_error {
            return;
        }
        if tool_name == frank_tools::todo::NAME.as_str() {
            if let Some(phases) = phases_in(details) {
                self.todos = phases;
            }
        } else if tool_name == frank_tools_lanes::tools::task::NAME.as_str() {
            if let Some(list) = tail::transcript_list(details) {
                agents::note_transcripts(&mut self.subagents, &list);
            } else if let Some(task) = details.and_then(|value| TaskDetails::deserialize(value).ok()) {
                agents::merge_roster(&mut self.subagents, task.results);
            }
        }
    }

    /// Rebuilds the roster from the tool results of `messages`, the last `todo` result winning and
    /// every `task` result folded into the child roster. A tool result is the snapshot from when
    /// its call returned, so the children it left `running` are settled from the ledger beside
    /// `session_file`. The subagent roster starts empty.
    pub fn seed(&mut self, messages: &[Message], session_file: Option<&Path>) {
        self.subagents.clear();
        for message in messages {
            if let Message::ToolResult(result) = message {
                self.record(&result.tool_name, result.is_error, result.details.as_ref());
            }
        }
        if let Some(file) = session_file {
            agents::settle_roster(&mut self.subagents, file);
        }
    }
}
