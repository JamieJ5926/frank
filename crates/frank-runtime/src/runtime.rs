//! Session runtime. `prompt` runs one turn: one prompt and one reply on an `Agent` with the
//! twenty built-in tools print mode keeps (`read`, `grep`, `find`, `ls`, `edit`, `write`, `bash`,
//! `jobs`, `todo`, `hub`, `task`, `webfetch`, `lsp`, `memory`, `ast_grep`,
//! `history_search`), less `web_search` when the
//! name list carries it and `webSearch.model` is empty, and `hub` when `msg.enabled` is off.
//! `Chat` adds `ask` and keeps one such `Agent` and the session it saves to: its transcript persists
//! across `send` calls, and every message the agent finishes is appended to the session file. Both
//! read the settings and context files and send the system prompt through the same setup.

use frank_settings::bash::BashSettings;
use frank_settings::chat::ChatSettings;
use frank_settings::context_promotion::ContextPromotionSettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::factory::FactorySettings;
use frank_settings::goal::GoalSettings;
use frank_settings::magic::MagicKeywordsSettings;
use frank_settings::mcp::McpSettings;
use frank_settings::memory::MemorySettings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::msg::MsgSettings;
use frank_settings::plan::PlanSettings;
use frank_settings::pretty::PrettySettings;
use frank_settings::prompt::PromptSettings;
use frank_settings::secrets::SecretsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::spend::SpendSettings;
use frank_settings::task::{TaskSettings, WaitMode};
use frank_settings::tool_tuning::BtwSettings;
use frank_settings::tools::ToolsSettings;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::{fmt, fs};
use std::future::{Future, poll_fn};
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use frank_agent::agent::{Agent, AgentOptions, BackgroundJobs, ModelRef, QueuedStats};
use frank_agent::agent_loop::{BadReplyPolicy, RequestSettings};
pub use frank_agent::agent_loop::PAUSE_NOTICE_TYPE;
pub use frank_tools_lanes::tools::task::RESULT_CHECK_VERDICT_TYPE;
use frank_agent::hooks::{CallHooks, Hooks, PromptVerdict};
use frank_agent::safety_gate::{DenyPolicy, GateConfig, PermissionRequestHook, SafetyGate};
use frank_agent::stream::StreamFn;
use frank_ai::accounts::{AccountRow, AccountsFile, CooldownPolicy, Route};
use frank_ai::cache::CacheOptions;
use frank_ai::catalog::{self, ModelRow};
use frank_ai::loop_guard::LoopGuardConfig;
use frank_ai::provider::Endpoint;
use frank_ai::retry::ProviderError;
use frank_ai::stream::{StreamOptions, ThinkingBudgets};
use frank_loader::context;
use frank_loader::playbook::{self, PlaybookFile};
use frank_loader::prompt::PromptInput;
use frank_loader::rules;
use frank_loader::skills::{self, Skill, SkillLimits, SkillSource};
use frank_tool_trait::budget::Budget;
use frank_tool_trait::types::{AgentTool, BoxFuture, ToolPolicy};
use frank_types::{FailureCode, QueueMode};
use frank_types::Rates;
use frank_ext_wire::ext::{
    self, CommandReply, EventName, HostConcurrency, HostConcurrencyAnswer, HostToolCall,
    SessionEvent, ToolResult,
};
use frank_types::fnv1a_64;
use frank_types::hook::{
    PromptSource, SessionStartInput, SessionStartReason, UserPromptSubmitInput,
};
use frank_types::now_ms;
use frank_panel_wire::{ExtensionTabView, ExtensionsView, SkillView};
use frank_ext_wire::rpc::{
    HOST_TOOLS_OFF, INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND, RpcError, UNKNOWN_SESSION,
    UNKNOWN_TOOL,
};
use frank_types::{
    AgentEvent, AssistantContent, AssistantMessage, AssistantMessageEvent, Call, InputModality,
    Ledger, Message, Outcome, Purpose, StopReason, TextContent, ThinkingLevel, ToolCall, Usage,
    UserContent, UserMessage, UserMessageContent, is_context_overflow, length_fills_window,
    quota_exceeded,
};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use frank_archive::accounts;
use frank_archive::claim_check::{ProcessGitView, evidence_gap};
use frank_extensions::command_hooks;
use frank_config::app::{AppDoc, CompactionLimits};
use frank_session::export_html;
use frank_extensions::extension::mcp_tool;
use frank_extensions::extension::{Pump, Registry, RegistryEnv};
use crate::generation::{
    Catalog, Generation, InputStamp, ReloadOutcome, StampCache, Surface, input_stamp,
};
use frank_extensions::hooks::{self, ApprovalSender, Caller, Callers};
use frank_memory::kb::KbLocation;
use crate::magic;
use frank_mcp::mcp::client::ServerRequest;
use frank_mcp::mcp::reload::SurfaceResult;
use crate::overrides::{RunOverrides, ToolSelection};
use crate::plan;
use crate::profile_resume;
use crate::profile_table;
use crate::prompt;
use frank_session::run_record::{Phase, RunRecord};
use frank_session::session::entries::{PromptBlockRecord, SystemPromptEntry};
use frank_session::session::store::{Kind, project_session_dirs, user_message_text};
use frank_session::session::{
    CompactionMethod, ForkAt, ModelSource, PartKind, PromptReceipt, RewindOutcome, SessionEntry,
    Revision, SessionHeader, SessionManager, SessionReader, Tombstone, branch_summary, compaction,
    default_session_dir, migrate_legacy_sessions, receipt,
    sanitize_session_title,
};
use frank_archive::session_archive;
use frank_settings::{
    self, Loaded,
    panel::PanelSettings,
    session::{
        BranchSummarySettings, CompactionSettings, HistorySettings, RetrySettings, SessionSettings,
    },
};
use crate::shared::Shared;
use crate::templates::{self, PromptTemplate};
use frank_tool_api::api::{HistoryScope, ToolHost};
use frank_tools_lanes::host::AskSender;
use frank_tools_lanes::tools::ask::{
    AskRequest, OpenQuestion, answer_message, extend_open_questions, open_questions_in,
};
use frank_memory::tools::kb::KbScope;
use frank_tools_lanes::tools::task::{self, Subagents};
use crate::trust::ProjectTrust;
use frank_fmt::truncate::ToolLimits;
use frank_fs::path_utils::resolve_to_cwd;
use frank_loader::models;
use frank_loader::profile::{BASE_DIR, PLAYBOOKS_DIR, Profiles, SKILLS_DIR, Selected};
use frank_theme::chat_theme::{self, TaskLook};
use frank_types::ToolName;
use frank_settings::safe;
mod bash;
pub mod bash_deny;
mod build;
mod actions;
mod chat;
mod chat_hooks;
mod lsp_notes;
mod result_check;
mod stop_checks;
mod chat_mark;
mod credentialed;
mod decision_backend;
mod freeze;
mod lane_spec;
pub use chat_hooks::{PRINT_PROMPT, TOOL_USE_ASK_TABLE, WorkAsk, classify_label, work_ask};
pub use decision_backend::{
    open_backend, open_judge, open_principles_backend, open_principles_judge,
};
pub(crate) mod child;
pub(crate) use result_check::ResultJob;
pub mod memory;
pub mod policy;
mod prompt_build;
mod route;
pub mod spend;
pub mod setup;
pub mod project_playbooks;
mod setup_providers;
mod summary;
pub use chat::{
    bash_config_for_settings, default_model_opt, expand_steer, orchestrate_flag, orchestrate_send,
    prompt, usable_default_model, TRANSCRIPT_UNWRITTEN, Unsaved,
};
pub use setup::no_credential;
use chat::{
    Reuse, RunSurface, SessionHost, agent_for, base_prompt_host, clamp_with_notice,
    compact_again_allowed, find_model, history_scope, index_call_sink, kb_scope, lane_read_only,
    lane_surface, loop_guard_for, named_seat, plugin_hooks, recompact_margin, session_landed_base,
    session_scope, stored_tools, stream_options, user_images,
};
pub(crate) use chat::{default_model_for_run, user_text};
use chat::prewalk;
use chat_hooks::{deny_policy, main_agent_hooks, safety_gate, shared_approvals};
use lane_spec::LaneSpec;
use child::{MailPointers, background_jobs};
pub use child::{SteerCaps, SteerRefused, WakeWatch, launch_level, launch_models};
pub use policy::{hub_dir, open_hub, root_mount};
use policy::{install_hub, root_grants, tool_policy};
use prompt_build::finish;
pub use prompt_build::{
    build_prompt, finish_grants, finish_root, mark_new_lane, mode_sections, root_append_path,
    root_file_path, root_prompt_host, root_skills, system_prompt, template_path,
};
use route::RouteStream;
use setup::{
    LoadedSetup, ROOT_ROLE, SessionDirs, Setup, load_rules, load_setup, open_session,
    override_file, override_file_path, print_warnings, profile_is_current,
    refuse_descriptor_held_id, resolve_tool_names, row_window, session_dir, session_path,
    tool_gate,
};
pub use summary::BtwAsk;
pub use chat_mark::completed_reply;

