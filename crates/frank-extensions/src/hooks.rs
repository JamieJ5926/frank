//! The hook lists an agent runs, and the table that tells which agent a nested call belongs to.
//!
//! A call hook and a stop hook run marked with the agent they belong to. While one runs, that
//! agent is on the scope stack, so a request an extension sends without a `parentToolCallId` is
//! attributed to it (Extension Wire Contract 2.1). The table maps each tool-call id to the agent
//! that made it, so a request that names a parent resolves to that agent (contract 2.5).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use frank_agent::hooks::command::{
    CommandHandler, Handler, HandlerOutcome, HookRunner, hook_command,
};
use frank_agent::hooks::discovery::{discover_roots, read_disabled};
use frank_agent::hooks::matcher::{Matcher, MatcherGroup};
use frank_agent::hooks::{
    AfterVerdict, CallHooks, HookBus, HookVerdict, Hooks, SessionHooks, StopHooks, StopVerdict,
    StopView, file_hooks,
};
use frank_proc::shell_quote;
use frank_tool_trait::types::{AgentToolResult, BoxFuture};
use frank_types::ToolCall;
use frank_types::hook::{HookEvent, HookOutcome, HookRequest};
use frank_panel_wire::{HookInfo, HookRun};
use tokio_util::sync::CancellationToken;

use crate::extension::Registry;
use frank_tool_api::alias_map;
use frank_loader::plugins::PluginHook;

pub use frank_agent::approvals::{Ticket, TicketSource, TicketStatus, TicketStore};
pub use frank_agent::safety_gate::{
    ApprovalNotice, ApprovalSender, DenyPolicy, GateConfig, PermissionEffect,
    PermissionRequestHook, SafetyGate,
};

/// How many tool calls of `session_id` wait for an approval verdict.
pub fn approvals_waiting(session_id: &str) -> usize {
    frank_agent::pending_approval::waiting(session_id)
}

/// The agent id of a chat's own agent: the main agent, or the lane a daemon runs.
pub const ROOT: usize = 0;

/// The hooks running now, innermost last. Each entry has a ticket, so a finished hook removes its
/// own entry even when hooks overlap.
#[derive(Default)]
pub struct ScopeStack {
    last_ticket: u64,
    live: Vec<(u64, usize)>,
}

pub type Scopes = Arc<Mutex<ScopeStack>>;

struct Entered {
    scopes: Scopes,
    ticket: u64,
}

fn enter(scopes: &Scopes, agent: usize) -> Entered {
    let mut stack = scopes.lock().unwrap_or_else(PoisonError::into_inner);
    stack.last_ticket += 1;
    let ticket = stack.last_ticket;
    stack.live.push((ticket, agent));
    Entered {
        scopes: Arc::clone(scopes),
        ticket,
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let mut stack = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        stack.live.retain(|(ticket, _)| *ticket != self.ticket);
    }
}

struct ScopedCall {
    inner: Arc<dyn CallHooks>,
    agent: usize,
    scopes: Scopes,
}

impl CallHooks for ScopedCall {
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        let entered = enter(&self.scopes, self.agent);
        Box::pin(async move {
            let _entered = entered;
            self.inner.before(call, parent, cancel).await
        })
    }

    fn after<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        result: &'a AgentToolResult,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        let entered = enter(&self.scopes, self.agent);
        Box::pin(async move {
            let _entered = entered;
            self.inner.after(call, parent, result, cancel).await
        })
    }
}

struct ScopedStop {
    inner: Arc<dyn StopHooks>,
    agent: usize,
    scopes: Scopes,
}

impl StopHooks for ScopedStop {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        let entered = enter(&self.scopes, self.agent);
        Box::pin(async move {
            let _entered = entered;
            self.inner.turn_stopping(end, cancel).await
        })
    }
}

/// `hooks` with each call and stop hook marked as running for `agent`. Session hooks are not
/// per-agent and pass through unchanged.
pub fn scoped(hooks: Hooks, agent: usize, scopes: &Scopes) -> Hooks {
    Hooks {
        call: hooks
            .call
            .iter()
            .map(|inner| {
                Arc::new(ScopedCall {
                    inner: Arc::clone(inner),
                    agent,
                    scopes: Arc::clone(scopes),
                }) as Arc<dyn CallHooks>
            })
            .collect(),
        stop: hooks
            .stop
            .iter()
            .map(|inner| {
                Arc::new(ScopedStop {
                    inner: Arc::clone(inner),
                    agent,
                    scopes: Arc::clone(scopes),
                }) as Arc<dyn StopHooks>
            })
            .collect(),
        session: hooks.session,
        request: hooks.request,
    }
}

