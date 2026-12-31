//! The runtime the stdio dispatch and the daemon wire serve. `frank-runtime`'s `Chat` implements
//! [`RpcChat`] in `frank_runtime::rpc_port`, so this crate names no runtime type: an answer only the
//! coding side can build comes back as a `serde_json::Value`, and the enums and small records the
//! dispatch matches on are copied here with the same variants and fields.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Result;
use frank_ext_wire::ext::{CommandReply, CommandSpec};
use frank_panel_wire::ExtensionsView;
use frank_types::{AgentEvent, Call, ImageContent, InputModality, Message, PromptSource, Rates, ThinkingLevel};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::freeze::Freeze;
use crate::protocol::{RpcCompaction, RpcHandoff, RpcModel};

/// The model a session runs and the level it runs at, as the `/model` picker lists a catalog row.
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

/// What a `/model` reference resolves against: every catalog row, and the `models.toml` rows the
/// load left out.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCatalog {
    pub rows: Vec<ModelChoice>,
    pub skipped: Vec<SkippedChoice>,
}

/// One left-out `models.toml` row, as the mirror's `skippedModels` carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedChoice {
    /// The `models.toml` on the daemon's machine.
    pub path: PathBuf,
    pub index: usize,
    pub provider: Option<String>,
    pub id: Option<String>,
    pub reason: String,
}

/// Which way a cycle key steps a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CycleDirection {
    #[default]
    Forward,
    Backward,
}

/// What a model cycle did.
#[derive(Debug)]
pub enum ModelCycle {
    /// The chat switched to the next row. `warning` is that row's catalog warning.
    Switched { warning: Option<String> },
    /// `enabledModels` leaves fewer than two rows, so nothing changed.
    OneScoped,
    /// Every catalog row is offered and there are fewer than two, so nothing changed.
    OneAvailable,
}

/// What a move to another entry hands back: the text of the user message navigated to, for the
/// input box, and `None` for any other entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Navigated {
    pub editor_text: Option<String>,
}

/// The profile a chat resolved, as `/profile` prints it: its name, its `[models]` and
/// `[playbooks]` rows, the model that wins for every role under it, and any loader diagnostic such
/// as a name with no folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileReport {
    pub name: String,
    pub rows: Vec<String>,
    #[serde(default)]
    pub roles: Vec<RoleModel>,
    pub diagnostics: Vec<String>,
}

/// One role's winning model under a profile. `source` says which level supplies it: `profile`,
/// `seat`, `modelRoles @alias`, `modelRoles <role>` (the fallback when the role names no entry)
/// or `defaultModel`. The last two are the fallbacks a profile row replaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleModel {
    pub role: String,
    pub model: String,
    pub source: String,
}

/// Why a session has nothing to compact. The text is one plain sentence for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NothingToCompact {
    /// Even a forced cut would leave no message to summarise.
    TooFewMessages,
    /// There are messages to summarise, but all of them are in the recent part a compaction keeps.
    KeptTail,
}

impl NothingToCompact {
    /// The reason a daemon's refusal text names, when it is one of these. The daemon sends a refusal
    /// as its message alone, so the client reads the reason back from that text.
    pub fn from_error_text(text: &str) -> Option<Self> {
        [Self::TooFewMessages, Self::KeptTail].into_iter().find(|reason| reason.to_string() == text)
    }
}

impl fmt::Display for NothingToCompact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooFewMessages => "nothing to compact, because there are too few messages to summarise",
            Self::KeptTail => "nothing to compact, because every message not yet summarised is in the recent part a compaction keeps",
        })
    }
}

/// Why a compaction made no summary. `Failed` carries the underlying error's text.
#[derive(Debug)]
pub enum CompactError {
    Nothing(NothingToCompact),
    Already,
    Cancelled,
    Failed(String),
}

/// Why a `/tree` move made no move. `Failed` carries the underlying error's text.
#[derive(Debug)]
pub enum TreeError {
    Cancelled,
    Failed(String),
}