/// The turn the loop sends after a reply a dropped stream cut short, asking the model to go on
/// from the text already shown. A trailing assistant turn alone is refused by some wires, so the
/// request carries this turn after it.
const CONTINUATION_TURN: &str = include_str!("../assets/prompts/continuation.md");

/// The session choices from the command line. `session` names a session file or an id, `fork`
/// names one to copy into a new session, and `continue_session` takes the newest session in the
/// directory. With none of them, a new session is created. `session_dir` replaces the directory
/// for this run, and `no_session` keeps the run in memory only.
#[derive(Debug, Clone, Copy)]
pub struct SessionFlags<'a> {
    pub no_session: bool,
    pub continue_session: bool,
    pub session: Option<&'a str>,
    pub fork: Option<&'a str>,
    /// `--session-id`: open the session with this exact id, or create a new one with this id when
    /// none has it.
    pub session_id: Option<&'a str>,
    /// `--session-id-file`: reopen the session at this exact file path, taking the given id when the
    /// file is not on disk yet. The pair is `(path, id)`. `lease_session` holds the write lease on
    /// the session this run opens, for the run's life, so a second writer is refused at open.
    pub claimed: Option<(&'a str, &'a str)>, pub lease_session: bool,
    /// The `--name` this run writes as the session's name.
    pub name: Option<&'a str>, pub session_dir: Option<&'a Path>,
    /// The command line's overrides for this run.
    pub overrides: &'a RunOverrides,
}