/// The file hooks for this run: discovered, mounted on one bus, scoped by the caller as before.
/// The working directory is a hook root only for a trusted project that carries a project config
/// directory: `trust::resolve` calls a project with nothing to trust trusted, so a checkout with a
/// bare `hooks/` folder and no `.frank/` would otherwise run its scripts with no decision behind
/// them. Under a zero hook budget (`--offline`, `--no-tools`) there is no extension registry, so no
/// file hook is mounted. `project_config_dir` is the app config's project directory name, taken from
/// the Setup the caller holds so a lane build does not parse the app config again. `root` is the
/// session root the trust decision was made for.
#[allow(clippy::too_many_arguments)]
pub fn compiled(
    registry: &Registry,
    agent_dir: &Path,
    session: &str,
    project_dir: &Path,
    trusted: bool,
    project_config_dir: &str,
    plugins: &[PluginHook],
    extra_roots: &[String],
) -> Hooks {
    if registry.hook_timeout.is_zero() {
        return Hooks::default();
    }
    let roots = hook_roots(
        agent_dir,
        project_dir,
        trusted,
        project_root(project_dir, trusted, project_config_dir),
        extra_roots,
    );
    let disabled = read_disabled(agent_dir);
    let found = discover_roots(&roots);
    // The TypeScript runner is staged on demand, so only a project with a `.ts` or `.js` hook asks for it.
    let runner = if found.iter().any(|hook| needs_runner(&hook.path)) {
        registry.hook_runner()
    } else {
        None
    };
    let mut bus = HookBus::new(session)
        .with_disabled(Arc::new(disabled))
        .with_alias(alias_map::alias);
    let extension = registry.declared_hooks();
    let mut declared: Vec<Declared> = Vec::new();
    for hook in found {
        let command = hook_command_for(runner.as_ref(), &hook.path);
        let file = hook.path.to_string_lossy().into_owned();
        let key = unique_key(&extension, &declared, &hook.name, hook.event, &file);
        declared.push(Declared {
            key: key.clone(),
            file,
            http: false,
            guards: hook.matcher.pattern().to_owned(),
        });
        let handler = CommandHandler::named(
            hook.name,
            command,
            registry.hook_timeout,
            registry.hook_max_output_bytes,
            registry.hook_poll,
        );
        bus.add(
            MatcherGroup::new(hook.event, vec![hook.matcher]),
            Arc::new(Recorded {
                inner: handler,
                key,
                event: hook.event,
            }),
        );
    }
    for hook in plugins {
        let key = unique_key(&extension, &declared, &hook.name, hook.event, &hook.command);
        declared.push(Declared {
            key: key.clone(),
            file: hook.command.clone(),
            http: false,
            guards: hook.matcher.clone(),
        });
        let handler = CommandHandler::named(
            hook.name.clone(),
            hook.command.clone(),
            registry.hook_timeout,
            registry.hook_max_output_bytes,
            registry.hook_poll,
        );
        bus.add(
            MatcherGroup::new(hook.event, vec![Matcher::new(hook.matcher.clone())]),
            Arc::new(Recorded {
                inner: handler,
                key,
                event: hook.event,
            }),
        );
    }
    Tally::shared().declare_files(declared);
    file_hooks(Arc::new(bus))
}

/// The key a hook's counts live under: its name and event. A hook that comes after an extension hook
/// or another file hook with the same name and event is keyed by its file (or plugin command)
/// instead, so keys stay unique across both lists the tally holds.
fn unique_key(
    extension: &[Declared],
    declared: &[Declared],
    name: &str,
    event: HookEvent,
    file: &str,
) -> Key {
    let key = Key::new(name, event);
    if extension.iter().chain(declared).any(|row| row.key == key) {
        Key::new(file, event)
    } else {
        key
    }
}

/// A file or plugin hook's handler. It runs the inner command and records each run in the tally
/// under `key`, with the same outcome mapping the extension recorder uses.
struct Recorded {
    inner: CommandHandler,
    key: Key,
    event: HookEvent,
}

impl Handler for Recorded {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn handle(&self, request: &HookRequest) -> HandlerOutcome {
        self.handle_with(request, &CancellationToken::new())
    }