/// The compaction that ran after a run failed. The run itself finished and was saved.
pub const COMPACTION_FAILED_PREFIX: &str = "Auto-compaction failed: ";
#[derive(Debug, Clone)]
pub struct CompactionFailed(pub String);
impl CompactionFailed {
    pub fn from_error_text(text: &str) -> Option<Self> { text.strip_prefix(COMPACTION_FAILED_PREFIX).map(|t| Self(t.to_owned())) }
    pub fn is_notice(error: &Option<String>) -> bool { error.as_deref().is_some_and(|t| Self::from_error_text(t).is_some()) }
}
impl fmt::Display for CompactionFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{COMPACTION_FAILED_PREFIX}{}", self.0) }
}

/// A list the mirror carries the newest run of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptView {
    /// `history`.
    Messages,
    /// The branch's entries that are not messages.
    Control,
    /// The branch's `todo` and `task` tool results, which the rosters fold.
    Roster,
    /// `tree`.
    Tree,
    /// `branch_messages`.
    Branch,
    /// The `/fork` picker's `{id, text}` rows, one per user message.
    Forks,
}

/// The session runtime one stdio command runs against.
pub trait RpcChat {
    fn history(&self) -> Result<Vec<Message>>;
    /// The length of `history`, read without holding the caller's thread. The future borrows nothing
    /// from the chat, so a caller can give its hold up while the read runs.
    fn message_count(&self) -> impl Future<Output = Result<usize>> + use<Self>;
    /// `history`, read without holding the caller's thread. The future borrows nothing from the chat.
    fn history_read(&self) -> impl Future<Output = Result<Vec<Message>>> + use<Self>;
    fn branch_messages(&self) -> Result<Vec<Message>>;
    /// The items of each of `views` from the index `first` answers, given the view's place in
    /// `views` and the serialized length of every item, oldest first. Only those items are built,
    /// and an entry several runs hold is read once.
    fn transcript_tails(
        &self,
        views: &[TranscriptView],
        first: &mut dyn FnMut(usize, &[usize]) -> usize,
    ) -> Result<Vec<Vec<Value>>>;
    /// Whether a round Frank started is open on the branch at `at_ms`, in Unix milliseconds.
    fn round_open_at(&self, at_ms: i64) -> Result<bool>;
    /// Every session entry as its JSON. Each entry carries its `id` at the top level. Read like
    /// `history_read`.
    fn tree(&self) -> impl Future<Output = Result<Vec<Value>>> + use<Self>;
    fn control_entries(&self) -> Result<Vec<Value>>;
    /// The earliest timestamp among the branch's context heads, from the loaded session.
    fn branch_message_floor_ms(&self) -> Option<i64>;
    fn leaf_id(&self) -> Option<String>;
    fn leaf_seq(&self) -> Option<usize>;
    fn leaves_messages(&self, id: &str) -> Result<bool>;
    fn last_call(&self) -> Result<Option<Call>>;
    fn receipt(&self) -> Result<Value>;
    fn tombstones(&self) -> Vec<Value>;
    fn fork_at(&self, seq: usize) -> Result<Value>;
    fn rewind(&self, turns: usize) -> Result<Value>;
    /// Puts back the files the last turn's edit and write calls changed, or, with `redo` or after an undo, the
    /// turn's versions. Answers `redone` and `lines`, one line per file.
    fn undo(&self, redo: bool) -> impl Future<Output = Result<Value>>;
    fn navigate(&self, id: &str) -> impl Future<Output = Result<Navigated>>;
    fn navigate_summarized(
        &self,
        id: &str,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<Navigated, TreeError>>;
    fn compact(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<RpcCompaction, CompactError>>;
    fn handoff(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<RpcHandoff, CompactError>>;
    fn run_bash(
        &self,
        command: &str,
        exclude_from_context: bool,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<Value>>;
    fn btw(
        &self,
        question: &str,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<String>>;
    fn share_page(&self) -> impl Future<Output = Result<Value>>;
    fn hook_rows(&self) -> Result<Value>;

    fn model_row(&self) -> RpcModel;
    fn model_id(&self) -> String;
    fn provider(&self) -> String;
    fn thinking(&self) -> (bool, ThinkingLevel);
    fn available_thinking_levels(&self) -> Vec<ThinkingLevel>;
    fn steering_mode(&self) -> &'static str;
    fn follow_up_mode(&self) -> &'static str;
    fn is_compacting(&self) -> bool;
    /// Whether a turn's run is in progress on this chat, so a steer has a loop to drain it.
    fn turn_running(&self) -> bool;
    fn auto_compaction_enabled(&self) -> bool;
    fn session_file(&self) -> Option<PathBuf>;
    fn session_id(&self) -> Option<String>;
    fn session_name(&self) -> Option<String>;
    fn parent_session(&self) -> Option<String>;
    fn approval_session(&self) -> String;
    fn session_dir(&self) -> &Path;
    fn sessions(&self, all_projects: bool) -> impl Future<Output = Result<Vec<Value>>>;
    fn pending_message_count(&self) -> usize;
    fn mirror_max_bytes(&self) -> usize;
    fn chain(&self) -> Option<String>;
    fn context_window(&self) -> Option<u64>;
    fn plan_on(&self) -> bool;
    fn advisor_on(&self) -> bool;
    fn reload_pending(&self) -> bool;
    /// Rebuilds the tool surface a `/plan` toggle staged, between turns (the outside chat's pre-send step).
    fn apply_plan_toggle(&self) -> impl Future<Output = Result<()>>;
    fn vibe_on(&self) -> bool;
    fn fast_on(&self) -> bool;
    fn subagents_on(&self) -> bool;
    /// The `goal` object the mirror carries: `maxRounds`, `maxTurns`, `maxTokens`, `maxIdleRounds`, `doneCheck`, `doneCheckTimeoutSecs` and `backgroundWaitSecs`.
    fn goal_settings(&self) -> Value;
    fn goal_prompt(&self) -> Result<String>;
    fn record_goal_value(&self, record: &Value) -> Result<Value>;
    fn profile_report(&self) -> Result<Value>;
    fn job_summaries(&self) -> Vec<Value>;
    fn running_jobs(&self) -> usize;
    /// Running child agents plus running plain background jobs, services left out.
    fn running_work(&self) -> usize;
    /// The mirror's prompt templates, as `name`, `description`, `argumentHint` and `source`.
    fn template_rows(&self) -> Vec<Value>;
    /// The mirror's skills, as `name` and `description`.
    fn skill_rows(&self) -> Vec<Value>;
    /// The `get_commands` rows: extension commands, prompt templates, then skills.
    fn command_rows(&self, builtin: &[String]) -> Vec<Value>;
    fn extension_commands(&self, builtin: &[&str]) -> Vec<CommandSpec>;
    fn extensions_view(&self) -> Option<ExtensionsView>;
    fn magic_words(&self) -> Vec<String>;
    fn model_roles(&self) -> BTreeMap<String, String>;
    fn seat_roles(&self) -> Vec<String>;
    fn default_model(&self) -> Option<(&str, &str)>;
    fn catalog_models(&self) -> Result<ModelCatalog>;
    fn available_models(&self) -> Result<Vec<ModelChoice>>;
    fn thinking_cache_notes(&self) -> Result<BTreeMap<String, String>>;
    fn unknown_command(&self, text: &str) -> Option<String>;
    fn take_warnings(&self) -> Vec<String>;

    fn set_advisor(&self, on: bool);
    /// Shows, sets or lifts the directory the edit and write tools are limited to. Answers the limit in force afterwards.
    fn freeze(&self, op: Freeze) -> Result<Option<String>>;
    fn set_auto_compaction_enabled(&mut self, enabled: bool);
    fn set_auto_retry_enabled(&mut self, enabled: bool);
    /// Sets the level, clamped to what the model supports. Answers the level that took effect and the note its
    /// clamp raised, `None` when nothing was clamped. A reply that runs takes it at its next request.
    fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(ThinkingLevel, Option<String>)>;
    fn set_model(&self, selector: &str) -> impl Future<Output = Result<Option<String>>>;
    fn cycle_model(&self, direction: CycleDirection) -> impl Future<Output = Result<ModelCycle>>;
    /// Parses `mode` as `all` or `one-at-a-time`, and refuses any other word.
    fn set_steering_mode(&mut self, mode: &str) -> Result<()>;
    /// Parses `mode` as `all` or `one-at-a-time`, and refuses any other word.
    fn set_follow_up_mode(&mut self, mode: &str) -> Result<()>;
    fn set_plan(&mut self, on: bool) -> impl Future<Output = Result<()>>;
    fn set_vibe(&mut self, on: bool) -> impl Future<Output = Result<()>>;
    fn set_fast(&self, on: bool) -> impl Future<Output = Result<()>>;
    fn set_subagents(&mut self, on: bool) -> impl Future<Output = Result<()>>;
    fn set_profile(&mut self, name: &str, save: bool) -> impl Future<Output = Result<Value>>;
    /// Turns plan mode on or off while a turn holds the agent; the change applies before the next message.
    fn set_plan_running(&self, on: bool) -> Result<()>;
    /// Turns vibe mode on or off while a turn holds the agent; the change applies before the next message.
    fn set_vibe_running(&self, on: bool) -> Result<()>;
    /// Turns subagents on or off while a turn holds the agent; the change applies before the next message.
    fn set_subagents_running(&self, on: bool) -> Result<()>;
    /// Stages profile `name` while a turn holds the agent; the switch applies before the next message. Returns the reply `{profile, applied: false, warnings}`: the resolved profile and the resolver's diagnostics.
    fn set_profile_running(&self, name: &str, save: bool) -> Result<Value>;
    fn set_label(&self, id: &str, label: Option<&str>) -> Result<Option<String>>;
    fn set_session_name(&self, name: &str) -> Result<String>;
    fn set_session_title(&self, text: &str) -> Result<String>;
    fn reload(&mut self) -> impl Future<Output = Result<Value>>;
    fn reload_running(&self) -> Result<Value>;
    fn new_session(&mut self) -> impl Future<Output = Result<()>>;
    fn new_session_with_parent(&mut self, parent: &str) -> impl Future<Output = Result<()>>;
    fn switch_session(&mut self, session: &str) -> impl Future<Output = Result<()>>;
    fn delete_session(&mut self) -> impl Future<Output = Result<Vec<PathBuf>>>;
    /// The `/resume` picker's search: `{"query", "paths", "indexed"}`.
    fn search_session_files(
        &self,
        query: &str,
        all_projects: bool,
    ) -> impl Future<Output = Result<Value>>;
    /// The `/resume` picker's preview: `{"path", "lines", "hit"}`.
    fn preview_session_file(
        &self,
        path: &Path,
        query: Option<&str>,
    ) -> impl Future<Output = Result<Value>>;
    /// Renames the session file at `path` and returns the name it now carries.
    fn rename_session_file(&self, path: &Path, name: &str) -> Result<String>;
    /// Deletes the session file at `path` and returns the files removed.
    fn delete_session_file(&self, path: &Path) -> Result<Vec<PathBuf>>;
    fn clone_session(&self) -> Result<Option<PathBuf>>;
    /// Copies the active branch into a new session file without replacing the current session.
    fn copy_session(&self) -> Result<Option<PathBuf>>;
    fn fork(&self, id: &str) -> Result<Option<String>>;
    fn export(&self, output: Option<&Path>) -> Result<PathBuf>;
    fn promote_follow_up(&self) -> bool;
    /// Drops every queued message and returns the steering and follow-up texts it dropped.
    fn clear_queues(&self) -> (Vec<String>, Vec<String>);
    /// Drops the queued messages whose text is listed and returns the steering and follow-up texts it
    /// dropped.
    fn clear_queued(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>);
    /// Queues `text` as a steering message under `id` (the client's own id, when it sent one) and returns
    /// the id the message is queued under.
    fn steer_images(&self, text: &str, images: Vec<ImageContent>, force: bool, id: Option<&str>) -> Result<String>;
    /// Queues `text` as a follow-up and returns the new id it is queued under.
    fn follow_up_images(&self, text: &str, images: Vec<ImageContent>) -> Result<String>;
    /// Queues a hidden model note ahead of the next typed steer or follow-up.
    fn queue_typed_note(&self, _note: String) {}
    /// Drops hidden notes queued for a typed message that was refused.
    fn clear_typed_notes(&self) {}
    /// Drops the queued messages the ids name and returns the ids it dropped, steering then follow-up.
    fn clear_queued_ids(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>);
    fn send_images_from(
        &self,
        source: PromptSource,
        text: &str,
        images: Vec<ImageContent>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> impl Future<Output = Result<Option<CompactionFailed>>>;
    fn send_messages(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> impl Future<Output = Result<Option<CompactionFailed>>>;
    fn next_completion(&self) -> impl Future<Output = Vec<Message>>;
    fn run_extension_command(
        &self,
        name: &str,
        args: &str,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<CommandReply>>;
}