/// The compaction that ran after a run failed. The run itself finished and was saved. pi
/// `compaction_end.errorMessage` (agent-session.ts:209-220).
#[derive(Debug, Clone)]
pub struct CompactionFailed(pub String);

impl fmt::Display for CompactionFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Auto-compaction failed: {}", self.0)
    }
}

/// Why a compaction made no summary. The chat words each case from the theme. `Failed` carries
/// the underlying error's `{error:#}` text.
#[derive(Debug)]
pub enum CompactError {
    /// The session has nothing to summarise, and why.
    Nothing(NothingToCompact),
    /// The branch already ends in a compaction.
    Already,
    /// The user cancelled the compaction.
    Cancelled,
    /// The summary or the save failed.
    Failed(String),
}

impl From<anyhow::Error> for CompactError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(format!("{error:#}"))
    }
}

/// A compaction that landed: the summary, the entry the kept messages start at, and the tokens the
/// summary replaced and the context now holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactOutcome {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// A handoff that landed: the note file it wrote, the tokens the note counts, and the tokens the
/// handoff replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffOutcome {
    pub note_path: PathBuf,
    pub note_tokens: u64,
    pub tokens_before: u64,
}

/// Why a `/tree` move made no move. The chat words each case from the theme. `Failed` carries the
/// underlying error's `{error:#}` text.
#[derive(Debug)]
pub enum TreeError {
    /// The user cancelled the branch summary, so the leaf did not move.
    Cancelled,
    /// The summary call or the save failed.
    Failed(String),
}

impl From<anyhow::Error> for TreeError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(format!("{error:#}"))
    }
}

/// One catalog row as `/model` lists it: the `provider/id` it is selected by, its display name, and
/// its context window, which the Models tab draws. `input`, `max_tokens` and `accounts` are the
/// row's own catalog fields, carried for the panel's model table.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub window_tokens: u64,
    pub reasoning: bool,
    pub cost: Rates,
    pub input: Vec<InputModality>,
    pub max_tokens: Option<u32>,
    pub accounts: Vec<String>,
}

/// The queue mode a wire name (`all` or `one-at-a-time`) stands for; `None` for any other word.
pub fn parse_queue_mode(mode: &str) -> Option<QueueMode> {
    match mode {
        "all" => Some(QueueMode::All),
        "one-at-a-time" => Some(QueueMode::OneAtATime),
        _ => None,
    }
}

/// Which way a cycle key steps a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleDirection {
    Forward,
    Backward,
}

/// What a model cycle did.
pub enum ModelCycle {
    /// The chat switched to the next row. `warning` is that row's catalog warning, for the caller to
    /// show when it has one.
    Switched { warning: Option<String> },
    /// `enabledModels` leaves fewer than two rows, so nothing changed.
    OneScoped,
    /// Every catalog row is offered and there are fewer than two, so nothing changed.
    OneAvailable,
}

/// What `Chat::navigate` hands back. `editor_text` is the text of the user message navigated to,
/// for the input box, and `None` for any other entry. pi `navigateTree`
/// (agent-session.ts:4117-4127@746d995).
#[derive(Debug, Clone, PartialEq)]
pub struct Navigated {
    pub editor_text: Option<String>,
}

pub use frank_rpc::port::{NothingToCompact, ProfileReport};

/// What `/profile <name>` changed: the profile now active, the reload it ran, and the model the
/// chat switched to when the profile names a row for the root role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSwitch {
    pub report: ProfileReport,
    pub outcome: ReloadOutcome,
    pub model: Option<String>,
}

/// The report for `selected` as the generation's seats and settings resolve it.
fn profile_report_of(
    generation: &Generation,
    selected: &Selected,
    diagnostics: Vec<String>,
) -> ProfileReport {
    ProfileReport {
        name: selected.name.clone(),
        rows: models::profile_rows(&selected.profile),
        roles: profile_table::roles(
            &generation.seats,
            &selected.profile,
            generation.settings(),
            &generation.setup.app,
            &|row| generation.catalog.find(row).is_ok(),
        ),
        diagnostics,
    }
}

/// An ultrathink lift in effect for a send: the level the send ran at before the lift, which the
/// end of the send restores, and the level the lift raises it to, before any row's clamp.
#[derive(Clone, Copy)]
pub(super) struct Lift {
    pub held: ThinkingLevel,
    pub level: ThinkingLevel,
}

/// A route with the chain and `--account` pin it was built under, so a switch can hand all three back.
struct ChatRoute {
    route: Route,
    chain: Option<String>,
    pinned: bool,
}

/// One queued steer or follow-up: the id its queue answer named, whether it is a steer, and the text
/// the queue holds it by.
struct QueuedId {
    id: String,
    steer: bool,
    text: String,
}