    fn handle_with(&self, request: &HookRequest, cancel: &CancellationToken) -> HandlerOutcome {
        let started = Instant::now();
        let answer = self.inner.handle_with(request, cancel);
        if cancel.is_cancelled() {
            return answer;
        }
        let elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        let (outcome, reason) = match &answer {
            HandlerOutcome::Output(output) => self.event.judge(output),
            HandlerOutcome::NoOutput => (HookOutcome::Allowed, None),
            HandlerOutcome::Failed { .. } => (HookOutcome::Failed, None),
            HandlerOutcome::TimedOut { .. } => (HookOutcome::TimedOut, None),
        };
        let timed_out = matches!(answer, HandlerOutcome::TimedOut { .. });
        Tally::shared().record(
            self.key.clone(),
            HookRun {
                outcome,
                reason,
                elapsed_ms,
                at_ms: frank_types::now_ms(),
            },
            timed_out,
        );
        answer
    }
}

/// The agent directory, the project root when there is one, then each configured extra root
/// (`~/`-expanded, a relative one taken against the session root). A root inside the session root
/// is the project's own and mounts only when the project is trusted, like the session-root hook
/// root. The session root decides, not the process cwd: the trust decision was made for it.
fn hook_roots(
    agent_dir: &Path,
    project_dir: &Path,
    trusted: bool,
    project: Option<PathBuf>,
    extra: &[String],
) -> Vec<PathBuf> {
    let mut roots = vec![agent_dir.to_path_buf()];
    roots.extend(project);
    roots.extend(
        extra
            .iter()
            .filter_map(|entry| frank_fs::path_utils::resolve_to_cwd(entry, project_dir).ok())
            .filter(|resolved| trusted || !resolved.starts_with(project_dir)),
    );
    roots
}

/// The session root as a hook root, only when the project is trusted and has a project config
/// directory there. Without one, trust came from the "nothing to trust here" rule rather than a
/// decision. The session root decides, not the process cwd: the trust decision was made for it.
fn project_root(project_dir: &Path, trusted: bool, config_dir: &str) -> Option<PathBuf> {
    if !trusted {
        return None;
    }
    project_dir.join(config_dir).is_dir().then_some(project_dir.to_path_buf())
}

/// The command that runs one hook file. Without a runner, a TypeScript or JavaScript hook cannot
/// run, so its command fails with a report and the turn goes on without its verdict.
fn hook_command_for(runner: Option<&HookRunner>, path: &Path) -> String {
    match runner {
        Some(runner) => hook_command(runner, path),
        None if needs_runner(path) => {
            let report = format!(
                "frank: hook {} needs the TypeScript hook runner, which was not found",
                path.display()
            );
            format!("echo {} >&2; exit 1", shell_quote(&report))
        }
        None => format!("sh {}", shell_quote(&path.to_string_lossy())),
    }
}

/// Whether a hook file runs through the TypeScript runner: a `.ts` or `.js` file.
fn needs_runner(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("ts" | "js")
    )
}

/// `compiled`, then `remote`, each list in its own order.
pub fn merge(compiled: Hooks, remote: Hooks) -> Hooks {
    Hooks {
        call: compiled
            .call
            .iter()
            .chain(remote.call.iter())
            .cloned()
            .collect(),
        stop: compiled
            .stop
            .iter()
            .chain(remote.stop.iter())
            .cloned()
            .collect(),
        session: compiled
            .session
            .iter()
            .chain(remote.session.iter())
            .cloned()
            .collect(),
        request: compiled
            .request
            .iter()
            .chain(remote.request.iter())
            .cloned()
            .collect(),
    }
}

/// `hooks` with `gate` after its call hooks, so the gate judges the args that will run. A
/// `PreToolUse` rewrite continues the chain with the new args (agent_loop's `run_ready`), so a gate
/// that ran first would judge args a later hook replaced.
pub fn with_gate(hooks: Hooks, gate: Option<Arc<dyn CallHooks>>) -> Hooks {
    let Some(gate) = gate else {
        return hooks;
    };
    Hooks {
        call: hooks
            .call
            .iter()
            .cloned()
            .chain(std::iter::once(gate))
            .collect(),
        stop: hooks.stop,
        session: hooks.session,
        request: hooks.request,
    }
}

/// What the host knows about one agent's tools: the names it was offered, and whether it may make
/// host-tool calls at all (contract 2.5, `extensionHostTools`).
pub struct Caller {
    pub offered: HashSet<String>,
    pub host_tools: bool,
}

