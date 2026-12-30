use frank_session::session::ForkCopyGuard;
use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use frank_config::app::AppDoc;
use frank_rpc::commands::entries::RpcCommand;
use frank_rpc::commands::stdio::freeze::Freeze;
use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_rpc::port::{CompactError, CompactionFailed, RpcChat};
use frank_rpc::protocol::{DaemonStatus, RpcCompaction};
use frank_rpc::session::{read_only, run_turn, run_wake};
use frank_session::session::SessionEntry;
use frank_settings::Settings;
use frank_types::{ApprovalMode, ThinkingLevel};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// The settings, agent directory, working directory and app document a chat target resolves from.
#[derive(Debug, Clone)]
pub struct ChatEnv {
    pub settings: Settings,
    pub agent_dir: PathBuf,
    pub cwd: PathBuf,
    pub app: AppDoc,
}

/// The session choices a chat run starts with, and the overrides they come with.
#[derive(Debug, Clone, Copy)]
pub struct OpenFlags<'a> {
    pub no_session: bool,
    pub session: Option<&'a str>,
    pub fork: Option<&'a str>,
    pub session_id: Option<&'a str>,
    /// `-c`: continue the newest session. An outside chat passes it to the local leased opener,
    /// which opens the newest root session (or starts a new one when none exists); a daemon chat
    /// passes it to the daemon's open.
    pub continue_session: bool,
    pub name: Option<&'a str>,
    pub session_dir: Option<&'a Path>,
    pub overrides: &'a OpenOverrides,
}

/// The command line's overrides for one chat run, layered over the settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenOverrides {
    pub plan: bool,
    pub advisor: bool,
    pub approval_mode: Option<ApprovalMode>,
    pub enabled_models: Option<Vec<String>>,
    pub no_context_files: bool,
    pub no_skills: bool,
    pub no_prompt_templates: bool,
    pub no_themes: bool,
    pub no_extensions: bool,
    pub no_mcp: bool,
    pub offline: bool,
}

/// The copy a `--fork` the daemon opens starts from.
#[derive(Debug)]
pub struct ForkCopy {
    pub id: String,
    pub dir: PathBuf,
    pub copy: ForkCopyGuard,
}

/// The daemon a start brought up: its process id and socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub pid: u32,
    pub socket: PathBuf,
}

/// The in-process session an outside chat holds. A new or switched session needs it mutably, so it is
/// refused while a turn or a command borrows it.
pub type OutsideHandle = Rc<RefCell<dyn OutsideSession>>;

/// A session an outside-placement chat runs its turns on, in its own process.
pub trait OutsideSession {
    fn send<'a>(&'a self, source: frank_types::PromptSource, message: &'a str, images: Vec<frank_types::ImageContent>, token: &'a CancellationToken, on_event: &'a mut dyn FnMut(frank_types::AgentEvent)) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<CompactionFailed>>> + 'a>>;
    fn send_messages<'a>(&'a self, messages: Vec<frank_types::Message>, token: &'a CancellationToken, on_event: &'a mut dyn FnMut(frank_types::AgentEvent)) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<CompactionFailed>>> + 'a>>;
    fn next_completion<'a>(&'a self) -> Pin<Box<dyn Future<Output = Vec<frank_types::Message>> + 'a>>;
    fn session_id(&self) -> Option<String>;
    fn set_advisor(&self, on: bool);
    fn freeze(&self, op: Freeze) -> anyhow::Result<Option<String>>;
    fn set_plan(&self, on: bool) -> anyhow::Result<()>;
    fn reload_pending(&self) -> bool;
    fn plan_on(&self) -> bool;
    fn advisor_on(&self) -> bool;
    fn turn_running(&self) -> bool;
    /// Applies a staged `/plan` toggle by rebuilding the tool surface between turns.
    fn apply_plan_toggle<'a>(&'a self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>;
    fn history(&self) -> anyhow::Result<Vec<frank_types::Message>>;
    fn control_entries(&self) -> anyhow::Result<Vec<SessionEntry>>;
    fn steer_images(&self, text: &str, images: Vec<frank_types::ImageContent>, force: bool, id: Option<&str>) -> anyhow::Result<String>;
    fn follow_up_images(&self, text: &str, images: Vec<frank_types::ImageContent>) -> anyhow::Result<String>;
    fn clear_queued(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>);
    fn clear_queued_ids(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>);
    fn promote_follow_up(&self) -> bool;
    /// A command the daemon serves from a shared chat: `mirror` and the `/resume` picker's listing, search and preview.
    fn read<'a>(&'a self, command: RpcCommand) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + 'a>>;
    fn run_bash<'a>(&'a self, command: &'a str, exclude_from_context: bool, cancel: &'a CancellationToken) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + 'a>>;
    fn compact<'a>(&'a self, instructions: Option<&'a str>, cancel: &'a CancellationToken) -> Pin<Box<dyn Future<Output = Result<RpcCompaction, CompactError>> + 'a>>;
    fn set_model<'a>(&'a self, selector: &'a str) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<String>>> + 'a>>;
    fn set_thinking_level(&self, level: ThinkingLevel) -> anyhow::Result<(ThinkingLevel, Option<String>)>;
    fn new_session<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>;
    fn switch_session<'a>(&'a mut self, session: &'a str) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>;
    fn fork(&self, id: &str) -> anyhow::Result<Option<String>>;
    fn take_warnings(&self) -> Vec<String>;
}