/// A conversation with the model `model_id` names, or, when `model_id` is `None`, the model the
/// `chain` setting, the session, the settings or `assets/config/app.toml` choose. The setup is the
/// same as `prompt`:
/// `trust_override` decides whether the project's files are read, and the tools run in the process
/// cwd. The conversation is saved to the session the flags choose. `set_model` and
/// `set_thinking_level` change the model and the level between runs.
pub struct Chat {
    advisor: Cell<bool>,
    /// What the chat has changed in its job so far, and how often failed work went back, for the
    /// second look at the result. Reset when the job ends.
    result_job: RefCell<ResultJob>,
    /// The events of a checked run's reply and its end, held until the second look settles (`forward_reply`).
    held_reply: RefCell<Vec<frank_types::AgentEvent>>,
    /// The lane's open model request meter. `set_inflight` sets it; every `RouteStream` of this chat
    /// reads it when it sends, so the stream stamps the request's ledger with it.
    inflight: Rc<RefCell<Option<Arc<frank_types::inflight::InflightMeter>>>>,
    /// The id of the lane this chat runs, as its daemon lists it. `set_lane_id` sets it; every `RouteStream`
    /// of this chat reads it when it sends, so the relayed request names the lane.
    lane_id: Rc<RefCell<Option<Arc<str>>>>,
    /// The two models the lane steps between, own then cheaper. `set_step_models` sets it; every `RouteStream`
    /// and summary of this chat reads it to stamp the step on its calls.
    step_models: Rc<RefCell<Option<(String, String)>>>,
    agent: Agent,
    /// The side conversation across side questions: (question, answer) pairs, oldest first,
    /// replayed into the next side question. It is never written to the session.
    btw_thread: Rc<RefCell<summary::BtwThread>>,
    row: RefCell<ModelRow>,
    thinking: Cell<ThinkingLevel>,
    /// The level the user or the role asked for, before any clamp to the row. A route hop re-applies
    /// it, so a row that offers it again gets it back.
    asked: Cell<ThinkingLevel>,
    /// The lift in effect while a send's ultrathink lift holds. The lift saves nothing, so `held` is
    /// the level before it and a level saved during the run replaces it. `level` is the level the
    /// lift raises the send to, before the row's clamp: a route hop or an overflow promotion
    /// re-applies the higher of it and `asked`, so a row that offers it gets it back.
    /// `None` outside a lift.
    lift: Cell<Option<Lift>>,
    /// Whether plan mode is on, shared with the tool-use interrupt mounted on the agent. The tool
    /// set and the prompt read it, so a change reinstalls the agent.
    plan: chat_hooks::ToolUseState,
    vibe: Cell<bool>,
    /// The `/freeze` directory, shared with every sandbox this chat builds. Each session open reads it from the log.
    write_limit: frank_sandbox::WriteLimit,
    /// The calls an approval let leave the box, shared with every sandbox this chat builds.
    released: frank_sandbox::Released,
    /// The commands a `bash` yes covers for the rest of the chat, shared with every gate the chat installs, so a
    /// reinstall (plan, vibe, model, rebuild) keeps them.
    grants: frank_agent::safety_gate::Grants,
    /// The browser host of the current surface, shared with every gate the chat installs (the live page URL).
    browser_page: chat_hooks::BrowserPage,
    /// Whether `/fast` is on: the main agent's model requests carry `fast_mode`.
    fast: Cell<bool>,
    /// Whether the session may spawn subagents: a session-only switch the tool list reads.
    subagents: Cell<bool>,
    session: Rc<RefCell<SessionManager>>,
    /// The devices the agent runs on; a rebuild or a tool swap carries their loads to the new ones.
    devices: RefCell<Rc<frank_tools::device::Devices>>,
    /// The branch point `checkpoint` marks and the request `rewind` or `new_context` queues, shared
    /// with the chat's tools. Kept across a rebuild, so a mark survives a `/model` switch.
    branch: frank_tool_api::api::BranchMark,
    /// The todo list the todo tool and the stop-time reminder share. Built with the surface, and
    /// reseeded from the branch on every rebuild.
    todo: frank_session::session::todo::TodoList,
    /// The lane's own `todo.reminders` setting, read when the stop-time reminder hook is built.
    todo_reminders: bool,
    /// The live ask list of this chat, read from the session once and then kept here: the session
    /// folds the `asks` entries into closed and live asks, and a turn waiting for its settlement is
    /// read from this list, not from the stored records.
    asks: RefCell<Option<frank_session::session::ask::AskList>>,
    /// The plan rows the last plan round's prompt left in context, and the block of the one now
    /// being sent. Not saved: a chat loaded again is shown the whole list.
    plan_shown: RefCell<Option<summary::PlanShown>>,
    plan_sending: RefCell<Option<crate::plan::RoundBlock>>,
    /// The rest the last plan round asked for. Not saved.
    plan_wait: RefCell<Option<crate::plan::PlanWait>>,
    /// The settings a turn reads again at its start when a settings file changed. See `NextTurn`.
    next_turn: RefCell<NextTurn>,
    /// The caps the steering queue is held to, from `daemon.maxQueuedSteers` and
    /// `daemon.maxQueuedSteerBytes`. Read at build, so a daemon restart applies a change.
    steer_caps: SteerCaps,
    /// The generation id this chat last pointed its next-turn state at. On a shared host
    /// generation another chat's reload can move it first, so the id, not the reload's return,
    /// decides whether this chat still refreshes.
    seen_generation: Cell<u64>,
    /// The input stamp of the generation this chat was built or last reloaded over. `inputs_moved`
    /// compares it with the inputs on disk now.
    built_stamp: Cell<InputStamp>,
    panel: PanelSettings,
    limits: CompactionLimits,
    agent_dir: PathBuf,
    default_model: Option<(String, String)>,
    /// The default the chat moved to when the settings changed it (`follow_default`). `None` until then:
    /// `default_model` is the default.
    followed_default: RefCell<Option<(String, String)>>,
    /// Why the run's next send is refused, set while its serving provider is switched off and no usable model is
    /// left. The route stream refuses the send with it (`move_off_serving`).
    off_refusal: Rc<RefCell<Option<String>>>,
    /// The shared state the chat reads its skills, templates and seats from. A reload swaps the
    /// generation it holds, so the next read sees the new one.
    shared: Arc<Shared>,
    /// The job registry the tools and background jobs share. A reload keeps it, so running jobs
    /// survive. `/restart` reads it to see whether a job is still running.
    jobs: Arc<frank_tools::jobs::Jobs>,
    /// The merge-conflict blocks `read` registered in this session. Kept across turns and reloads,
    /// so a `conflict://<N>` id printed by one turn still resolves in the next.
    conflicts: Arc<frank_tools::conflict::Conflicts>,
    /// The answers to this chat's `ask` calls wait here until the agent takes them. Kept across
    /// reloads, so an ask a reload leaves open still delivers its answer to this chat.
    answers: Arc<frank_tools_lanes::answers::AnswerInbox>,
    /// The root's mail pointers, shared by the steering-poll drain and the idle wake so each arrival
    /// is pointed at once. Kept across reloads. `None` for a lane chat.
    mail: Option<Rc<MailPointers>>,
    /// Whether the process started offline, so no MCP server was connected. The choice is fixed
    /// for the process, so a reload does not connect any.
    offline: bool,
    mcp: frank_mcp::mcp::McpServers,
    /// The extension registry of this session's root agent. Built with the MCP servers, kept
    /// across reloads, and detached by `close`.
    registry: Rc<Registry>,
    /// The root session id. Every extension message about this session carries it.
    root: String,
    /// The agent table that resolves the agent behind each host request and hook.
    callers: Rc<Callers>,
    /// The child registry every `task` tool in this chat shares. Kept across reloads.
    children: Arc<frank_lanes::children::ChildRegistry>,
    /// In-flight lane progress probe, kept on the chat so dropping `next_completion` cannot cancel it.
    child_probe: RefCell<
        Option<
            tokio::sync::oneshot::Receiver<
                std::collections::HashMap<String, frank_lanes::children::LaneProgress>,
            >,
        >,
    >,
    /// When the last lane progress probe started, or finished without lanes to probe.
    child_probe_at: Cell<Option<std::time::Instant>>,
    /// The lane spawner the `task` tools of this chat run children through. `set_lane_spawner`
    /// fills it; a session rebuild passes it on.
    lanes: LaneSlot,
    /// Where this chat's board operations go: the daemon the lanes live on, filled from the lane
    /// spawner because that is the connection to it.
    board: frank_lanes::board::Mount,
    /// What a daemon lane's shell runs with: its environment and its read-only git refusal. `None`
    /// for every chat outside a lane.
    shell: Option<Rc<frank_tools::bash::ShellPolicy>>,
    /// The hub identity a daemon lane's tools act as. `None` for every chat outside a lane, which
    /// acts as the process hub's root.
    lane_msg: Option<frank_tools_lanes::msg::Mount>,
    /// The brief a daemon lane was started with, whose `Workers:` line narrows the seats its `task`
    /// tool offers. `None` for a chat outside a lane.
    lane_brief: Option<String>,
    /// The seconds a daemon lane may run, which `frank lane budget` changes while it runs. `None` for a
    /// chat outside a lane or a lane whose seat and budget set no `wallSecs`.
    lane_wall_secs: tokio::sync::watch::Sender<Option<u64>>,
    /// The seat, depth and spawn context a daemon lane was built with. A rebuild needs them to
    /// rebuild the lane's tools, prompt and role block. `None` for a chat outside a lane.
    lane: Option<LaneRun>,
    /// The compaction line this lane's seat names for itself (`compactionThresholdTokens`). `None`
    /// for a root chat or a seat naming none.
    seat_threshold_tokens: Option<u64>,
    /// The `yield` tool's view of the last assistant text. Every build of this chat shares it, so a
    /// rebuilt `yield` reads what the agent wrote.
    last_assistant: frank_tools_lanes::tools::yield_tool::LastAssistantText,
    /// What the lane's seat says about extension hooks and host tools, retained so a rebuild
    /// keeps them. `None` for the main agent.
    lane_extensions: Option<chat_hooks::SeatExtensions>,
    /// The warnings the role's command hooks raise while they run, drained into the chat's
    /// warnings with the other notices.
    role_warnings: frank_extensions::command_hooks::Warnings,
    /// The receiver `Registry::attach` returned. `while_serving` takes it while work runs.
    pump: RefCell<Option<UnboundedReceiver<Pump>>>,
    /// The `--approve` or `--no-approve` choice, the session directory the flags resolved to, and
    /// whether the chat is in memory only. A rebuild for a new or switched session takes all three.
    trust_override: Option<bool>,
    /// The directory this chat's setup, tools and sessions resolve against. A daemon session runs
    /// in a project other than the daemon's own, so a new or switched session asks for it again.
    cwd: PathBuf,
    session_dir: PathBuf,
    /// The root whose project directories the `/resume` picker's all-projects scope reads.
    sessions_root: PathBuf,
    no_session: bool,
    /// Whether this chat's session swaps keep taking the lifetime write lease, as its launch did.
    lease_session: bool,
    /// The model the chat runs on: the `--model` it was launched with, or the row the last `/model`
    /// pick chose, `None` when the chat chose its own. A new or switched session asks for it again,
    /// so it wins over the model the session recorded, and the `chain` setting does not apply.
    model_id: Rc<RefCell<Option<String>>>,
    /// The non-fatal diagnostics of the last build, until `take_warnings` drains them.
    warnings: Rc<RefCell<Vec<String>>>,
    /// The settings notices queued for the next turn, as `Message::Custom`. `push_settings_notice` appends
    /// them; the next `send` or `send_messages` puts them ahead of its messages and clears the queue.
    settings_notices: RefCell<Vec<Message>>,
    /// Hidden model notes queued for the next typed message sent into a running turn
    /// (a steer or a follow-up). `steer_images` and `follow_up_images` take them ahead of the
    /// user's message so a busy root chat reads open questions too.
    typed_notes: RefCell<Vec<Message>>,
    /// Set when a model switch or fast-mode change during a reply left the agent's tools, prompt or
    /// stream for the next idle moment; `settle` installs them at the turn's start and end.
    rebuild_pending: Cell<bool>,
    /// What the model was last told of the instructions: the prompt blocks it holds and the `project_context`
    /// text it was last shown. Kept apart from the front, which stays the cached prefix; each instruction update
    /// advances it.
    delivered: RefCell<chat::Delivered>,
    /// Set while a turn runs, from its first pass to its end. A setting made in that span waits for
    /// the agent's idle moments, which the turn's start and end are, rather than rebuilding mid-turn.
    in_turn: Cell<bool>,
    /// Turns this chat has started. Every `chat::ROOT_CONTEXT_EVERY_TURNS` turns the root packet reloads.
    turns_started: Cell<u32>,
    /// The memory passes this chat started in the background. Its close waits for them.
    memory_passes: memory::MemoryPasses,
    /// The ask labels still being written. Its close waits for them.
    ask_labels: RefCell<Vec<tokio::task::JoinHandle<()>>>,
    /// The reworded repeats the ask labels found, until `take_rewords` drains them. In memory only.
    rewords: Arc<Mutex<Vec<crate::ask::Reword>>>,
    /// The look the `task` card draws with. A new or switched session keeps it.
    task_look: TaskLook,
    /// The channel the `ask` tool sends on. A new or switched session keeps it, so its `ask` tool still reaches the picker.
    ask: Option<AskSender>,
    /// The channel the safety gate sends each held call's approval notice on. A new or switched
    /// session keeps it, so the rebuilt gate still reaches the approval row.
    approvals: Option<ApprovalSender>,
    /// The command line's overrides. A new or switched session keeps them.
    overrides: RunOverrides,
    /// The `[tools]` limits the cap on a `!` run's model message reads. A reload refreshes them.
    tools: ToolLimits,
    /// The binary refresh settings. A new or switched session keeps them.
    reload: frank_settings::Reload,
    /// The wake turns run since the last message the user sent.
    spent_wakes: Rc<Cell<u64>>,
    /// The steers and follow-ups this chat queued, each under the id its queue answer named. A clear
    /// by id drops the copy of its text the queue holds (`clear_queued_ids`).
    queued_ids: RefCell<Vec<QueuedId>>,
    /// The last id this chat minted for a queued message that named none (`track_queued`).
    queued_seq: Cell<u64>,
    /// The route the agent's stream walks. `set_model` swaps its contents, and each call reads it
    /// anew, so a failover reaches the next step of the same route.
    route: Rc<RefCell<Route>>,
    /// The route a model switch made during a turn carries. The next request boundary swaps it in with the
    /// model, so a retry of the request in flight keeps the route its model belongs to. A route set directly
    /// supersedes it.
    pending_route: Rc<RefCell<Option<ChatRoute>>>,
    /// The seat a `--prewalk` run moved away from, held while the chat is on the prewalk model.
    prewalk: RefCell<Option<prewalk::Seat>>,
    /// The accounts file the route was built from, kept so `set_model` can rebuild the route. A
    /// next-turn `authDir` change replaces it, so the field sits behind a `RefCell`.
    accounts: RefCell<Arc<AccountsFile>>,
    /// The provider list the route was built from. A change to the global `disabledProviders` list
    /// rebuilds the route, as a changed accounts file does.
    disabled: RefCell<Vec<String>>,
    /// The cooldown policy every route this chat builds gets, read from the global settings.
    cooldown: CooldownPolicy,
    /// The `--account` label the chat was built with. A new or switched session pins it again.
    account: Option<String>,
    /// Whether a reload routes with `account`. A `/model` pick routes without it, so the reload
    /// after a pick does not pin the picked row again.
    account_pinned: Cell<bool>,
    /// Which of a row's accounts every unpinned route this chat builds starts on, modulo their
    /// count: the number of the lane the chat runs as, so side-by-side lanes open on different
    /// accounts, and 0 for a chat outside a lane.
    rotation: usize,
    /// The `chain` setting the build read from the global settings, `None` when none is set or the
    /// run named a model. `set_model` clears it, because the route it builds is a single row.
    chain: Rc<RefCell<Option<String>>>,
    /// The `exportHtmlName` the app config sets, the default HTML export file name.
    export_html_name: String,
    /// `history.maxResults`: the row count `history_search` returns when a call names none.
    /// The `[goal]` bounds and prompt path a goal run reads.
    goal: frank_settings::goal::GoalSettings,
    /// `rpc.mirrorMaxBytes`: the byte budget for each transcript view in one daemon reply.
    mirror_max_bytes: usize,
    /// The sections the system prompt was built from, so each run hashes them into a receipt.
    prompt: RefCell<prompt::PromptSections>,
    /// The record of the run in flight. Empty between runs, and the guard `/session delete` reads to
    /// refuse while a reply runs.
    run: RefCell<Option<RunWatch>>,
    /// The prompt receipt of the last run, for `/receipt`.
    receipt: RefCell<Option<PromptReceipt>>,
    /// Set by a `/reload` that ran while a turn held the chat: the run keeps the agent, so the
    /// full rebuild (agent, tools, MCP servers) waits for the turn to end.
    pending_reload: Cell<bool>,
    /// Set while a pending reload includes a mid-turn `/reload`, so applying it starts the session again.
    reload_requested: Cell<bool>,
    /// The (plan, vibe, subagents) values the installed agent was built with. A failed reload puts the flags back to these.
    applied_flags: Cell<(bool, bool, bool)>,
    /// The profile a `/profile` run while a turn held the chat named, and whether the user picked it (a
    /// `printProfile` hand-off does not); the next reload switches to it.
    staged_profile: RefCell<Option<(String, bool)>>,
    /// The owner of the copy a `--fork` made, which removes it if the chat drops before its first
    /// turn. Last, so it drops after everything that writes the session.
    fork_copy: Option<frank_session::session::ForkCopyGuard>,
}