/// The agent of one chat, the main agent or a lane, with the tool-call ids it made. Each chat
/// owns one table: a child is a lane of its own, with its own table and its own root.
#[derive(Default)]
pub struct Callers {
    agents: RefCell<HashMap<usize, Caller>>,
    owners: RefCell<HashMap<String, usize>>,
    nested: RefCell<HashMap<String, u64>>,
    notices: RefCell<Vec<String>>,
    scopes: Scopes,
    /// The safety gate every call of this chat runs through.
    gate: RefCell<Option<Arc<dyn CallHooks>>>,
    /// The file hooks' session list. `Chat` runs it before the extensions' session hooks, because
    /// the agent loop never reads `Hooks::session`.
    files: RefCell<Arc<[Arc<dyn SessionHooks>]>>,
    /// The lane seat's own hooks: its call, stop and session hooks. Kept apart from `files`, so a
    /// rebuild that replaces `files` leaves them in place.
    role: RefCell<Hooks>,
}

impl Callers {
    /// Stores the chat's safety gate, which `with_gate` puts after the call hooks of the main agent
    /// and of every child.
    pub fn set_gate(&self, gate: Arc<dyn CallHooks>) {
        *self.gate.borrow_mut() = Some(gate);
    }

    /// The chat's safety gate, `None` before the chat built one.
    pub fn gate(&self) -> Option<Arc<dyn CallHooks>> {
        self.gate.borrow().clone()
    }

    /// Replaces the compiled file hooks' session list. A rebuild calls it with the new compiled
    /// list; the role's hooks stay in `role`.
    pub fn set_files(&self, files: Arc<[Arc<dyn SessionHooks>]>) {
        *self.files.borrow_mut() = files;
    }

    /// Stores the lane seat's own hooks. A rebuild does not replace them, so `role` keeps them.
    pub fn set_role(&self, hooks: Hooks) {
        *self.role.borrow_mut() = hooks;
    }

    /// The lane seat's own hooks, empty before a seat stored some. Each list is a shared handle to
    /// the stored one.
    pub fn role(&self) -> Hooks {
        let role = self.role.borrow();
        Hooks {
            call: Arc::clone(&role.call),
            stop: Arc::clone(&role.stop),
            session: Arc::clone(&role.session),
            request: Arc::clone(&role.request),
        }
    }

    /// The file hooks' session list followed by the role's session hooks, so session start and
    /// prompt submit and session end run both. Empty before the chat built one and when no seat stored hooks.
    pub fn files(&self) -> Arc<[Arc<dyn SessionHooks>]> {
        let files = self.files.borrow();
        let role = self.role.borrow();
        files.iter().chain(role.session.iter()).cloned().collect()
    }

    /// Replaces the main agent's record. A rebuild calls it with the names the new agent offers.
    pub fn set_root(&self, caller: Caller) {
        self.agents.borrow_mut().insert(ROOT, caller);
    }

    pub fn scopes(&self) -> Scopes {
        Arc::clone(&self.scopes)
    }

    /// The agent a request belongs to: the agent that made `parent` when it names one, else the
    /// agent whose hook is running, else the main agent.
    pub fn owner(&self, parent: Option<&str>) -> usize {
        match parent {
            Some(parent) => self.owners.borrow().get(parent).copied().unwrap_or(ROOT),
            None => {
                let stack = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
                stack.live.last().map_or(ROOT, |(_, agent)| *agent)
            }
        }
    }

    /// Records that `agent` made the tool call `call_id`.
    pub fn own(&self, call_id: &str, agent: usize) {
        self.owners.borrow_mut().insert(call_id.to_owned(), agent);
    }

    /// The id of the next nested call under `parent`, `<parent>/<n>` with `n` from 1, recorded as
    /// made by `agent`.
    pub fn nested_id(&self, parent: &str, agent: usize) -> String {
        let id = {
            let mut nested = self.nested.borrow_mut();
            let counter = nested.entry(parent.to_owned()).or_insert(0);
            *counter += 1;
            format!("{parent}/{counter}")
        };
        self.own(&id, agent);
        id
    }

    /// Queues `message` for the chat to show once its current run ends.
    pub fn notice(&self, message: String) {
        self.notices.borrow_mut().push(message);
    }