impl<T: RpcChat> OutsideSession for T {
    fn send<'a>(&'a self, source: frank_types::PromptSource, message: &'a str, images: Vec<frank_types::ImageContent>, token: &'a CancellationToken, on_event: &'a mut dyn FnMut(frank_types::AgentEvent)) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<CompactionFailed>>> + 'a>> {
        Box::pin(run_turn(self, source, message, images, token, on_event))
    }
    fn send_messages<'a>(&'a self, messages: Vec<frank_types::Message>, token: &'a CancellationToken, on_event: &'a mut dyn FnMut(frank_types::AgentEvent)) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<CompactionFailed>>> + 'a>> {
        Box::pin(run_wake(self, messages, token, on_event))
    }
    fn next_completion<'a>(&'a self) -> Pin<Box<dyn Future<Output = Vec<frank_types::Message>> + 'a>> {
        Box::pin(async move { RpcChat::next_completion(self).await })
    }
    fn session_id(&self) -> Option<String> { RpcChat::session_id(self) }
    fn set_advisor(&self, on: bool) { RpcChat::set_advisor(self, on) }
    fn freeze(&self, op: Freeze) -> anyhow::Result<Option<String>> { RpcChat::freeze(self, op) }
    fn set_plan(&self, on: bool) -> anyhow::Result<()> { RpcChat::set_plan_running(self, on) }
    fn reload_pending(&self) -> bool { RpcChat::reload_pending(self) }
    fn plan_on(&self) -> bool { RpcChat::plan_on(self) }
    fn advisor_on(&self) -> bool { RpcChat::advisor_on(self) }
    fn turn_running(&self) -> bool { RpcChat::turn_running(self) }
    fn apply_plan_toggle<'a>(&'a self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> { Box::pin(async move { RpcChat::apply_plan_toggle(self).await }) }
    fn history(&self) -> anyhow::Result<Vec<frank_types::Message>> { RpcChat::history(self) }
    fn control_entries(&self) -> anyhow::Result<Vec<SessionEntry>> {
        RpcChat::control_entries(self)?.into_iter().map(|entry| Ok(serde_json::from_value(entry)?)).collect()
    }
    fn steer_images(&self, text: &str, images: Vec<frank_types::ImageContent>, force: bool, id: Option<&str>) -> anyhow::Result<String> {
        if !self.turn_running() { anyhow::bail!("no turn is running"); }
        if let Some(line) = RpcChat::unknown_command(self, text) { anyhow::bail!("{line}"); }
        RpcChat::steer_images(self, text, images, force, id)
    }
    fn follow_up_images(&self, text: &str, images: Vec<frank_types::ImageContent>) -> anyhow::Result<String> { RpcChat::follow_up_images(self, text, images) }
    fn clear_queued(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>) { RpcChat::clear_queued(self, steering, follow_up) }
    fn clear_queued_ids(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>) { RpcChat::clear_queued_ids(self, steering, follow_up) }
    fn promote_follow_up(&self) -> bool { RpcChat::promote_follow_up(self) }
    fn read<'a>(&'a self, command: RpcCommand) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + 'a>> {
        Box::pin(async move { Ok(read_only(self, "outside read", command).await?.unwrap_or(Value::Null)) })
    }
    fn run_bash<'a>(&'a self, command: &'a str, exclude_from_context: bool, cancel: &'a CancellationToken) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + 'a>> {
        Box::pin(async move { RpcChat::run_bash(self, command, exclude_from_context, cancel).await })
    }
    fn compact<'a>(&'a self, instructions: Option<&'a str>, cancel: &'a CancellationToken) -> Pin<Box<dyn Future<Output = Result<RpcCompaction, CompactError>> + 'a>> {
        Box::pin(async move { RpcChat::compact(self, instructions, cancel).await })
    }
    fn set_model<'a>(&'a self, selector: &'a str) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<String>>> + 'a>> {
        Box::pin(async move { RpcChat::set_model(self, selector).await })
    }
    fn set_thinking_level(&self, level: ThinkingLevel) -> anyhow::Result<(ThinkingLevel, Option<String>)> { RpcChat::set_thinking_level(self, level) }
    fn new_session<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> { Box::pin(async move { RpcChat::new_session(self).await }) }
    fn switch_session<'a>(&'a mut self, session: &'a str) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> { Box::pin(async move { RpcChat::switch_session(self, session).await }) }
    fn fork(&self, id: &str) -> anyhow::Result<Option<String>> { RpcChat::fork(self, id) }
    fn take_warnings(&self) -> Vec<String> { RpcChat::take_warnings(self) }
}

/// The runtime and daemon-spawn seam the chat calls through. Implemented by frank-cli in a later
/// unit; this crate names no runtime type.
pub trait ChatRuntime: Send + Sync + 'static {
    fn fork_for_daemon(
        &self,
        flag_dir: Option<PathBuf>,
        env_name: String,
        settings_dir: Option<String>,
        cwd: PathBuf,
        sessions_root: PathBuf,
        fork: String,
    ) -> anyhow::Result<ForkCopy>;
    fn names_session_file(&self, target: &str) -> bool;
    fn daemon_limits(&self, all: &Settings, agent_dir: &Path) -> Limits;
    fn read_change_note(&self, daemon_dir: &Path) -> Option<String>;
    fn start_due(&self, status: Option<&DaemonStatus>) -> bool;
    fn probe<'a>(
        &'a self,
        socket: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Option<DaemonStatus>> + Send + 'a>>;
    fn start_daemon<'a>(
        &'a self,
        paths: &'a DaemonPaths,
        limits: &'a Limits,
        wait: Duration,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Started>> + Send + 'a>>;
    /// Opens the session an outside chat runs its turns on. The future is not `Send`: the runtime
    /// `Chat` is not.
    fn open_outside<'a>(
        &'a self,
        env: &'a ChatEnv,
        cwd: &'a Path,
        model: Option<&'a str>,
        thinking: Option<frank_types::ThinkingLevel>,
        trust_override: Option<bool>,
        flags: &'a OpenFlags<'a>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<OutsideHandle>> + 'a>>;
}