/// The settings a turn reads again at its start, when a settings file changed since the generation
/// read them. A key read from here takes effect on the next turn; nothing else in the chat is
/// rebuilt for it.
#[derive(Clone)]
struct NextTurn {
    compaction: CompactionSettings,
    /// `contextPromotion.enabled`: whether an overflow may move the chat to its row's promotion target.
    context_promotion: ContextPromotionSettings,
    handoff: frank_settings::handoff::HandoffSettings,
    /// `btw.historyTurns`: the earlier side-question exchanges a follow-up sees.
    btw: frank_settings::tool_tuning::BtwSettings,
    branch_summary: BranchSummarySettings,
    /// `session.titleMaxChars`: the length a `/name` or `/title` text is cut to.
    title_max_chars: usize,
    record_request_context: bool,
    /// `session.maxConsecutiveBadReplies`, `session.badReplyNudge` and `session.maxPauseContinuations`: the
    /// bad-reply cap and nudge and the pause cap each run uses.
    bad_reply: BadReplyPolicy,
    options: StreamOptions,
    /// The `loop.guard*` thresholds a model switch or a chain move builds the stream loop guard
    /// from, with the new row's level.
    loop_guard: frank_settings::loop_settings::LoopSettings,
    /// Whether a background job that settles while the chat is idle starts a wake turn.
    wake_on_completion: bool,
    /// The most wake turns a user's message does not stop at (0 means no cap).
    max_consecutive_wakes: u64,
    /// Whether a child that settles while the chat is idle starts a wake turn.
    wake_on_child: bool,
    /// `bash.runContextPermille`, the share of the model's window a `!` run's message may take.
    bash_run_permille: u64,
    /// `chat.requireEvidence`: whether a run whose reply names source files with no tool call or
    /// `file:line` citation is flagged.
    require_evidence: bool,
    /// The choices a session set at run time, which a reload or a session switch keeps.
    runtime: Runtime,
}