    /// The messages queued since the last call, drained.
    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut self.notices.borrow_mut())
    }

    /// Forgets the nested calls made under each outer call. A chat calls it when its work ends,
    /// when every outer call has settled.
    pub fn settle(&self) {
        let parents: Vec<String> = self
            .nested
            .borrow_mut()
            .drain()
            .map(|(parent, _)| parent)
            .collect();
        if parents.is_empty() {
            return;
        }
        self.owners.borrow_mut().retain(|call_id, _| {
            !parents.iter().any(|parent| {
                call_id
                    .strip_prefix(parent.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        });
    }

    /// Whether `agent` may make host-tool calls, or `None` when the agent is gone.
    pub fn host_tools(&self, agent: usize) -> Option<bool> {
        self.agents
            .borrow()
            .get(&agent)
            .map(|caller| caller.host_tools)
    }

    pub fn offers(&self, agent: usize, name: &str) -> bool {
        self.agents
            .borrow()
            .get(&agent)
            .is_some_and(|caller| caller.offered.contains(name))
    }
}

/// One hook an extension declared, as the panel names it.
#[derive(Clone, PartialEq, Eq)]
pub struct Declared {
    pub key: Key,
    /// The row's launch command, or its URL for an HTTP row.
    pub file: String,
    /// Whether `file` is an HTTP endpoint rather than a program.
    pub http: bool,
    /// Every event the row declares, which is what its hooks stand in front of.
    pub guards: String,
}

/// The extension and event a hook run belongs to.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub ext: String,
    pub event: HookEvent,
}

impl Key {
    pub fn new(ext: &str, event: HookEvent) -> Self {
        Self {
            ext: ext.to_owned(),
            event,
        }
    }
}

#[derive(Clone, Default)]
struct Counts {
    fired: u64,
    refused: u64,
    timed_out: u64,
    last: Option<HookRun>,
}

/// The hooks the connected extensions and the file hooks declare, and what each has done this process.
///
/// The registry declares its hooks when it opens and on every reload; the dispatch path records
/// each run; the panel reads [`Tally::rows`]. Drawing therefore never waits on a hook, and the
/// panel document needs no chat handle to describe them.
#[derive(Default)]
pub struct Tally {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    declared: Vec<Declared>,
    files: Vec<Declared>,
    counts: std::collections::BTreeMap<Key, Counts>,
}

impl State {
    /// Drops the counts of every key that no declared hook or file hook still has.
    fn settle(&mut self) {
        let State {
            declared,
            files,
            counts,
        } = self;
        counts.retain(|key, _| {
            declared
                .iter()
                .chain(files.iter())
                .any(|row| row.key == *key)
        });
    }
}

impl Tally {
    pub fn shared() -> &'static Tally {
        static SHARED: std::sync::LazyLock<Tally> = std::sync::LazyLock::new(Tally::default);
        &SHARED
    }

    /// Replaces the declared hooks. A reload declares the rows the new generation connected, and a
    /// row that is gone takes its counts with it.
    pub fn declare(&self, declared: Vec<Declared>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.declared = declared;
        state.settle();
    }

    /// Replaces the file hooks the last compile found. A file hook that is gone takes its counts.
    pub fn declare_files(&self, declared: Vec<Declared>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.files = declared;
        state.settle();
    }

    /// Records one run of `key`. A refusal is counted in `refused`, a run that `timed_out` in
    /// `timed_out` (also when the timeout refused the call); every run replaces `last`.
    pub fn record(&self, key: Key, run: HookRun, timed_out: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let row = state.counts.entry(key).or_default();
        row.fired += 1;
        if run.outcome == HookOutcome::Refused {
            row.refused += 1;
        }
        if timed_out {
            row.timed_out += 1;
        }
        row.last = Some(run);
    }

    /// Every declared hook in band order, pre hooks first, then post hooks, then the rest, each
    /// band by name and event. A hook that never fired carries no `last`.
    pub fn rows(&self) -> Vec<HookInfo> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut rows: Vec<HookInfo> = state
            .declared
            .iter()
            .chain(&state.files)
            .map(|declared| {
                let found = state.counts.get(&declared.key);
                HookInfo {
                    name: declared.key.ext.clone(),
                    event: declared.key.event,
                    file: declared.file.clone(),
                    http: declared.http,
                    guards: declared.guards.clone(),
                    fired: found.map_or(0, |row| row.fired),
                    refused: found.map_or(0, |row| row.refused),
                    timed_out: Some(found.map_or(0, |row| row.timed_out)),
                    last: found.and_then(|row| row.last.clone()),
                    enabled: None,
                    lane_id: None,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            a.event
                .band()
                .cmp(&b.event.band())
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.event.to_string().cmp(&b.event.to_string()))
        });
        rows
    }
}