impl NextTurn {
    fn from_settings(
        settings: &frank_settings::Settings,
        fast_mode: bool,
        seat_cache_retention: Option<frank_types::CacheRetention>,
    ) -> Self {
        Self {
            compaction: settings.get::<CompactionSettings>().clone(),
            context_promotion: settings.get::<ContextPromotionSettings>().clone(),
            handoff: settings.get::<frank_settings::handoff::HandoffSettings>().clone(),
            btw: settings.get::<BtwSettings>().clone(),
            branch_summary: settings.get::<BranchSummarySettings>().clone(),
            title_max_chars: settings.get::<SessionSettings>().title_max_chars,
            record_request_context: settings.get::<SessionSettings>().record_request_context,
            bad_reply: {
                let session = settings.get::<SessionSettings>();
                BadReplyPolicy {
                    cap: session.max_consecutive_bad_replies,
                    // The nudge is bounded by the cap, so it needs one: with the cap at 0 it is off.
                    nudge: session.bad_reply_nudge && session.max_consecutive_bad_replies > 0,
                    pause_cap: session.max_pause_continuations,
                }
            },
            options: stream_options(settings, fast_mode, seat_cache_retention),
            loop_guard: settings.get::<frank_settings::loop_settings::LoopSettings>().clone(),
            wake_on_completion: settings.get::<BashSettings>().wake_on_completion,
            max_consecutive_wakes: settings.get::<BashSettings>().max_consecutive_wakes,
            wake_on_child: settings.get::<TaskSettings>().wake_on_completion,
            bash_run_permille: settings.get::<BashSettings>().run_context_permille,
            require_evidence: settings.get::<ChatSettings>().require_evidence,
            runtime: Runtime::default(),
        }
    }
}

/// What a chat holds across a reload and a session switch: the choices an RPC client set, and whether
/// a compaction's summary call is running. An unset choice leaves the setting's value.
#[derive(Debug, Clone, Copy, Default)]
struct Runtime {
    steering: Option<QueueMode>,
    follow_up: Option<QueueMode>,
    auto_compaction: Option<bool>,
    auto_retry: Option<bool>,
    compacting: bool,
}

/// Puts the choices `runtime` holds on `agent`, so a rebuilt agent keeps them.
fn apply_runtime(runtime: Runtime, agent: &Agent) {
    if let Some(mode) = runtime.steering {
        agent.set_steering_mode(mode);
    }
    if let Some(mode) = runtime.follow_up {
        agent.set_follow_up_mode(mode);
    }
    if let Some(on) = runtime.auto_retry {
        agent.set_retry_enabled(on);
    }
}

/// One run in flight: its record, the receipt of the prompt it was sent, and the last assistant
/// text its claim verdict reads.
struct RunWatch {
    record: RunRecord,
    receipt: PromptReceipt,
    last_text: Option<String>,
    /// The tool executions the run has made so far.
    tool_calls: usize,
    require_evidence: bool,
}

impl RunWatch {
    /// Moves the record to `phase` when the machine allows it. The phase it already records, and a
    /// transition the machine refuses, leave the record as it stands: an event the run does not
    /// model must not fail the run.
    fn advance_phase(&mut self, phase: Phase) {
        if self.record.phase() != phase {
            let _ = self.record.advance(phase);
        }
    }

    /// Folds a `task` call's result into one yield per child, reduced to that child's summary.
    fn fold_yields(&mut self, result: &frank_types::ToolResultMessage) {
        let Some(details) = &result.details else {
            return;
        };
        let Ok(task) = serde_json::from_value::<task::TaskDetails>(details.clone()) else {
            return;
        };
        for child in &task.results {
            if child.status == frank_lanes::children::ChildStatus::Running {
                continue;
            }
            let body = match &child.data {
                Some(data) => serde_json::json!({"result": {"data": data}}).to_string(),
                None => serde_json::json!({"result": {"text": child.output}}).to_string(),
            };
            self.record.fold_yield(child.id.as_str(), &body);
        }
    }
}

/// The lane spawner slot a chat's `task` tools share: one cell, held by the chat and by every
/// `Subagents` it builds.
type LaneSlot = Rc<RefCell<Option<Rc<dyn frank_lanes::children::LaneSpawner>>>>;

/// The tighter of `first` and `second`: `None` is unlimited, so the smaller `Some` wins and the
/// one that is set wins over `None`.
fn tighter<T: Ord>(first: Option<T>, second: Option<T>) -> Option<T> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}

impl Chat {
    /// The seat this chat's lane runs. A root is a session with no lane seat, so it is `None`.
    fn lane_seat(&self) -> Option<&str> {
        self.lane.as_ref()?.seat.as_deref()
    }

    /// The seat's prompt-cache lifetime at spawn, `None` for a root chat or a seat naming none.
    fn lane_cache_retention(&self) -> Option<frank_types::CacheRetention> {
        self.lane.as_ref()?.cache_retention
    }

    /// Makes this chat its session file's writer (`SessionManager::install`).
    pub fn install_session(&self) { self.session.borrow_mut().install(); }
}

/// The part of a lane's spec a rebuild reads back: the seat it runs, its depth, the `context`
/// its spawning `task` call shared, and the delegation level its parent capped it at.
#[derive(Clone)]
struct LaneRun {
    /// The lane's own folder id from `LaneSpec::board`, `None` outside a lane.
    lane_id: Option<String>,
    seat: Option<String>,
    /// The seat's `mcp` list at spawn. `None` connects every plain server and only the frank rows
    /// `extension_tools` reach. A reload applies `mcp` and `mcp_exclude` even if the seat file is gone.
    mcp: Option<Vec<String>>,
    mcp_exclude: Vec<String>,
    /// The seat's `extensionTools` at spawn, `None` for a lane with no seat. A seat with no `mcp` list
    /// starts only the frank rows these grants reach, and a reload applies the same rule.
    extension_tools: Option<Vec<String>>,
    /// The seat's prompt-cache lifetime at spawn, applied on every build and reload.
    cache_retention: Option<frank_types::CacheRetention>,
    depth: u16,
    context: Option<String>,
    delegation_cap: Option<frank_types::Delegation>,
    /// Whether the lane may commit, the write grant its shell refusal is built from. Its `READY <sha>`
    can_write: bool,
    gate_handoff: bool,
    /// Whether this lane is a result check's box, see `LaneSpec::result_check`.
    result_check: bool,
    /// The owning chat's approval journal, see `LaneSpec::approval_target`.
    approval_target: Option<frank_lanes::children::ApprovalTarget>,
    /// The name the lane's approval tickets are asked under, see `LaneSpec::requester`.
    requester: String,
    /// The commit the lane's worktree started at, see `LaneSpec::start_head`.
    start_head: Option<String>,
    /// The daemon's lane folder, see `LaneSpec::lane_folder`.
    lane_folder: Option<PathBuf>,
}

