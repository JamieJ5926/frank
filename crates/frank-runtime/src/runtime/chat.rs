mod archive_sink; mod mcp; mod overflow; mod pre_reply; pub(super) mod prewalk; mod replies;
use overflow::{is_overflow_failure, recoverable_length};
pub(super) use archive_sink::install_archive_sink;

use serde_json::json;

use super::spend::SpendGate;
use super::setup_providers::{LoadedRules, read_rules};
use super::*;
use crate::lane_host::SessionServices;
use crate::overrides::ChatChoices;
use frank_loader::profile::DEFAULT_PROFILE;
use frank_tools_lanes::spawn_host::SpawnHost;
use frank_agent::hooks::{AfterVerdict, HookVerdict};
use frank_machine::host::HostSpec;
use frank_settings::tool_tuning::ReadToolSettings;
use frank_tool_trait::types::AgentToolResult;
use frank_tools::snapshot::{ChangeLog, TurnRecorder, Undone};
use frank_ai::catalog::{clamp_level, supported_levels};
use frank_session::session::ask::{AskList, AskRecord};
use frank_session::session::store::Role;
use frank_tool_api::todo::TodoPhase;
use frank_types::CustomMessage;

/// A queued message's text and images, as `Chat::queued_inputs` returns each queue.
type QueuedInputs = Vec<(String, Vec<frank_types::ImageContent>)>;

tokio::task_local! {
    /// The file changes of the turn this task runs. Unset outside a turn, so a call an extension or
    /// an eval cell makes, which `while_serving` runs beside the turn, is not recorded.
    static TURN_CHANGES: Arc<TurnChanges>;
}

/// What the `/undo` record of one turn needs to name the files a call is about to change.
struct TurnChanges {
    recorder: Arc<TurnRecorder>,
    cwd: PathBuf,
    /// The names of `edit` and `write`, each only when it runs on this machine: an ssh host's files
    /// cannot be read or restored from here.
    tools: Vec<&'static str>,
    conflicts: Arc<frank_tools::conflict::Conflicts>,
}

impl TurnChanges {
    /// The files `call` names, none for a tool that is not recorded.
    fn paths(&self, call: &ToolCall) -> Vec<PathBuf> {
        if !self.tools.contains(&call.name.as_str()) {
            return Vec::new();
        }
        let path = call.arguments.get("path").and_then(Value::as_str);
        if let Some(Ok(Some(target))) = path.map(frank_tools::conflict::parse_target) {
            let blocks: Vec<frank_tools::conflict::Block> = match target.id {
                Some(id) => self.conflicts.get(id).into_iter().collect(),
                None => self.conflicts.all(),
            };
            return blocks.into_iter().map(|block| block.path).collect();
        }
        // The edit tool reads a blank `anchor` or `input` beside `edits` as absent.
        let named: frank_types::JsonObject = ["path", "anchor", "input"]
            .into_iter()
            .filter_map(|key| Some((key, call.arguments.get(key)?)))
            .filter(|(_, value)| value.as_str().is_some_and(|text| !text.trim().is_empty()))
            .map(|(key, value)| (key.to_owned(), value.clone()))
            .collect();
        frank_archive::claim_check::written_paths(&call.name, &named)
            .iter()
            .filter_map(|path| resolve_to_cwd(path, &self.cwd).ok())
            .collect()
    }
}

/// Records what each `edit` and `write` call of a turn changes. It is the last call hook, so it reads
/// the files after an approval's wait and after a formatter hook ran.
struct RecordChanges;

impl RecordChanges {
    fn warn(result: Result<()>) {
        if let Err(error) = result {
            eprintln!("frank: warning: a file change was not recorded for /undo: {error:#}");
        }
    }
}

impl CallHooks for RecordChanges {
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        _parent: Option<&'a str>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async move {
            if let Ok(turn) = TURN_CHANGES.try_with(Arc::clone) {
                Self::warn(turn.recorder.before(&call.id, turn.paths(call)).await);
            }
            HookVerdict::Pass
        })
    }

    fn after<'a>(
        &'a self,
        call: &'a ToolCall,
        _parent: Option<&'a str>,
        result: &'a AgentToolResult,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async move {
            if let Ok(turn) = TURN_CHANGES.try_with(Arc::clone) {
                Self::warn(turn.recorder.after(&call.id, result.is_error).await);
            }
            AfterVerdict::Pass
        })
    }
}

/// Whether a tool result is one the chat's rosters fold: the `todo` and `task` results
/// `ChatState::seed_rosters` reads. A client joining a session needs these, not every message on
/// the branch.
fn is_roster_result(result: &frank_types::ToolResultMessage) -> bool {
    is_roster_name(&result.tool_name)
}

/// Whether `name` is a tool whose result the chat's rosters fold.
fn is_roster_name(name: &str) -> bool {
    name == frank_tools::todo::NAME.as_str()
        || name == frank_tools_lanes::tools::task::NAME.as_str()
}

/// Writes the todo sidecar of `child`, a session just forked from `parent` whose branch is
/// `session`'s, so a reopened fork opens on the list its parent had and never takes the shared
/// file. A failed write leaves a working fork, so it returns the warning to show.
pub(super) fn carry_todo(session: &SessionManager, parent: Option<&Path>, child: Option<&Path>) -> Result<Option<String>> {
    let Some(child) = child else { return Ok(None) };
    let committed = frank_tools::todo::latest_phases(session.branch_tool_results_newest_first())?;
    Ok(frank_tools::todo::forked_list(committed, parent)
        .and_then(|list| list.save_to(child).err())
        .map(|error| format!("frank: warning: {error:#}")))
}

/// A mode switch `set_mode_running` flips: a chat-local flag, or the plan state shared with the
/// tool-use interrupt.
pub trait ModeFlag {
    fn mode_on(&self) -> bool;
    fn set_mode(&self, on: bool);
}

impl ModeFlag for Cell<bool> {
    fn mode_on(&self) -> bool {
        self.get()
    }

    fn set_mode(&self, on: bool) {
        self.set(on);
    }
}

impl ModeFlag for chat_hooks::ToolUseState {
    fn mode_on(&self) -> bool {
        self.get()
    }

    fn set_mode(&self, on: bool) {
        self.set(on);
    }
}

pub fn set_mode_running(
    flag: &impl ModeFlag,
    on: bool,
    other: &impl ModeFlag,
    staged: &Cell<bool>,
) -> Result<()> {
    if flag.mode_on() == on {
        return Ok(());
    }
    if on && other.mode_on() {
        anyhow::bail!("exit the other mode before entering this one");
    }
    staged.set(true);
    flag.set_mode(on);
    Ok(())
}

impl Chat {
    pub fn set_advisor(&self, on: bool) {
        self.advisor.set(on);
    }

    pub fn advisor_on(&self) -> bool {
        self.advisor.get()
    }

    /// The advisor runs in a root chat only, and only when `--advisor` or `advisor.enabled` asks
    /// for it. The rule lives here so the seed at build time and every later settings generation
    /// read it the same way; a run that saves no session skips the settings default only.
    pub(super) fn advisor_for(
        is_root: bool,
        overrides: &RunOverrides,
        settings: &frank_settings::Settings,
        no_session: bool,
    ) -> bool {
        is_root && (overrides.advisor || (!no_session && settings.advisor.enabled))
    }

    /// Sets the meter the chat's model requests stamp their ledger with. Every `RouteStream` of the
    /// chat reads it at send time, so a change reaches the next request with no re-wiring.
    pub fn set_inflight(&self, meter: Option<Arc<frank_types::inflight::InflightMeter>>) {
        *self.inflight.borrow_mut() = meter.clone();
    }

    /// Sets the id of the lane this chat runs for as long as the returned guard lives, so a turn that
    /// exits early on an error or a cancel clears it too. Every `RouteStream` and side call of the chat
    /// reads it at send time, so the relayed request carries it.
    pub fn lane_id_scope(&self, lane: &str) -> LaneIdScope {
        *self.lane_id.borrow_mut() = Some(lane.into());
        LaneIdScope(Rc::clone(&self.lane_id))
    }

    /// Sets the two models the lane steps between, the seat's own and then the cheaper one, each as the catalog's
    /// `provider/id`. A call on either names its step in `chain` and `hop`. `None` when the lane does not step.
    pub fn set_step_models(&self, models: Option<(String, String)>) {
        *self.step_models.borrow_mut() = models;
    }

    /// Sets where the chat's model calls wait for their provider after a dropped network, once the retries
    /// are spent. The daemon sets its provider outage for each lane; a chat with none ends such a call with its
    /// error.
    pub fn set_outage_wait(&self, wait: Option<Rc<dyn frank_agent::stream::OutageWait>>) {
        self.agent.set_outage_wait(wait);
    }

    /// Sets the wait each of the chat's model requests takes before it is sent. `None` removes it.
    pub fn set_request_hold(&self, hold: Option<frank_agent::agent::RequestHold>) {
        self.agent.set_request_hold(hold);
    }

    async fn advisor_review(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        if let Some(line) = self.spend_gate()?.refusal().await {
            bail!("{line}");
        }
        let generation = self.shared.generation();
        let selector = generation
            .settings()
            .model_roles
            .get("advisor")
            .ok_or_else(|| anyhow!("advisor requires modelRoles.advisor"))?;
        let row = self.row_for_route(generation.catalog.find(selector)?);
        let mut route = accounts::route_for_row(
            &row,
            &generation.accounts,
            &self.agent_dir,
            None,
            self.cooldown,
            generation.disabled_providers(),
        )?;
        route.repick();
        route.settle_credential().await?;
        let (row, account) = route.current();
        let mut diagnostics = Vec::new();
        let watchdog = context::discover(
            &self.cwd,
            &self.agent_dir,
            &[
                "WATCHDOG.md".to_owned(),
                format!("{}/WATCHDOG.md", generation.setup.app.project_config_dir),
            ],
            generation.settings().context_import_max_depth,
            super::setup::CONTEXT_IMPORT_MAX_BYTES,
            generation.setup.app.context.max_expanded_bytes,
            &mut diagnostics,
        )
        .into_iter()
        .map(|file| file.content)
        .collect::<Vec<_>>()
        .join("\n\n");
        print_warnings(&diagnostics);
        let system_prompt = format!(
            "Review the transcript for concrete, material mistakes. Return a short actionable note, or exactly NONE if there is nothing to add. You have no tools.\n\n{watchdog}"
        );
        // Dense text (paths, JSON, code) runs near two bytes a token. The reply needs the rest of the window.
        let bytes = row_window(row).map_or(usize::MAX, |window| {
            let reply = row.model.max_tokens.map_or(window / 4, u64::from).min(window / 2);
            usize::try_from((window - reply).saturating_mul(2))
                .unwrap_or(usize::MAX)
                .saturating_sub(system_prompt.len())
        });
        let transcript = compaction::review_conversation(messages, bytes, &self.limits)?;
        let context = frank_types::Context {
            system_prompt: Some(system_prompt),
            messages: vec![user_text(&transcript)],
            tools: None,
            thinking_floor: 0,
            conversation_key: frank_types::prompt_cache_key(self.session_id().as_deref()),
            ..Default::default()
        };
        let mut calls = Vec::new();
        // An older relay key holder refuses a purpose it does not know, so a relayed review is sent as a turn.
        let sent_as = if row.relay.is_some() { Purpose::Turn } else { Purpose::Advisor };
        let mut ledger = Ledger::new(0, sent_as, &mut calls);
        ledger.lane = self.lane_id.borrow().clone();
        // `/fast` sends its service tier on the main agent's requests only, never on the advisor's.
        let options = StreamOptions {
            fast_mode: false,
            ..self.next_turn.borrow().options
        };
        let reply = frank_ai::stream::stream(
            Endpoint { row, account },
            options,
            &context,
            generation
                .settings()
                .thinking_levels_by_role
                .get("advisor")
                .and_then(|level| ThinkingLevel::from_name(level))
                .unwrap_or(ThinkingLevel::Medium),
            cancel,
            &mut ledger,
            &mut |_| {},
        )
        .await;
        // Saved before the error checks: a failed review still spent its sends.
        for call in &mut calls {
            call.purpose = Purpose::Advisor;
            self.session.borrow_mut().append_call(call)?;
        }
        let reply = reply?;
        if matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
            bail!("advisor failed: {}", reply.error_message.unwrap_or_default());
        }
        let note = reply
            .content
            .iter()
            .filter_map(|part| match part {
                frank_types::AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let note = note.trim();
        Ok((!note.is_empty() && !note.eq_ignore_ascii_case("NONE")).then(|| note.to_owned()))
    }

    /// Sets up the agent as `prompt` does, for the model `model_id` names. It connects the MCP
    /// servers the config enables and opens the session `flags` choose. Warnings go to stderr.
    /// `ask` is the channel the `ask` tool
    /// sends its questions on; `None` leaves the tool out. `approvals` is the channel a held tool
    /// call sends its approval notice on; `None` holds it with no one to ask, so the call fails with
    /// the ticket it needs approved. `task_look` is the look the `task` card
    /// draws with: the chat passes its resolved theme, and print passes the embedded default.
    pub async fn new(
        model_id: Option<&str>,
        account: Option<&str>,
        trust_override: Option<bool>,
        flags: &SessionFlags<'_>,
        ask: Option<AskSender>,
        approvals: Option<ApprovalSender>,
        task_look: TaskLook,
    ) -> Result<Self> {
        Self::new_in(
            None,
            model_id,
            account,
            trust_override,
            flags,
            ask,
            approvals,
            task_look,
        )
        .await
    }

    /// `new`, for a chat whose directory is not the process cwd: `cwd` is the project the setup,
    /// the tools and the session directory resolve against. A daemon session names the project it
    /// was opened for, and one process may hold sessions in many projects. The arguments are the
    /// separate inputs of one run, as for `build_agent`. The session it opens is not
    /// installed (`new_in_installing`).
    #[allow(clippy::too_many_arguments)]
    pub async fn new_in(
        cwd: Option<&Path>,
        model_id: Option<&str>,
        account: Option<&str>,
        trust_override: Option<bool>,
        flags: &SessionFlags<'_>,
        ask: Option<AskSender>,
        approvals: Option<ApprovalSender>,
        task_look: TaskLook,
    ) -> Result<Self> {
        let (chat, warnings) =
            Self::new_in_installing(cwd, model_id, account, trust_override, flags, ask, approvals, task_look, false)
                .await?;
        print_warnings(&warnings);
        Ok(chat)
    }

    /// `new_in`, installing the opened session as its file's writer before the build writes when
    /// `install` is set: for a caller that knows no chat it keeps writes that file. Returns the
    /// build's warnings for the caller to show, since a daemon chat's stderr is no screen.
    #[allow(clippy::too_many_arguments)]
    pub async fn new_in_installing(
        cwd: Option<&Path>,
        model_id: Option<&str>,
        account: Option<&str>,
        trust_override: Option<bool>,
        flags: &SessionFlags<'_>,
        ask: Option<AskSender>,
        approvals: Option<ApprovalSender>,
        task_look: TaskLook,
        install: bool,
    ) -> Result<(Self, Vec<String>)> {
        // The daemon loads a chat again under `claimed`. It resumes only when its transcript is on disk,
        // plain or compressed; a claimed session never written holds no turn and starts up.
        let claimed_written = flags
            .claimed
            .is_some_and(|(path, _)| Path::new(path).exists() || Path::new(&format!("{path}.zst")).exists());
        let reason = if flags.fork.is_some() {
            SessionStartReason::Fork
        } else if flags.session.is_some() || flags.continue_session || claimed_written {
            SessionStartReason::Resume
        } else {
            SessionStartReason::Startup
        };
        let chat = Box::pin(build_agent(
            cwd,
            model_id,
            account,
            trust_override,
            flags,
            ask,
            approvals,
            task_look,
            reason,
            Rc::default(),
            None,
            None,
            None,
            None,
            false,
            install,
        ))
        .await?;
        let warnings = chat.take_warnings();
        Ok((chat, warnings))
    }

    /// Installs the spawner the chat's `task` tools run children through, so each child is a
    /// daemon lane. Every `Subagents` the chat builds shares the slot, so this reaches tools built
    /// before the call too.
    pub fn set_lane_spawner(&self, spawner: Rc<dyn frank_lanes::children::LaneSpawner>) {
        if let Some(link) = spawner.board() {
            *self.board.link.borrow_mut() = Some(link);
        }
        *self.lanes.borrow_mut() = Some(spawner);
    }

    pub fn child_events(&self) -> tokio::sync::broadcast::Receiver<AgentEvent> {
        self.children.event_sink().subscribe()
    }

    /// The chat one daemon lane runs, on the seat `seat` names (else `model`, else the default
    /// model), at `thinking` when the `task` item named one, else the seat's level. It has the
    /// seat's tools, its body as the role block, and `spawner` behind its `task` tool. Its
    /// conversation is saved as a session file in `transcripts`, the same format a root
    /// chat writes. `profile` is the profile the spawning session pinned over `activeProfile`; the
    /// lane's setup pins it too, so the lane and every child it spawns resolve their rows under it.
    /// `depth` is the lane's own depth; at `task.maxRecursionDepth` it loses `task`.
    /// A lane never gets `ask`. `shell` is the environment and refusal its `bash` runs with, and
    /// `msg` is the hub it acts on and the id it answers to: its `hub` tool and its own `task`
    /// children use that hub, not the process-wide one. `lane` is the name its calls are indexed
    /// under, when a `task` call spawned it. `board` is the parent session whose board it acts on,
    /// and its own lane id, which its claims name.
    #[allow(clippy::too_many_arguments)]
    pub async fn new_lane(
        cwd: Option<&Path>,
        transcripts: &Path,
        model: Option<&str>,
        chain: &[String],
        profile: Option<&str>,
        // The trust choice the spawn carried: `Some(true)` trusts the project for this load, `Some(false)` does not,
        // and `None` keeps the stored decision or the default.
        trust: Option<bool>,
        thinking: Option<ThinkingLevel>,
        seat: Option<&str>,
        depth: u16,
        lane: Option<&str>,
        // What started the lane, for its session header; `None` when none was recorded.
        trigger: Option<frank_types::LaneTrigger>,
        // The instant the spawner decided this lane should run; `None` when it was not queued.
        queued_at_ms: Option<i64>,
        spawner: Rc<dyn frank_lanes::children::LaneSpawner>,
        task_look: TaskLook,
        shell: Option<Rc<frank_tools::bash::ShellPolicy>>,
        msg: Option<frank_tools_lanes::msg::Mount>,
        resume: Option<&Path>,
        board: Option<(String, String)>,
        // The spawning task's context, rendered into the child's prompt.
        context: Option<&str>,
        jobs_journal: Option<PathBuf>,
        // The built-in tool names the spawning run was offered: a child's tools are cut to them.
        tools: Option<&[String]>,
        // The lane's brief. A lane with no `edit` and no `write` tool takes its `# Target` paths from it.
        brief: &str,
        // The delegation level of the parent that spawned this lane, which caps the seat's own.
        // `None` for a lane with no `task`-call parent.
        delegation: Option<frank_types::Delegation>,
        budget: frank_lanes::children::SpawnBudget,
        // Whether this lane's parent owns its gate, so its `READY` yield is a handoff: true when
        // the spawner's effective delegation level is `Delegate`, so the parent may spawn delegated
        // children; `false` (strict) when the parent is unknown, as for a parentless or remote lane.
        gate_handoff: bool,
        // Whether this lane is a result check's box: its row says so, and the runtime confines it on that alone.
        result_check: bool,
        // The host state this lane shares with the daemon's other lanes instead of reloading the
        // settings, the model catalog and the skills per spawn. `None` loads fresh, as a
        // standalone run does.
        host: Option<(InputStamp, Arc<crate::shared::Shared>)>,
        // The approval mode the spawn carries for this lane. `None` leaves the chat to resolve
        // `tools.approvalMode` from its own settings, as `build.rs` already honors an override.
        approval_mode: Option<frank_types::ApprovalMode>,
        // The owning chat's approval journal the lane's held calls write to; `None` when its spawner has no chat to ask.
        approval_target: Option<frank_lanes::children::ApprovalTarget>,
        // The lane's label, which names it in its approval tickets; its id when it has none.
        requester: &str,
        // The lane's start commit, `None` for a shared checkout or no lane: the `yield` tool's ROUTINE test reads it.
        start_head: Option<String>,
        // The daemon's lane folder (`LaneWorkspace::lane_dir()`), `None` when the lane has none.
        lane_folder: Option<PathBuf>,
    ) -> Result<Self> {
        let session = match resume {
            Some(path) => Some(path.to_str().ok_or_else(|| {
                anyhow::anyhow!("the session to resume is not valid UTF-8: {}", path.display())
            })?),
            None => None,
        };
        let overrides = RunOverrides {
            profile: profile.map(str::to_owned),
            thinking,
            approval_mode,
            tools: tools.map_or_else(ToolSelection::default, |names| {
                ToolSelection::Only(names.to_vec())
            }),
            ..RunOverrides::default()
        };
        let flags = SessionFlags {
            no_session: false,
            continue_session: false,
            session,
            name: None,
            fork: None,
            session_id: None,
            claimed: None, lease_session: true, overrides: &overrides,
            session_dir: Some(transcripts),
        };
        let shell_for_transcript = shell.clone();
        let chat = Box::pin(build_agent(
            cwd,
            model,
            None,
            trust,
            &flags,
            None,
            None,
            task_look,
            SessionStartReason::Startup,
            Rc::new(RefCell::new(Some(spawner))),
            Some(LaneSpec {
                seat,
                chain: chain.to_vec(),
                depth,
                gate_handoff,
                result_check,
                start_head,
                lane_folder,
                lane,
                trigger,
                queued_at_ms,
                shell,
                msg,
                board,
                context,
                jobs_journal: jobs_journal.as_deref(),
                delegation,
                budget,
                brief,
                approval_target,
                requester,
            }),
            host.map(|(built_stamp, shared)| {
                let setup = Arc::clone(&shared.generation().setup);
                Reuse {
                    built_stamp,
                    setup,
                    shared,
                    mcp: None,
                }
            }),
            None,
            None,
            false,
            true, // the daemon admits a resume only when no open chat or running lane has the file
        ))
        .await?;
        if let (Some(policy), Some(path)) = (shell_for_transcript, chat.session_file()) {
            let _ = policy.transcript.set(path);
        }
        print_warnings(&chat.take_warnings());
        Ok(chat)
    }

    /// The prompt templates of the current generation, in load order: the `prompts` sources, then
    /// the commands directory. `Chat` expands `/name args` with them.
    pub fn templates(&self) -> Arc<[PromptTemplate]> {
        Arc::clone(&self.shared.generation().templates)
    }

    /// The skills the chat may expand: the root seat's catalog for a root chat, else every skill
    /// of the current generation; a lane resolves its seat's catalog through the run's `skill://`
    /// host, not this expansion.
    pub fn skills(&self) -> Arc<[Skill]> {
        let generation = self.shared.generation();
        if self.lane_seat().is_none() {
            Arc::from(root_skills(&generation, &mut Vec::new()).catalog.as_slice())
        } else {
            Arc::clone(&generation.skills)
        }
    }

    /// The error line for a `/name` message that names no prompt template or skill of the current
    /// generation, so a print-mode prompt never reaches the model. See `templates::unknown_command`.
    pub fn unknown_command(&self, text: &str) -> Option<String> {
        let generation = self.shared.generation();
        let skill_names: Vec<String> = self
            .skills()
            .iter()
            .map(|skill| format!("skill:{}", skill.name))
            .collect();
        let known: Vec<&str> = generation
            .templates
            .iter()
            .map(|template| template.name.as_str())
            .chain(skill_names.iter().map(String::as_str))
            .collect();
        templates::unknown_command(text, &known)
    }

    /// Releases what the chat holds: its registry attachment, its MCP servers and its stage. Its
    /// children keep running. The end-of-session memory pass is `close_memory`, which a caller runs
    /// when the result it owes has gone out.
    pub async fn release(&self) {
        self.registry.detach(&self.root);
        self.mcp.close().await;
        self.registry.release_stage();
    }

    /// Fires SessionEnd, cancels the children, releases the chat, then runs its end-of-session memory
    /// pass. Call it once the chat is done.
    pub async fn close(&self) {
        // Awaited before any child stops, so a session_shutdown flush finishes (extensions.hookTimeoutMs bounds it).
        self.session_end().await;
        self.cancel_children();
        self.release().await;
        self.memory_passes.finish().await;
        for label in self.ask_labels.take() {
            // A label that panicked has no result to wait for.
            let _ = label.await;
        }
        self.close_memory().await;
    }

    /// The profile this chat was pinned to over `activeProfile`, if any: what `--profile`,
    /// `FRANK_PROFILE`, the open request or a `/profile` switch gave it. A daemon records it so the
    /// session builds under it again after a restart.
    pub fn profile_override(&self) -> Option<String> {
        self.shared.generation().setup.profile_override.clone()
    }

    /// The editor's MCP servers this chat was opened with (ACP `mcpServers`), kept for its life.
    pub fn editor_mcp_servers(&self) -> &[frank_rpc::commands::open::McpServerSpec] {
        &self.overrides.mcp_servers
    }

    /// Whether the session was opened with `--offline`: its own flag, not the `offline` setting, so a
    /// daemon records the session and the chat it rebuilds stays offline. The setting applies at every build.
    pub fn opened_offline(&self) -> bool {
        self.overrides.offline
    }

    /// What the chat was opened with or last set that its session file does not say (`ChatChoices`).
    pub fn choices(&self) -> ChatChoices {
        let overrides = &self.overrides;
        ChatChoices {
            plan: self.plan.get(),
            vibe: self.vibe.get(),
            fast: self.fast.get(),
            no_subagents: !self.subagents.get(),
            trust: self.trust_override,
            approval_mode: overrides.approval_mode,
            approval_baseline: overrides.approval_baseline,
            enabled_models: overrides.enabled_models.clone(),
            no_context_files: overrides.no_context_files,
            no_skills: overrides.no_skills,
            no_prompt_templates: overrides.no_prompt_templates,
            no_extensions: overrides.no_extensions,
            no_mcp: overrides.no_mcp,
        }
    }

    /// The profile this chat resolved, from the settings the last reload read.
    pub fn profile_report(&self) -> ProfileReport {
        let generation = self.shared.generation();
        let selected = generation.setup.selected_profile();
        let diagnostics = selected.diagnostics.clone();
        profile_report_of(&generation, &selected, diagnostics)
    }

    /// Switches this chat to profile `name` without restarting it: the chat's setup holds the new
    /// profile, the config reloads so the next turn reads the new profile's skills, instructions
    /// and playbooks, and the chat's model repoints to the row the profile names for the root
    /// role. The switch is this session's own and the chat's rebuilds and lanes keep it; no
    /// settings file changes unless `save` is true, which also writes `activeProfile` to the global
    /// settings file so the next launch starts there. A profile with no root row keeps the model
    /// the chat had before the switch. Another chat keeps the profile it resolved, because the
    /// switch lands in this chat's own state and the reload only rebuilds this chat.
    pub async fn set_profile(&mut self, name: &str, save: bool) -> Result<ProfileSwitch> {
        let chosen = self.choose_profile(name, save)?;
        self.apply_profile(chosen, true).await
    }

    /// Stages profile `name` while a turn holds the agent: the switch runs at the next `reload`, which the
    /// turn's end applies before the next message. Nothing is installed now, and `save` writes `activeProfile`
    /// at once, as `set_profile` does. The reply names the resolved profile and carries the resolver's
    /// diagnostics as warnings.
    pub fn set_profile_running(&self, name: &str, save: bool) -> Result<Value> {
        self.stage_profile(name, save, true)
    }

    /// Stages the profile a session moves to off `printProfile` (the project's or global `activeProfile`), as
    /// the daemon does when an interactive client opens a session a print run held. It is not the user's
    /// pick: the session records it unchosen, so it pins nothing.
    pub fn stage_active_profile_running(&self, name: &str) -> Result<Value> {
        self.stage_profile(name, false, false)
    }

    fn stage_profile(&self, name: &str, save: bool, picked: bool) -> Result<Value> {
        let chosen = self.choose_profile(name, save)?;
        let warnings: Vec<String> = chosen
            .diagnostics
            .iter()
            .map(|diagnostic| format!("frank: warning: profile: {diagnostic}"))
            .collect();
        self.staged_profile.replace(Some((chosen.name.clone(), picked)));
        self.pending_reload.set(true);
        Ok(json!({"profile": chosen.name, "applied": false, "warnings": warnings}))
    }

    /// Resolves `name` to the profile a switch lands on, and when `save` writes its `activeProfile` to the
    /// global settings file.
    fn choose_profile(&self, name: &str, save: bool) -> Result<Selected> {
        let requested = name.trim();
        ensure!(!requested.is_empty(), "a profile name is required");
        let setup = Setup::load_in(self.cwd.clone(), self.trust_override)?;
        let chosen = setup.profiles().select(requested);
        if save {
            let mut edit = frank_settings::Edit::new();
            edit.set("activeProfile", chosen.name.clone());
            frank_settings::save_scope(&setup.global_file, &edit)?;
        }
        Ok(chosen)
    }

    /// The switch body: reloads the generation onto `chosen`, records the profile on the session and repoints
    /// the model to the profile's root row when it names one. `picked` records the profile as the user's
    /// pick, which pins it on resume; only a `/profile` pick passes true.
    async fn apply_profile(&mut self, chosen: Selected, picked: bool) -> Result<ProfileSwitch> {
        let outcome = self.reload_as(Some(&chosen.name), false).await?;
        self.overrides.profile = Some(chosen.name.clone());
        let generation = self.shared.generation();
        let selected = generation.setup.selected_profile();
        let mut diagnostics = chosen.diagnostics;
        if let Err(error) = profile_resume::apply(&mut self.session.borrow_mut(), &selected, picked) {
            diagnostics.push(format!("warning: profile not recorded in the session: {error:#}"));
        }
        // The profile slot takes the profile's own `root` row only; a `modelRoles.root` row is not
        // a profile row, so a profile that names no root row keeps the row the chat runs (the
        // doc'd contract, as `profile_names_root` does in `build.rs`).
        let profile_names_root = selected
            .profile
            .models
            .get(frank_tool_api::ROOT_ROLE)
            .is_some_and(|rows| !rows.is_empty());
        let target = profile_names_root
            .then(|| {
                models::resolve(&models::Request {
                    role: frank_tool_api::ROOT_ROLE,
                    launch: None,
                    launch_thinking: None,
                    playbook: None,
                    profile: Some(&selected.profile),
                    role_models: &[],
                    role_thinking: None,
                    model_roles: &generation.setup.loaded.settings.model_roles,
                })
            })
            .and_then(|root| {
                diagnostics.extend(root.diagnostics);
                let (found, skipped) = generation
                    .catalog
                    .first_found(&root.models, generation.disabled_providers());
                diagnostics.extend(skipped);
                found.map(|row| format!("{}/{}", row.model.provider, row.model.id))
            });
        let model = match target {
            Some(selector) => {
                self.apply_model(&selector, ModelSource::Profile).await?;
                Some(selector)
            }
            // A profile that names no usable root row keeps the row the chat runs, which is the
            // one it had before the switch: `rebuild` reloads the config and never repoints the
            // chat's model.
            None => None,
        };
        diagnostics.extend(selected.diagnostics.clone());
        let report = profile_report_of(&generation, &selected, diagnostics);
        Ok(ProfileSwitch {
            report,
            outcome,
            model,
        })
    }

    /// Resolves and executes a reload, running any staged profile first. When the staged profile
    /// fails, records the error on `self.warnings` and falls back to an ordinary reload so staged
    /// plan, vibe and subagents flags still apply.
    async fn reload_staged_or(&mut self, keep_prompt: bool) -> Result<ReloadOutcome> {
        match self.apply_staged_profile().await {
            Some(Ok(outcome)) => Ok(outcome),
            Some(Err(error)) => {
                self.warnings
                    .borrow_mut()
                    .push(format!("frank: warning: profile: {error:#}"));
                self.reload_as(None, keep_prompt).await
            }
            None => self.reload_as(None, keep_prompt).await,
        }
    }

    /// Rebuilds the chat from the config the shared state now holds. The process, the session, the
    /// running jobs and the MCP servers whose rows did not change carry on. A surface whose file
    /// failed to load keeps its previous value, and the outcome names it. A failure restores the
    /// shared generation the chat ran on before the reload, or the first one the install built when
    /// the fault comes after it. A failure after the MCP servers reload can leave those servers and
    /// the root caller on the new config until the next reload.
    pub async fn reload(&mut self) -> Result<ReloadOutcome> {
        // A latched call applies what a running turn staged, which may be a mode or profile switch
        // and no `/reload`: it starts the session again only when a `/reload` is among what was staged.
        let latched = self.pending_reload.get();
        let outcome = self.reload_staged_or(false).await;
        if outcome.is_err() {
            self.restore_applied_flags();
        } else {
            self.rebuild_pending.set(false);
        }
        self.pending_reload.set(false);
        let requested = self.reload_requested.replace(false);
        if outcome.is_ok() && (requested || !latched) {
            self.session_start(SessionStartReason::Reload).await;
        }
        outcome
    }

    /// `reload` for a re-attached chat: the generation reloads, and the stored prompt base stays, so
    /// the next call sends the prompt the session already cached. `/reload` is the way to take the
    /// instruction files as they read now. A failure is a warning the chat shows, as `reload` leaves
    /// the chat on the generation it held.
    pub async fn reload_keep_prompt(&mut self) {
        let result = if self.explicit_reload_pending() {
            self.reload().await
        } else {
            let result = self.reload_staged_or(true).await;
            if result.is_err() {
                self.restore_applied_flags();
            }
            self.pending_reload.set(false);
            result
        };
        if let Err(error) = result {
            self.warnings
                .borrow_mut()
                .push(format!("frank: warning: reload: {error:#}"));
        }
    }

    /// When a profile switch was staged during a running turn, resolves and applies that profile now.
    async fn apply_staged_profile(&mut self) -> Option<Result<ReloadOutcome>> {
        let (name, picked) = self.staged_profile.take()?;
        let outcome = match self.choose_profile(&name, false) {
            Ok(chosen) => self.apply_profile(chosen, picked).await.map(|switch| switch.outcome),
            Err(error) => Err(error),
        };
        Some(outcome)
    }

    /// Reloads the shared generation while a turn runs. The turn holds the agent, so the agent,
    /// its tools and the MCP servers rebuild only when the turn ends: the surfaces here are the
    /// ones the next turn reads, and `reload` applies the rest. The report's `Children` row is
    /// the placeholder `Unchanged` the shared reload carries, because no server restarts while
    /// a turn holds its tools.
    pub fn reload_running(&self) -> ReloadOutcome {
        let (generation, outcome) = self.shared.reload_with_profile(None);
        self.load_next_turn(&generation.setup.loaded.settings);
        self.seen_generation.set(generation.id);
        self.pending_reload.set(true);
        self.reload_requested.set(true);
        outcome
    }

    /// Puts back the plan, vibe and subagents values the agent runs on, after a rebuild that failed.
    fn restore_applied_flags(&self) {
        let (plan, vibe, subagents) = self.applied_flags.get();
        self.plan.set(plan);
        self.vibe.set(vibe);
        self.subagents.set(subagents);
    }

    /// Records the plan, vibe and subagents values the installed tools were built from.
    pub(super) fn record_applied_flags(&self) {
        self.applied_flags
            .set((self.plan.get(), self.vibe.get(), self.subagents.get()));
    }

    /// Whether a running turn staged a reload, a mode toggle, or a profile switch.
    pub fn reload_pending(&self) -> bool {
        self.pending_reload.get()
    }

    /// Whether an explicit `/reload` was accepted and still owes a fresh prompt.
    pub fn explicit_reload_pending(&self) -> bool {
        self.reload_requested.get()
    }

    /// Whether an input the chat was built or last reloaded over changed on disk since, such as a
    /// plugin installed after the session opened. The daemon reloads an idle chat on attach when so.
    /// The walk runs on a blocking thread, and the handle does not borrow the chat. The stamp comes from
    /// the process's shared `StampCache` at `daemon.generationStampTtlMs`, so attaches inside that window
    /// share one walk, and an edit reaches the next attach after the window.
    pub fn inputs_moved(&self) -> tokio::task::JoinHandle<bool> {
        let shared = Arc::clone(&self.shared);
        let built = self.built_stamp.get();
        tokio::task::spawn_blocking(move || {
            let generation = shared.generation();
            shared_stamps(&generation.setup.global_only.settings).stamp(&generation.setup) != built
        })
    }

    /// `reload`, switching the session's profile to `profile` first when one is given. A `keep_prompt`
    /// reload reuses the stored prompt base; any other rebuilds the prompt and stores it when it changed.
    async fn reload_as(&mut self, profile: Option<&str>, keep_prompt: bool) -> Result<ReloadOutcome> {
        let stored_entry = self.session.borrow().frozen_prompt();
        let stored = stored_entry
            .as_ref()
            .map(|base| base.blocks.clone())
            .unwrap_or_default();
        let frozen = if keep_prompt { stored_entry } else { None };
        let shared = Arc::clone(&self.shared);
        let profile = profile.map(str::to_owned);
        let (previous, stamp, generation, mut outcome) = tokio::task::spawn_blocking(move || {
            let previous = shared.generation();
            // The stamp is taken before the reads so an input that moves during the reload is seen as moved.
            let stamp = input_stamp(&previous.setup);
            // The shared cache may hold an older walk of these inputs; drop it so the next attach compares
            // against this stamp, not a walk from before the reload.
            shared_stamps(&previous.setup.global_only.settings).reconcile(&previous.setup, stamp);
            let (generation, outcome) = shared.reload_with_profile(profile.as_deref());
            (previous, stamp, generation, outcome)
        })
        .await?;
        let cooldown = generation
            .setup
            .global_only
            .settings
            .get::<frank_settings::providers::AccountsSettings>()
            .cooldown_policy();
        let (children, mut fresh) = match self
            .apply(&generation, cooldown, Vec::new(), frozen.as_ref())
            .await
        {
            Ok(applied) => applied,
            Err(error) => {
                self.shared.restore(&generation, previous);
                return Err(error);
            }
        };
        // The extension registry reloads inside `install`, so the resource roots the connected
        // extensions advertise are known only now. A changed set reloads the seats, skills and
        // templates from those directories and rebuilds the prompt the next turn reads.
        let live = self.registry.resource_roots();
        let current = self.shared.generation();
        if live != *current.extension_roots {
            let (base, augmented) = self.shared.install_with_extension_roots(live).await?;
            match self
                .apply(&augmented, cooldown, Vec::new(), frozen.as_ref())
                .await
            {
                Ok((_, applied)) => fresh = applied,
                Err(error) => {
                    self.shared.restore(&augmented, base);
                    return Err(error);
                }
            }
        }
        if let Some(row) = outcome
            .surfaces
            .iter_mut()
            .find(|(surface, _)| *surface == Surface::Children)
        {
            row.1 = children;
        }
        if fresh {
            let rewrite = prompt_rewrite(&stored, &self.prompt.borrow().blocks());
            self.freeze()?;
            if !rewrite.is_empty() {
                outcome.prompt = SurfaceResult::Applied {
                    live: Vec::new(),
                    next_turn: Vec::new(),
                    new_agent: rewrite,
                    new_process: Vec::new(),
                };
            }
        }
        self.built_stamp.set(stamp);
        Ok(outcome)
    }

    /// Rebuilds the chat over `generation` and installs it. A fault in either step leaves the chat on
    /// the agent it held. Returns the children row and whether the prompt was built fresh.
    async fn apply(
        &mut self,
        generation: &Generation,
        cooldown: CooldownPolicy,
        mut warnings: Vec<String>,
        frozen: Option<&SystemPromptEntry>,
    ) -> Result<(SurfaceResult, bool)> {
        let (route, definitions, prompt, devices, stream, fresh) =
            self.rebuild(generation, &mut warnings, cooldown, frozen).await?;
        // The baseline the new front states: a kept prompt's stored blocks, else the blocks just built.
        let delivered = match frozen {
            Some(entry) if !fresh => Delivered {
                blocks: entry.blocks.clone(),
                project: prompt_build::project_text(&prompt),
            },
            _ => Delivered::of(&prompt),
        };
        let children = self
            .install(
                generation,
                route,
                definitions,
                prompt,
                devices,
                stream,
                fresh,
                cooldown,
                warnings,
            )
            .await?;
        *self.delivered.borrow_mut() = delivered;
        Ok((children, fresh))
    }

    /// The direct tools a run offers beyond its definitions: the MCP and extension tools the config
    /// grants, narrowed to the injected ones and none in plan mode. Reloads the MCP servers first and
    /// returns what that reload changed with the tools.
    async fn direct_tools(
        &self,
        setup: &Setup,
        warnings: &mut Vec<String>,
    ) -> Result<(SurfaceResult, Vec<Box<dyn AgentTool>>)> {
        let (children, mut direct) = self.reload_mcp(setup).await?;
        // A lane keeps its seat's grants across a rebuild, as at startup (`build.rs`).
        let grants = self
            .lane
            .as_ref()
            .and_then(|lane| lane.extension_tools.as_deref())
            .unwrap_or(&setup.loaded.settings.default_extension_tools);
        direct.extend(root_grants(&self.registry, &self.root, grants, warnings));
        let (filter, _) = tool_gate(setup, &self.overrides)?;
        filter.retain_injected(&mut direct);
        // Plan mode offers the read-only built-ins and nothing else, so a tool an extension or an
        // MCP server contributes cannot reach around the narrowing. A reader seat likewise gets no
        // direct tools, as at startup (`build.rs`).
        let reader = self
            .lane
            .as_ref()
            .and_then(|lane| lane.seat.as_deref())
            .is_some_and(|seat| {
                frank_tool_trait::reader_role::is_reader_role(
                    Some(seat),
                    &setup
                        .loaded
                        .settings
                        .get::<frank_settings::tools::ToolsSettings>()
                        .reader_roles,
                )
            });
        if self.plan.get() || reader {
            direct.clear();
        }
        Ok((children, direct))
    }

    /// Puts `route`, `definitions` and `prompt` on a fresh agent over `generation`, whose settings
    /// the chat then reads, after reloading the MCP servers. Returns what that reload changed, so a
    /// caller holding a `ReloadOutcome` can record it.
    #[allow(clippy::too_many_arguments)]
    async fn install(
        &mut self,
        generation: &Generation,
        route: Option<Route>,
        definitions: Vec<frank_tool_api::api::ToolDefinition>,
        mut prompt: prompt::PromptSections,
        devices: Rc<frank_tools::device::Devices>,
        stream: Vec<frank_agent::agent::StreamRule>,
        fresh: bool,
        cooldown: CooldownPolicy,
        mut warnings: Vec<String>,
    ) -> Result<SurfaceResult> {
        let setup = &generation.setup;
        let settings = &setup.loaded.settings;
        let texts = crate::prompt::PromptTexts::load(&setup.agent_dir, setup.seed())?;
        let (children, direct) = self.direct_tools(setup, &mut warnings).await?;
        let (filter, _) = tool_gate(setup, &self.overrides)?;
        let background = background_jobs(
            self.jobs.clone(),
            Arc::clone(&self.children),
            Arc::clone(&self.answers),
            self.mail.clone(),
            true,
        );
        let offered = build::offered_names(&definitions, &direct);
        let todo_offered = offered.contains(frank_tools::todo::NAME.as_str());
        // Before `offered` moves into the caller: the `when TOOL:` refuse rules read the tools this session offers.
        let gate_policy = deny_policy(settings, &setup.cwd, &setup.agent_dir)?.offering(&offered);
        let lane_folder = crate::write_scope::lane_folder(
            settings,
            &setup.agent_dir,
            &setup.cwd,
            self.lane.as_ref().and_then(|lane| lane.lane_id.as_deref()),
            self.lane.as_ref().and_then(|lane| lane.lane_folder.as_deref()),
        );
        let gate_policy = chat_hooks::with_lane_root(gate_policy, lane_folder.as_deref());
        self.callers.set_root(chat_hooks::own_caller(
            self.lane_extensions,
            settings,
            offered,
        ));
        let seat = named_seat(
            generation,
            self.lane.as_ref().and_then(|lane| lane.seat.as_deref()),
        )?;
        let mut approval = settings.get::<ToolsSettings>().approval.clone();
        if let Some(seat_approval) = seat.and_then(|seat| seat.spec.approval.as_ref()) {
            approval.extend(seat_approval.iter().map(|(tool, policy)| (tool.clone(), *policy)));
        }
        self.callers.set_gate(safety_gate(
            settings,
            &setup.global_only.settings,
            gate_policy,
            &setup.cwd,
            &self.root,
            self.overrides
                .approval_mode
                .unwrap_or(settings.get::<ToolsSettings>().approval_mode),
            approval,
            self.approvals.clone(),
            shared_approvals(
                self.lane.as_ref().and_then(|lane| lane.approval_target.as_ref()),
                self.lane.as_ref().map_or("", |lane| lane.requester.as_str()),
            ),
            if chat_hooks::extension_hooks_on(self.lane_extensions, settings) {
                self.registry.permission_hook(&self.root)
            } else {
                None
            },
            lane_read_only(self.lane.is_some(), &definitions),
            seat.as_ref().map(|seat| seat.name.as_str()),
            lane_folder.as_deref(),
            crate::secrets::for_session(
                settings.get::<SecretsSettings>(),
                &setup.agent_dir,
                &setup.cwd,
            )?,
            chat_hooks::project_rules(
                settings,
                &setup.global_only.settings,
                &setup.cwd,
                seat,
                self.lane.is_some(),
                self.lane.as_ref().is_some_and(|lane| lane.result_check),
                &self.released,
                &self.grants,
                &self.browser_page,
                crate::python_tools::offered(&self.registry, &setup.agent_dir),
                lane_folder.as_deref(),
            )?,
        )?);
        let plugins = plugin_hooks(generation);
        let todos = settings.get::<frank_settings::todo::TodoSettings>();
        self.todo_reminders = todos.reminders && todo_offered && !self.overrides.print;
        // A print run is a probe, not the root chat: it gets no stop-time todo reminder.
        let reminder = crate::todo_reminder::mount(
            setup,
            todo_offered && !self.overrides.print,
            self.todo.clone(),
            Arc::clone(&self.children),
            self.jobs.clone(),
            &texts,
            &self.session.borrow(),
        )?;
        let todo_start = crate::todo_start::mount(
            todos,
            todo_offered && !self.overrides.print,
            self.todo.clone(),
            &generation.setup,
            &self.session.borrow(),
        )?;
        let tool_use = chat_hooks::tool_use_hooks(
            settings,
            &setup.agent_dir,
            &setup.cwd,
            definitions
                .iter()
                .map(|definition| definition.tool.definition().name.as_str()),
            self.no_session,
            setup.run_off.print,
            self.plan.clone(),
        );
        let hooks = main_agent_hooks(
            &self.registry,
            &self.root,
            &setup.cwd,
            &setup.agent_dir,
            setup.trusted,
            &setup.app.project_config_dir,
            chat_hooks::extension_hooks_on(self.lane_extensions, settings),
            &plugins,
            &settings.get::<frank_settings::eval::ExtensionsSettings>().hook_roots,
            &self.callers,
            &mut warnings,
            reminder.hooks(),
            stop_checks::stop_check_hooks(setup, &texts, self.lane.is_none() && !self.overrides.print),
            tool_use,
            &texts,
            generation,
        );
        let tool_settings = settings.get::<ToolsSettings>();
        let lazy = devices.deferred(&tool_settings.lazy, &tool_settings.lane_lazy);
        let write_present = definitions
            .iter()
            .any(|definition| definition.tool.definition().name == "write");
        let mut unfrozen = prompt::PromptSections(Vec::new());
        let mut direct = finish(
            direct,
            &lazy,
            &devices,
            write_present,
            if fresh { &mut prompt } else { &mut unfrozen },
            &texts,
        );
        // After `finish`, so a denied name is never mounted as a device that a load could offer.
        direct.extend(filter.refusals(
            &crate::tool_table::names().collect::<Vec<_>>(),
            crate::tool_table::catalog(),
        ));
        // After the last mount, so every device this agent holds keeps the load it had.
        devices.restore_loaded(&self.devices.borrow());
        let mut agent = agent_for(
            setup,
            &self.route,
            &self.chain,
            &self.warnings,
            self.thinking.get(),
            prompt.render(),
            definitions,
            direct,
            Some(background),
            hooks,
            todo_start,
            reminder,
            self.agent.budget(),
            stream,
            self.fast.get(),
            self.inflight.clone(),
            self.lane_id.clone(),
            self.step_models.clone(),
            self.lane.is_some(),
            self.lane_cache_retention(),
        )?;
        // A kept prompt offers the tool list its stored base carries; a fresh build offers what it built.
        let offered = if fresh {
            None
        } else {
            self.session
                .borrow()
                .frozen_prompt()
                .as_ref()
                .map(stored_tools)
                .transpose()?
        };
        agent.set_offered(offered)?;
        apply_runtime(self.next_turn.borrow().runtime, &agent);
        // The session context is built from the new tools, row and `[bash]` share, which the chat
        // fields take only after this point, so the cap is read from `setup` and the agent is filled
        // before the chat's own fields change.
        let bash_cap = setup.app.tools.byte_cap(
            row_window(
                route
                    .as_ref()
                    .map_or(&*self.row.borrow(), |route| route.current().0),
            ),
            settings.get::<BashSettings>().run_context_permille,
            self.chars_per_token(),
        );
        agent.replace_messages(
            self.session
                .borrow()
                .build_session_context(Some(bash_cap))?
                .messages,
        )?;
        frank_tools_lanes::tools::yield_tool::record_assistant_text(&agent, &self.last_assistant);
        if let Some(route) = route {
            let row = route.current().0.clone();
            *self.pending_route.borrow_mut() = None;
            *self.route.borrow_mut() = route;
            *self.row.borrow_mut() = row;
        }
        agent.take_queued_from(&mut self.agent);
        self.agent = agent;
        *self.devices.borrow_mut() = devices;
        self.record_applied_flags();
        *self.prompt.borrow_mut() = prompt;
        self.cooldown = cooldown;
        self.default_model = default_model_for_run(
            setup,
            &setup.loaded,
            &setup.app,
            &generation.catalog,
            &generation.accounts,
            generation.disabled_providers(),
        )
        .ok()
        .map(|row| (row.model.provider, row.model.id));
        *self.followed_default.borrow_mut() = None;
        self.load_next_turn(settings);
        self.seen_generation.set(generation.id);
        *self.accounts.borrow_mut() = generation.accounts.clone();
        *self.disabled.borrow_mut() = generation.disabled_providers().to_vec();
        self.tools = setup.app.tools;
        for line in &generation.seats.diagnostics {
            warnings.push(format!("frank: warning: {line}"));
        }
        warnings.extend(generation.resource_warnings.iter().cloned());
        warnings.extend(generation.setup.selected_profile().diagnostics);
        self.warnings.borrow_mut().extend(warnings);
        // `agent_for` has no session, so its stream is replaced by one that writes the route's events.
        let row = self.row.borrow().clone();
        self.point_stream(&row)?;
        Ok(children)
    }

    /// The fallible part of a reload that reaches no MCP server: the route, the tool definitions
    /// and the prompt sections the system prompt is rendered from. A route that cannot be built, or
    /// whose model left the catalog, comes back as `None` and the previous route stays.
    async fn rebuild(
        &self,
        generation: &Generation,
        warnings: &mut Vec<String>,
        cooldown: CooldownPolicy,
        frozen: Option<&SystemPromptEntry>,
    ) -> Result<Rebuilt> {
        let setup = &generation.setup;
        let landed_base = self.lane_landed_base(setup, warnings).await;
        // Checked here, not in `agent_for`, so a bad `[loop]`, deny file or secrets value rolls back before MCP reloads.
        tool_policy(&setup.loaded.settings)?;
        deny_policy(&setup.loaded.settings, &setup.cwd, &setup.agent_dir)?;
        crate::secrets::for_session(setup.loaded.settings.get::<SecretsSettings>(), &setup.agent_dir, &setup.cwd)?;
        let selector = {
            let row = self.row.borrow();
            format!("{}/{}", row.model.provider, row.model.id)
        };
        let chain = self.chain.borrow().clone();
        let account = if self.account_pinned.get() {
            self.account.as_deref()
        } else {
            None
        };
        let previous = self.row.borrow().clone();
        let fresh = match chain.as_deref() {
            Some(name) => accounts::route_for_chain(
                name,
                &generation.accounts,
                &self.agent_dir,
                account,
                cooldown,
                generation.disabled_providers(),
            )
            .map(Some),
            None => match generation.catalog.find(&selector) {
                Ok(row)
                    if self.lane.is_none()
                        && previous.relay.is_some()
                        && row.relay.is_none()
                        && row.model.provider == previous.model.provider
                        && row.model.id == previous.model.id =>
                {
                    warnings.push(format!(
                        "frank: warning: model {selector} was relayed and is no longer in relay.toml; keeping the previous route"
                    ));
                    Ok(None)
                }
                Ok(row) => accounts::route_for_row(
                    &self.row_for_route(row),
                    &generation.accounts,
                    &self.agent_dir,
                    account,
                    cooldown,
                    generation.disabled_providers(),
                )
                .map(Some),
                Err(_) => {
                    warnings.push(format!(
                        "frank: warning: model {selector} is no longer in the catalog; keeping the previous route"
                    ));
                    Ok(None)
                }
            },
        };
        // An off refusal, or any route that cannot be built, fails the reload and rolls it back.
        let used = self.route.borrow().current().1.map(|row| row.label.clone());
        let route = fresh?.map(|route| {
            let mut route = route.rotated(self.rotation);
            if let Some(label) = &used {
                route.start_on_account(label);
            }
            route
        });
        // The reload installs the fresh route's row, so the tools take its window and its
        // image input.
        let loaded_rules = read_rules(
            generation,
            self.lane.as_ref().and_then(|lane| lane.seat.as_deref()),
        )
        .await?;
        let current = self.row.borrow();
        let row = route.as_ref().map_or(&*current, |route| route.current().0);
        let surface = self.surface(generation, row, warnings, frozen, landed_base, &loaded_rules)?;
        // Every caller of `rebuild` installs its surface, so the approval page follows the host of the tools it returns.
        self.browser_page.set(surface.browser.clone());
        Ok((
            route,
            surface.definitions,
            surface.prompt,
            surface.devices,
            surface.stream,
            surface.fresh,
        ))
    }

    /// Bytes this chat holds in the daemon: the agent's resident bytes plus the parsed session entries.
    pub fn resident_bytes(&self) -> u64 {
        self.agent.resident_bytes() + self.session.borrow().entries_bytes()
    }

    /// The steering queue's drain mode, named as the settings name it: `all` or `one-at-a-time`.
    pub fn steering_mode(&self) -> &'static str {
        self.agent.steering_mode().as_str()
    }

    pub fn follow_up_mode(&self) -> &'static str {
        self.agent.follow_up_mode().as_str()
    }

    /// Sets the steering drain mode on the live agent, and keeps it for the agent a rebuild builds.
    pub fn set_steering_mode(&mut self, mode: QueueMode) {
        self.agent.set_steering_mode(mode);
        self.next_turn.borrow_mut().runtime.steering = Some(mode);
    }

    /// Sets the follow-up drain mode, as `set_steering_mode` sets steering.
    pub fn set_follow_up_mode(&mut self, mode: QueueMode) {
        self.agent.set_follow_up_mode(mode);
        self.next_turn.borrow_mut().runtime.follow_up = Some(mode);
    }

    /// The steering and follow-up messages waiting for the loop.
    pub fn pending_message_count(&self) -> usize {
        let stats = self.agent.queued_stats();
        stats.steering + stats.follow_up
    }

    /// Whether a compaction's summary call is running.
    pub fn is_compacting(&self) -> bool {
        self.next_turn.borrow().runtime.compacting
    }

    /// Whether a turn's run is in progress: the agent holds a run token, so a steer queued now is
    /// drained by that run before its next model call.
    pub fn turn_running(&self) -> bool {
        self.agent.is_streaming()
    }

    /// `compaction.enabled`, or the value `set_auto_compaction_enabled` set for this session.
    pub fn auto_compaction_enabled(&self) -> bool {
        let turn = self.next_turn.borrow();
        turn.runtime.auto_compaction.unwrap_or(turn.compaction.enabled)
    }

    pub fn set_auto_compaction_enabled(&mut self, enabled: bool) {
        self.next_turn.borrow_mut().runtime.auto_compaction = Some(enabled);
    }

    pub fn set_auto_retry_enabled(&mut self, enabled: bool) {
        self.agent.set_retry_enabled(enabled);
        self.next_turn.borrow_mut().runtime.auto_retry = Some(enabled);
    }

    /// A copy of the model row the chat runs on.
    pub fn model_row(&self) -> ModelRow {
        self.row.borrow().clone()
    }

    /// Hands `next`, the chat a session switch built, the choices this chat holds (its session is not installed here; `adopt_identity` installs the kept entry).
    fn carry_runtime(&self, next: &Chat) {
        let runtime = self.next_turn.borrow().runtime;
        next.next_turn.borrow_mut().runtime = runtime;
        apply_runtime(runtime, &next.agent);
    }

    /// Reads `settings` into the next-turn state, keeping the choices this chat holds, and hands `bash.withholdEnv` to this chat's registry.
    fn load_next_turn(&self, settings: &frank_settings::Settings) {
        self.registry.set_withhold_env(&settings.get::<BashSettings>().withhold_env);
        self.registry.set_build_shims(&settings.get::<BashSettings>().build_shims);
        let runtime = self.next_turn.borrow().runtime;
        *self.next_turn.borrow_mut() = NextTurn {
            runtime,
            ..NextTurn::from_settings(settings, self.fast.get(), self.lane_cache_retention())
        };
    }

    /// Whether plan mode is on.
    pub fn plan_on(&self) -> bool {
        self.plan.get()
    }

    /// `rpc.mirrorMaxBytes`: the byte budget for each transcript view in one daemon reply.
    pub fn mirror_max_bytes(&self) -> usize {
        self.mirror_max_bytes
    }

    /// The `[goal]` bounds and prompt path a goal run reads.
    pub fn goal_settings(&self) -> frank_settings::goal::GoalSettings {
        self.goal.clone()
    }

    /// The round prompt template a goal round sends, resolved from `goal.prompt`.
    pub fn goal_prompt(&self) -> Result<String> {
        let texts =
            crate::prompt::PromptTexts::load(&self.agent_dir, self.shared.generation().setup.seed())?;
        crate::goal::prompt_text(&self.goal.prompt, &self.agent_dir, &texts)
    }

    /// The goal the session's newest `goal` entry records, for a chat that resumed one.
    pub fn goal(&self) -> Option<crate::goal::GoalRecord> {
        self.session.borrow().goal()
    }

    /// Records the goal as it stands now, so a resumed session reads its round and status back.
    pub fn record_goal(&self, record: &crate::goal::GoalRecord) -> Result<()> {
        self.session.borrow_mut().append_goal(record)?;
        Ok(())
    }

    /// The chat's live asks (open, waiting or paused), oldest first. Read from the session's `asks`
    /// entries once per chat; a message whose turn ended while the daemon was gone has no turn left
    /// to settle it, so it reads as waiting for a round.
    pub fn asks(&self) -> AskList {
        let mut cache = self.asks.borrow_mut();
        if let Some(list) = cache.as_ref() {
            return list.clone();
        }
        let mut list = self.session.borrow().asks();
        for ask in &mut list.asks {
            ask.pending_turn = false;
        }
        *cache = Some(list.clone());
        list
    }

    /// Records one ask's state as one `asks` entry and updates the live list, so a resumed session
    /// reads its round and phase back. Only the ask that changed is written, never the whole list;
    /// a closed ask leaves the live list.
    pub fn record_ask(&self, ask: &frank_session::session::ask::AskRecord) -> Result<()> {
        let _ = self.asks();
        self.session.borrow_mut().append_ask(ask)?;
        if let Some(list) = self.asks.borrow_mut().as_mut() {
            match list.asks.iter().position(|existing| existing.id == ask.id) {
                Some(at) if ask.phase.is_live() => list.asks[at] = ask.clone(),
                Some(at) => {
                    list.asks.remove(at);
                }
                None if ask.phase.is_live() => list.asks.push(ask.clone()),
                None => {}
            }
            list.asks.sort_by_key(|existing| existing.created_ms);
        }
        Ok(())
    }

    /// Takes the reworded repeats the ask labels found since the last call.
    pub fn take_rewords(&self) -> Vec<crate::ask::Reword> {
        std::mem::take(&mut *self.rewords.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Whether `text` was ever recorded in this session as an ask of the user or a later message of
    /// one, open or closed. A prompt the daemon wrote itself, such as an ask round's, never was.
    pub fn has_asked(&self, text: &str) -> bool {
        self.session.borrow().any_ask(|ask| crate::ask::holds_text(ask, text))
    }

    /// The ask round template an ask round sends, from the shipped `ask_round.md` text.
    pub fn ask_prompt(&self) -> Result<String> {
        let texts =
            crate::prompt::PromptTexts::load(&self.agent_dir, self.shared.generation().setup.seed())?;
        Ok(texts.get(crate::prompt::Text::AskRound).trim_end().to_owned())
    }

    /// Which of `asks` the typed `message` corrects, adds to or repeats, as the decision model
    /// judges it. `None` when it is about none of them and when the relation is unknown because
    /// `decision.enabled` is off.
    pub async fn related_ask(&self, message: String, asks: Vec<String>) -> Result<Option<usize>> {
        let enabled = self
            .shared
            .generation()
            .settings()
            .get::<frank_settings::decision::DecisionSettings>()
            .enabled;
        if !enabled || asks.is_empty() {
            return Ok(None);
        }
        let texts =
            crate::prompt::PromptTexts::load(&self.agent_dir, self.shared.generation().setup.seed())?;
        let instructions = texts.get(crate::prompt::Text::AskRelated).trim_end().to_owned();
        let shared = Arc::<Shared>::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            let host = frank_tools_lanes::spawn_host::SpawnSource::current(&*shared);
            let judge = host.open_judge()?;
            let asks: Vec<&str> = asks.iter().map(String::as_str).collect();
            frank_decision::tasks::repeat(&*judge, &instructions, &message, &asks)
        })
        .await?
    }

    /// The model id and provider an ask runs on: the chat's default model, or the row the chat is on
    /// when no default is set.
    pub fn ask_model(&self) -> (String, Option<String>) {
        match &self.default_model {
            Some((provider, id)) => (id.clone(), Some(provider.clone())),
            None => {
                let row = self.row.borrow();
                (row.model.id.clone(), Some(row.model.provider.clone()))
            }
        }
    }

    /// Appends a visible notice to the transcript without starting a model turn.
    pub fn append_notice(&self, custom_type: &str, text: &str) -> Result<()> {
        let message = Message::Custom(CustomMessage {
            custom_type: custom_type.to_owned(),
            content: UserMessageContent::Text(text.to_owned()),
            display: true,
            details: Some(json!({"origin": "frank-harness", "customType": custom_type})),
            timestamp: now_ms(),
        });
        self.session.borrow_mut().append_message(message)?;
        Ok(())
    }

    /// Records a send of the `chat.orchestratePrompt` template as an `orchestrate` session entry, so a
    /// restarted or resumed chat reads the flag back. The raw send is recorded: the stored user
    /// message is the expanded template body, which no longer names the command.
    pub(super) fn record_orchestrate(&self, text: &str) {
        let name = self
            .shared
            .generation()
            .settings()
            .get::<ChatSettings>()
            .orchestrate_prompt
            .clone();
        let Some(on) = orchestrate_send(text, &name) else {
            return;
        };
        let content = serde_json::json!({ "on": on }).to_string();
        if let Err(error) = self
            .session
            .borrow_mut()
            .append_custom(ORCHESTRATE_ENTRY, &content)
        {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: could not record the orchestrate flag: {error:#}"
            ));
        }
    }

    pub fn vibe_on(&self) -> bool {
        self.vibe.get()
    }

    /// Whether `/fast` is on.
    pub fn fast_on(&self) -> bool {
        self.fast.get()
    }

    /// Turns `/fast` on or off. The next turn's options carry it. A reply that runs now keeps its stream;
    /// the turn's end installs the stream with the new option, so the change reaches the requests after
    /// that reply. Otherwise the installed stream is re-pointed so the current agent sends it too; no tool
    /// rebuild.
    pub fn set_fast(&self, on: bool) -> Result<()> {
        self.fast.set(on);
        self.next_turn.borrow_mut().options.fast_mode = on;
        if self.in_turn.get() {
            self.rebuild_pending.set(true);
            return Ok(());
        }
        let row = self.row.borrow().clone();
        self.point_stream(&row)
    }

    /// Turns `/fast` on for a chat loaded again. A chat that cannot take it opens without it and says so.
    pub fn restore_fast(&self) {
        if let Err(error) = self.set_fast(true) {
            // `set_fast` notes the flag before it re-points the stream, which kept its old options.
            self.fast.set(false);
            self.next_turn.borrow_mut().options.fast_mode = false;
            self.warnings.borrow_mut().push(format!(
                "frank: warning: fast mode was not restored, so the chat runs without it: {error:#}"
            ));
        }
    }

    pub async fn set_vibe(&mut self, on: bool) -> Result<()> {
        if self.vibe.get() == on {
            return Ok(());
        }
        if on && self.plan.get() {
            anyhow::bail!("exit plan mode before entering vibe mode");
        }
        self.vibe.set(on);
        let generation = self.shared.generation();
        let mut warnings = Vec::new();
        let (_, definitions, prompt, devices, stream, fresh) = match self
            .rebuild(&generation, &mut warnings, self.cooldown, None)
            .await
        {
            Ok(built) => built,
            Err(error) => {
                self.vibe.set(!on);
                return Err(error);
            }
        };
        self.install(
            &generation,
            None,
            definitions,
            prompt,
            devices,
            stream,
            fresh,
            self.cooldown,
            warnings,
        )
        .await?;
        self.freeze()?;
        Ok(())
    }

    /// Turns vibe mode on or off while a turn holds the agent: flag now, rebuild at turn end. Idempotent.
    pub fn set_vibe_running(&self, on: bool) -> Result<()> {
        set_mode_running(&self.vibe, on, &self.plan, &self.pending_reload)?;
        self.rebuild_pending.set(true);
        Ok(())
    }

    /// The names of the tools the agent offers, in the order it offers them.
    pub fn tool_names(&self) -> Vec<String> {
        self.agent.tool_names()
    }

    /// Turns plan mode on or off and reinstalls the agent: the tool definitions and the system
    /// prompt are rebuilt, so the narrowing takes effect on the next turn. Idempotent.
    pub async fn set_plan(&mut self, on: bool) -> Result<()> {
        if self.plan.get() == on {
            return Ok(());
        }
        if on && self.vibe.get() {
            anyhow::bail!("exit vibe mode before entering plan mode");
        }
        self.plan.set(on);
        let generation = self.shared.generation();
        let mut warnings = Vec::new();
        // The rebuilt route is dropped on purpose: a plan toggle changes the tool set and the
        // system prompt, never the account the chat has failed over to.
        let (_, definitions, prompt, devices, stream, fresh) = match self
            .rebuild(&generation, &mut warnings, self.cooldown, None)
            .await
        {
            Ok(built) => built,
            Err(error) => {
                self.plan.set(!on);
                return Err(error);
            }
        };
        self.install(
            &generation,
            None,
            definitions,
            prompt,
            devices,
            stream,
            fresh,
            self.cooldown,
            warnings,
        )
        .await?;
        self.freeze()?;
        Ok(())
    }

    /// Turns plan mode on or off while a turn holds the agent: flag now, rebuild at turn end. Idempotent.
    pub fn set_plan_running(&self, on: bool) -> Result<()> {
        set_mode_running(&self.plan, on, &self.vibe, &self.pending_reload)?;
        self.rebuild_pending.set(true);
        Ok(())
    }

    /// Applies a `/plan` toggle `set_plan_running` staged, between turns: `settle` rebuilds and
    /// installs the surface the flag decides, so the narrowing reaches the next turn. Failure
    /// keeps the requested flags and the latch and leaves the surface as it was, so the next
    /// send retries the rebuild with the requested mode still on.
    pub async fn apply_plan_toggle(&self) -> Result<()> {
        if !self.pending_reload.get() || self.in_turn.get() {
            return Ok(());
        }
        // The turn-end settle may already have installed the requested flags: then no rebuild is
        // owed here and the latch clears - unless a profile is staged, whose pending reload the
        // daemon/headless reader still owes (settle does not apply profiles). A pending `/reload`
        // is still owed its rebuild even with the flags already installed.
        let staged = self.staged_profile.borrow().is_some();
        if !staged
            && !self.reload_requested.get()
            && (self.plan.get(), self.vibe.get(), self.subagents.get()) == self.applied_flags.get()
        {
            self.pending_reload.set(false);
            self.reload_requested.set(false);
            return Ok(());
        }
        self.rebuild_pending.set(true);
        match self.settle().await {
            Ok(()) => {
                if !staged {
                    self.pending_reload.set(false);
                    if self.reload_requested.replace(false) {
                        self.session_start(SessionStartReason::Reload).await;
                    }
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The mode a `task` wait with no `mode` returns in: `task.waitMode` of the generation this chat's
    /// `task` tool reads when the call runs. The daemon reads it at each wait call, so a reload between two
    /// waits is seen by the second, as it is by the tool.
    pub fn task_wait_mode(&self) -> WaitMode {
        self.shared
            .generation()
            .settings()
            .get::<TaskSettings>()
            .wait_mode
    }

    /// Whether subagents are usable: the session switch is on and `task.maxRecursionDepth` allows a
    /// child. This is the state `/subagents` reports.
    pub fn subagents_on(&self) -> bool {
        self.subagents.get()
            && self
                .shared
                .generation()
                .settings()
                .get::<TaskSettings>()
                .max_recursion_depth
                > 0
    }

    /// Turns subagents on or off for this session and reinstalls the agent so the `task` tool
    /// comes and goes. Idempotent. Not written to any file.
    pub async fn set_subagents(&mut self, on: bool) -> Result<()> {
        if self.subagents.get() == on {
            return Ok(());
        }
        self.subagents.set(on);
        let generation = self.shared.generation();
        let mut warnings = Vec::new();
        let (_, definitions, prompt, devices, stream, fresh) = match self
            .rebuild(&generation, &mut warnings, self.cooldown, None)
            .await
        {
            Ok(built) => built,
            Err(error) => {
                self.subagents.set(!on);
                return Err(error);
            }
        };
        self.install(
            &generation,
            None,
            definitions,
            prompt,
            devices,
            stream,
            fresh,
            self.cooldown,
            warnings,
        )
        .await?;
        self.freeze()?;
        Ok(())
    }

    /// Turns subagents on or off while a turn holds the agent: the flag is set now and the rebuild waits for the
    /// turn's end, when `reload` applies it before the next message. Idempotent. Not written to any file.
    pub fn set_subagents_running(&self, on: bool) -> Result<()> {
        set_mode_running(&self.subagents, on, &Cell::new(false), &self.pending_reload)?;
        self.rebuild_pending.set(true);
        Ok(())
    }

    /// The `Subagents` a chat's tools are built on: its registries, its journal and its lane slot.
    /// `surface` adds the gate to it, and `readopt_children` settles a rebuilt chat's children on it.
    pub(super) fn new_subagents(&self) -> Result<Rc<Subagents>> {
        let subagents = Subagents::with_callers(
            self.shared.clone(),
            self.route.clone(),
            self.thinking.get(),
            self.task_look.clone(),
            Rc::clone(&self.callers),
            Arc::clone(&self.children),
            Rc::clone(&self.lanes),
            self.lane.is_none(),
        );
        *subagents.extensions.borrow_mut() = Some((Rc::clone(&self.registry), self.root.clone()));
        subagents.attach_journal(Rc::clone(&self.session))?;
        subagents.set_approval_target(build::approval_target(
            self.lane.as_ref().and_then(|lane| lane.approval_target.as_ref()),
            self.approvals.as_ref(),
            &self.shared.generation().setup,
            &self.root,
        ));
        Ok(subagents)
    }

    /// The lane's run-start record (landed base and git common dir), for a lane chat. The git check runs on a
    /// blocking thread through `session_landed_base`, so `set_model`, `cycle_model` and the
    /// compaction prompt refresh do not hold the daemon's async thread. A chat that is not a lane
    /// has none.
    pub(super) async fn lane_landed_base(
        &self,
        setup: &Setup,
        warnings: &mut Vec<String>,
    ) -> Option<String> {
        self.lane.as_ref()?;
        let session_file = self.session.borrow().path().map(Path::to_path_buf);
        let trunk = frank_settings::land::trunk_ref(&setup.loaded.settings);
        session_landed_base(session_file, setup.cwd.clone(), trunk, warnings).await
    }

    /// The tool definitions and prompt sections a run on `row` sends. The first build and every
    /// rebuild (reload, model, profile, plan, vibe, subagents) come through here, so a lane keeps
    /// its seat, tools, depth, output schema and role block across them. A fresh build reads the
    /// instruction files, the rules and the docs pages from disk. `frozen` is the prompt a resume
    /// stored: when its context key matches, that text is the prompt and no instruction file is read.
    /// pi rebuilds its prompt the same way from the loaded resources on a tool change
    /// (`_rebuildSystemPrompt`, agent-session.ts:1704-1724@746d995).
    pub(super) fn surface(
        &self,
        generation: &Generation,
        row: &ModelRow,
        warnings: &mut Vec<String>,
        frozen: Option<&SystemPromptEntry>,
        landed_base: Option<String>,
        loaded_rules: &LoadedRules,
    ) -> Result<RunSurface> {
        let setup = &generation.setup;
        let (filter, read_scope) = tool_gate(setup, &self.overrides)?;
        let subagents = self.new_subagents()?;
        subagents.set_gate(Arc::clone(&filter), Arc::clone(&read_scope));
        let shell = self.tool_shell();
        let host = SessionHost {
            no_session: self.no_session,
            print: self.overrides.print,
            session: &self.session,
            branch: &self.branch,
            todo: &self.todo,
            ask: self.ask.as_ref(),
            answers: &self.answers,
            filter: &filter,
            read_scope: &read_scope,
            session_dir: &self.session_dir,
            sessions_root: &self.sessions_root,
            lane_msg: self.lane_msg.as_ref(),
            shell: shell.as_ref(),
            conflicts: &self.conflicts,
            board: &self.board,
            write_limit: &self.write_limit,
            released: &self.released,
        }
        .build(setup, row)?;
        if let Some(mount) = &self.lane_msg {
            subagents.set_mount(Some(mount.clone()));
        }
        if let Some(brief) = &self.lane_brief {
            subagents.set_brief(brief);
        }
        subagents.set_board(host.services.board.clone());
        let started = self.session.borrow().header().timestamp.clone();
        let mut built = lane_surface(
            generation,
            self.lane.as_ref(),
            self.lane_brief.as_deref(),
            &self.overrides,
            row,
            &host,
            &started,
            &subagents,
            Some(&self.jobs),
            &self.last_assistant,
            // Only a lane chat runs `yield`, so only a lane resolves and persists the run's start;
            // a root chat's rebuild runs no git for it.
            landed_base,
            setup
                .loaded
                .settings
                .get::<TaskSettings>()
                .claim_repo_paths(self.agent_dir())?,
            &self.root,
            None,
            self.plan.get(),
            self.vibe.get(),
            self.subagents.get(),
            frozen,
            loaded_rules,
            warnings,
        )?;
        // A fresh build keeps the handoff note the chat already runs with: the note is read at
        // session start, not on every rebuild.
        if frozen.is_none() {
            crate::prompt::keep_handoff(&mut built.prompt, &self.prompt.borrow());
        }
        Ok(built)
    }

    /// Tells the model what changed in the instructions since it was last told. Each changed block is sent
    /// once as a trailing user-role message with its new text, a removed block by name. The messages reach the
    /// session and the transcript without starting a turn, as the compaction note does; the sent front is left
    /// as it is. Each message is a harness message (`origin` `frank-harness`), so `/rewind` does not count it as
    /// a turn, and it carries the blocks the model holds once it is sent, with the front they were sent against.
    /// Returns `false` when the transcript ends in a tool call whose result is still to come: an update now would
    /// land between the call and its result, which a provider refuses. The changes then wait for the transcript
    /// to close, and the `project_context` text the chat has read is kept for them.
    pub(super) fn deliver_updates(&self, prompt: &prompt::PromptSections) -> Result<bool> {
        let now = prompt.blocks();
        let project = prompt_build::project_text(prompt);
        let mut messages = self.agent.state().messages;
        let delivered = self.delivered.borrow().clone();
        let mut told = delivered.blocks.clone();
        let mut updates = Vec::new();
        for block in &now {
            if delivered.blocks.iter().any(|old| old.name == block.name && old.sha == block.sha) {
                continue;
            }
            let text = prompt
                .0
                .iter()
                .find(|section| section.name == block.name)
                .map_or("", |section| section.text.as_str());
            told.retain(|old| old.name != block.name);
            told.push(block.clone());
            updates.push(Update {
                text: format!("Instruction update: {} changed:\n{text}", block.name),
                told: told.clone(),
                project: (block.name == prompt_build::PROJECT_CONTEXT).then(|| Some(text.to_owned())),
            });
        }
        for old in &delivered.blocks {
            if now.iter().all(|block| block.name != old.name) {
                told.retain(|block| block.name != old.name);
                updates.push(Update {
                    text: format!("Instruction update: {} removed.", old.name),
                    told: told.clone(),
                    project: (old.name == prompt_build::PROJECT_CONTEXT).then_some(None),
                });
            }
        }
        if results_owed(&messages) {
            self.delivered.borrow_mut().project = project;
            return Ok(updates.is_empty());
        }
        if !updates.is_empty() {
            let front = self.session.borrow().frozen_prompt().map(|entry| entry.id);
            for update in updates {
                let mut details = json!({"origin": "frank-harness", "front": front, "blocks": update.told});
                if let Some(project) = update.project {
                    details["project"] = json!(project);
                }
                let message = Message::Custom(CustomMessage {
                    custom_type: INSTRUCTION_UPDATE.to_owned(),
                    content: UserMessageContent::Text(update.text),
                    display: false,
                    details: Some(details),
                    timestamp: now_ms(),
                });
                self.session.borrow_mut().append_message(message.clone())?;
                messages.push(message);
            }
            self.agent.replace_messages(messages)?;
        }
        *self.delivered.borrow_mut() = Delivered { blocks: now, project };
        Ok(true)
    }

    /// Stores the prompt the chat runs as a `system_prompt` entry, so a resume reuses it. Nothing is
    /// written when the stored base already has this fingerprint and context key. Call it after a
    /// fresh build is installed.
    pub(super) fn freeze(&self) -> Result<()> {
        let generation = self.shared.generation();
        let roots = prompt_roots(&generation.setup);
        let prompt = self.prompt.borrow();
        let text = prompt.render();
        let tools = self.frozen_tools();
        let fingerprint = frank_types::prompt_fingerprint(&text, &tools);
        let context_key = self.context_key(&generation, &self.row.borrow());
        if self
            .session
            .borrow()
            .frozen_prompt()
            .is_some_and(|stored| stored.fingerprint == fingerprint && stored.context_key == context_key)
        {
            return Ok(());
        }
        let entry = SystemPromptEntry {
            id: String::new(),
            parent_id: None,
            timestamp: String::new(),
            text: prompt::to_tokens(&text, &roots),
            tools: tools
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<_>>()?,
            blocks: prompt.blocks(),
            fingerprint,
            context_key,
        };
        self.session.borrow_mut().append_system_prompt(entry)?;
        Ok(())
    }

    /// The key the prompt a run on `row` sends is stored under, with the switches as they stand now.
    pub(super) fn context_key(&self, generation: &Generation, row: &ModelRow) -> String {
        let mut warnings = Vec::new();
        // The predicate lane_surface uses (`seat.is_none()`): no lane, or a lane naming no seat.
        let root_listed = if self.lane_seat().is_none() {
            root_skills(generation, &mut warnings).listed
        } else {
            Vec::new()
        };
        self.warnings.borrow_mut().extend(warnings);
        let root_skill_names: Vec<&str> = root_listed.iter().map(|skill| skill.name.as_str()).collect();
        let profile = generation.setup.selected_profile().name;
        prompt_key(
            &prompt_roots(&generation.setup),
            &self.overrides,
            profile_slot(&profile),
            row,
            self.plan.get(),
            self.vibe.get(),
            self.subagents.get(),
            &root_skill_names,
            &format!("{:?}", generation.setup.loaded.settings.get::<frank_settings::tools::ToolsSettings>()),
        )
    }

    /// Queues a settings notice for the chat's next turn. `line` is drawn in the chat as a settings row
    /// and reaches the model once; `model_note` reaches the model only, and is skipped when empty.
    /// Nothing is sent until the next `send` or `send_messages`.
    pub fn push_settings_notice(&self, line: String, model_note: String) {
        let mut queue = self.settings_notices.borrow_mut();
        queue.push(Message::Custom(CustomMessage {
            custom_type: "settings".into(),
            content: UserMessageContent::Text(line),
            display: true,
            details: Some(json!({"origin": "frank-harness", "customType": "settings"})),
            timestamp: now_ms(),
        }));
        if !model_note.is_empty() {
            queue.push(Message::Custom(CustomMessage {
                custom_type: "settings".into(),
                content: UserMessageContent::Text(model_note),
                display: false,
                details: Some(json!({"origin": "frank-harness", "customType": "settings"})),
                timestamp: now_ms(),
            }));
        }
    }

    /// The hidden model-only message for `note`.
    fn model_note_message(note: String) -> Message {
        Message::Custom(CustomMessage {
            custom_type: "inbox".into(),
            content: UserMessageContent::Text(note),
            display: false,
            details: Some(json!({"origin": "frank-harness", "customType": "inbox"})),
            timestamp: now_ms(),
        })
    }

    /// Queues a note for the chat's model alone: it reaches the model once with the next typed
    /// turn and is not drawn in the chat or stored in the user's message.
    pub fn push_model_note(&self, note: String) {
        self.settings_notices
            .borrow_mut()
            .push(Self::model_note_message(note));
    }

    /// Queues a hidden model note ahead of the next typed message sent into a running turn (a
    /// steer or a follow-up).
    pub fn queue_typed_note(&self, note: String) {
        self.typed_notes
            .borrow_mut()
            .push(Self::model_note_message(note));
    }

    /// Drops hidden notes queued for a typed message that was refused.
    pub fn clear_typed_notes(&self) {
        self.typed_notes.borrow_mut().clear();
    }

    pub(super) fn take_typed_notes(&self) -> Vec<Message> {
        std::mem::take(&mut *self.typed_notes.borrow_mut())
    }

    /// Takes the settings notices queued for the next turn, leaving the queue empty.
    fn take_settings_notices(&self) -> Vec<Message> {
        std::mem::take(&mut *self.settings_notices.borrow_mut())
    }

    /// Drains the diagnostics the last build collected. `Chat::new` prints them; `new_session` and
    /// `switch_session` leave them for the caller to show.
    pub fn take_warnings(&self) -> Vec<String> {
        let mut warnings = self.warnings.take();
        warnings.extend(self.registry.take_warnings());
        warnings
    }

    /// Moves what the extensions logged and the children queued since the last drain into the
    /// chat's warnings, so the mode shows them once its run ends.
    fn drain_notices(&self) {
        let mut warnings = self.warnings.borrow_mut();
        warnings.extend(self.registry.take_warnings());
        for extension in &self.registry.extensions {
            warnings.extend(extension.client.take_messages());
        }
        warnings.extend(self.callers.take_notices());
        warnings.extend(child::drain(&self.role_warnings));
    }

    /// The `--approve` or `--no-approve` choice the chat was built with. A new or switched session
    /// keeps it.
    pub fn trust_override(&self) -> Option<bool> {
        self.trust_override
    }

    /// The id of the session this chat saves to, from its header.
    pub fn session_id(&self) -> Option<String> {
        Some(self.session.borrow().header().id.clone())
    }

    /// The id the safety gate stamps on the tickets it raises. It is fixed when the chat opens,
    /// so it stays put when /fork or /clone gives the session a new header id.
    pub fn approval_session(&self) -> String {
        self.root.clone()
    }

    /// The folder the gate writes this chat's approval tickets to: `approvals.dir` under the folder the chat runs in.
    pub fn approval_dir(&self) -> PathBuf {
        let generation = self.shared.generation();
        let dir = generation
            .setup
            .cwd
            .join(&generation.setup.loaded.settings.get::<frank_settings::safety::ApprovalsSettings>().dir);
        dir
    }

    /// The file this chat's session is saved to, `None` for a chat that saves nothing.
    pub fn session_file(&self) -> Option<PathBuf> {
        self.session.borrow().path().map(Path::to_path_buf)
    }

    /// The shell policy this chat's `bash` tool runs with. A lane's chat carries its own. A root or
    /// project chat has none, so it gets a policy that only names its session file: every command its
    /// tool shell runs then sees it as `LAND_TRANSCRIPT`, and the change log records the write as the
    /// chat's. `None` for a chat that saves no session, as before.
    fn tool_shell(&self) -> Option<Rc<frank_tools::bash::ShellPolicy>> {
        Self::shell_for(self.shell.clone(), self.session_file())
    }

    /// The shell policy a chat's `bash` tool runs with, from the lane's own policy (`None` for a root
    /// or project chat) and the chat's session file. `build::tool_surface` (the first build, from
    /// `build_agent`) and `tool_shell` (every rebuild) both take it here, so both carry the transcript.
    pub(super) fn shell_for(
        lane: Option<Rc<frank_tools::bash::ShellPolicy>>,
        session_file: Option<PathBuf>,
    ) -> Option<Rc<frank_tools::bash::ShellPolicy>> {
        if let Some(shell) = lane {
            return Some(shell);
        }
        let transcript = std::cell::OnceCell::from(session_file?);
        Some(Rc::new(frank_tools::bash::ShellPolicy {
            env: Vec::new(),
            unset: Vec::new(),
            refuse: None,
            write: true,
            transcript,
        }))
    }

    /// Labels the user message `entry_id` the sink just persisted, on the blocking pool once the
    /// transcript writer has it, so the turn never waits on the judge and the message is not left to
    /// the archive pass's window. A chat that saves no session has nothing to label. A failure is
    /// printed; only `close` waits for the label.
    ///
    /// The same task then looks whether the message asks for a live ask again in other words, and leaves
    /// what it finds for `take_rewords`.
    ///
    /// A lane's message is never labelled: the typed filter (`asks.rs`) requires an empty lane, and the
    /// archive stores the header's. The entry sink and the archive pass archive it, so a lane does
    /// nothing here unless one of them is off, when this call still archives the file.
    fn record_user_ask(&self, entry_id: &str) {
        if self.no_session {
            return;
        }
        if self.session.borrow().header().lane.as_deref().is_some_and(|lane| !lane.is_empty()) {
            let generation = self.shared.generation();
            let search = generation.setup.global_only.settings.get::<SessionSearchSettings>();
            if search.enabled && search.archive_secs > 0 {
                return;
            }
        }
        let Some(path) = self.session_file() else {
            return;
        };
        let entry_id = entry_id.to_owned();
        let shared = Arc::<Shared>::clone(&self.shared);
        let mut asks = self.asks().asks;
        asks.retain(|ask| ask.plan.is_none());
        let rewords = Arc::clone(&self.rewords);
        let mut labels = self.ask_labels.borrow_mut();
        labels.retain(|label| !label.is_finished());
        labels.push(tokio::spawn(async move {
            // Holds no blocking thread while the writer drains.
            frank_session::session::store::transcript_written().await;
            let label = tokio::task::spawn_blocking(move || {
                let host = frank_tools_lanes::spawn_host::SpawnSource::current(&*shared);
                if let Some(warning) = label_user_message(&*host, &path, &entry_id) {
                    eprintln!("frank: warning: {warning}");
                }
                if asks.is_empty() {
                    return;
                }
                match reworded_user_message(&*host, &path, &entry_id, &asks) {
                    Ok(Some(reword)) => rewords
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(reword),
                    Ok(None) => {}
                    Err(error) => eprintln!("frank: warning: ask repeat: {error:#}"),
                }
            });
            // A label that panicked has no result to wait for.
            let _ = label.await;
        }));
    }

    /// The report a run the daemon ended without a model reply leaves in the session, written through
    /// the chat's own session so its leaf stays current. The identity is the lane's model, since the run
    /// ended before any reply of its own.
    pub fn append_report(&self, text: &str) -> Result<()> {
        self.append_reply(
            vec![AssistantContent::Text(TextContent {
                text: text.to_owned(),
            })],
            StopReason::Stop,
        )
    }

    /// The abort a resume the user cancelled leaves in the session. Without it the transcript still
    /// looks like a turn waiting for its reply, and the next start runs the turn the user cancelled.
    pub fn append_cancelled(&self) -> Result<()> {
        self.append_reply(Vec::new(), StopReason::Aborted)
    }

    /// Appends a `custom` entry of the daemon's own kind to this chat's transcript, through the
    /// chat's session so its leaf stays current. It stays in the tree and never enters model
    /// context (the daemon's CPU-throttle line is one).
    pub fn append_custom(&self, custom_type: &str, content: &str) -> Result<()> {
        self.session.borrow_mut().append_custom(custom_type, content)?;
        Ok(())
    }

    /// Writes the raw text of each refused `yield` call in `content` to the lane's folder, the directory
    /// the transcript sits in, as `refused-yield-<call id>.txt`. A chat that saves no session has no
    /// folder and keeps nothing. A failed write is printed and the reply is still saved.
    fn keep_refused_yields(&self, content: &[AssistantContent]) {
        let Some(dir) = self.session_file().and_then(|file| file.parent().map(Path::to_path_buf)) else {
            return;
        };
        for block in content {
            let AssistantContent::ToolCall(call) = block else { continue };
            if call.name != "yield" {
                continue;
            }
            let raw = call
                .arguments_error
                .as_deref()
                .and_then(|error| frank_ai::wire::split_raw_arguments(error).1);
            let Some(raw) = raw else { continue };
            let file = dir.join(frank_ai::wire::refused_yield_file_name(&call.id));
            if let Err(error) = std::fs::write(&file, raw) {
                eprintln!("frank: warning: could not keep the refused yield text in {}: {error}", file.display());
            }
        }
    }

    /// An assistant reply the daemon writes itself, through the chat's own session so its leaf stays
    /// current.
    fn append_reply(&self, content: Vec<AssistantContent>, stop_reason: StopReason) -> Result<()> {
        let (api, provider, model) = {
            let route = self.route.borrow();
            let current = &route.current().0.model;
            (current.api.clone(), current.provider.clone(), current.id.clone())
        };
        let error_message =
            matches!(stop_reason, StopReason::Aborted).then(|| "Request aborted".to_owned());
        let message = Message::Assistant(AssistantMessage {
            content,
            api,
            provider,
            model,
            response_model: None,
            response_id: None,
            usage: Usage::default(),
            stop_reason,
            error_message,
            timestamp: now_ms(),
            duration_ms: None,
            thinking_level: None,
            web_sources: Vec::new(),
            paused_blocks: Vec::new(),
            replay_key: None,
        });
        self.session.borrow_mut().append_message(message)?;
        Ok(())
    }

    /// The prompt receipt of the last run: one part per prompt section, and the hash of the body the
    /// run posted. `None` before the chat's first run.
    pub fn receipt(&self) -> Option<PromptReceipt> {
        self.receipt.borrow().clone()
    }

    /// `/session delete`: removes this session's file and every sidecar beside it, then starts an
    /// empty session in the same directory. Returns the paths removed, in name order. Refused while a
    /// reply runs, because the run in flight still writes to the session it would delete.
    pub async fn delete_session(&mut self) -> Result<Vec<PathBuf>> {
        if self.run.borrow().is_some() {
            bail!("a reply is running; delete the session once it ends");
        }
        self.refuse_running_work("deleting the session")?;
        if self.session_file().is_none() {
            bail!("this chat saves no session, so there is no file to delete");
        }
        let removed = self.session.borrow_mut().delete_files()?;
        self.new_session().await?;
        Ok(removed)
    }

    /// The directory this chat's sessions are saved in, the one the Sessions tab lists.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// The root whose project directories the `/resume` picker's all-projects scope reads.
    pub(crate) fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    /// The `[sessionPicker]` settings the `/resume` picker's search and preview read, from the
    /// current generation.
    pub(crate) fn session_picker_settings(
        &self,
    ) -> frank_settings::session_picker::SessionPickerSettings {
        self.shared
            .generation()
            .settings()
            .get::<frank_settings::session_picker::SessionPickerSettings>()
            .clone()
    }

    /// `text` with the history block of the session archive in front of it, for a message a user
    /// wrote: the past user messages of this workspace it matches, so a question he already asked
    /// is answered from the record instead of mined again. Only a root chat carries the block: a
    /// lane answers a brief, the archive holds the conversation the root is in, and a run that
    /// saves no session carries none. No block, a lane, or an unreadable archive leaves `text`.
    async fn with_recall<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.lane.is_some() || self.no_session {
            return Cow::Borrowed(text);
        }
        let generation = self.shared.generation();
        let block = prompt_build::recall_block(
            &generation.setup,
            &self.session_dir,
            self.session_file().as_deref(),
            text,
        )
        .await;
        if block.is_empty() {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(format!("{block}\n{text}"))
        }
    }

    /// The `all_roles` scope of `history_search` the current generation builds for this chat's directory:
    /// the index location, its views and the sessions root. `None` when `sessionSearch` is off.
    pub(crate) fn session_search_scope(
        &self,
    ) -> Option<frank_memory::tools::history::SessionScope> {
        let generation = self.shared.generation();
        session_scope(&generation.setup, &self.session_dir, &self.sessions_root)
    }

    /// The agent directory this chat's settings, skills and sessions resolve against.
    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    /// The run's budget. The clone shares the counters the loop spends from, so `spent` names
    /// the limit a lane ran out of.
    pub fn budget(&self) -> Budget {
        self.agent.budget()
    }

    /// The seconds this lane may run, or `None` when neither its seat nor its budget sets `wallSecs`.
    pub fn lane_wall_secs(&self) -> Option<u64> {
        *self.lane_wall_secs.borrow()
    }

    /// Changes the seconds this lane may run, `None` for no limit. A running wall timer follows it.
    pub fn set_lane_wall_secs(&self, secs: Option<u64>) {
        self.lane_wall_secs.send_replace(secs);
    }

    /// The wall limit as a wall timer reads it.
    pub fn watch_lane_wall_secs(&self) -> tokio::sync::watch::Receiver<Option<u64>> {
        self.lane_wall_secs.subscribe()
    }

    /// The `[panel]` settings the chat was built with.
    pub fn panel_settings(&self) -> frank_settings::panel::PanelSettings {
        self.panel.clone()
    }

    /// The `reloadBinary` settings the chat was built with.
    pub fn binary_reload(&self) -> frank_settings::Reload {
        self.reload
    }

    /// The background jobs in start order, read from the registry rather than the session journal.
    pub fn job_summaries(&self) -> Vec<frank_tools::jobs::JobSummary> {
        self.jobs.summaries()
    }

    /// The job registry the chat's tools and background jobs share.
    pub fn jobs(&self) -> &Arc<frank_tools::jobs::Jobs> {
        &self.jobs
    }

    /// Refuses an action that would drop this chat's running jobs and children: deleting the session
    /// file drops their results. The refusal names them and the way to end them on purpose.
    fn refuse_running_work(&self, action: &str) -> Result<()> {
        let work = self.running_work();
        if work.is_empty() {
            return Ok(());
        }
        bail!(
            "{} still running; wait for them, cancel a child lane with `frank lane cancel LANE` or the Agents tab's cancel, or ask the agent to cancel a job with the `jobs` tool, before {action}",
            work.join(", ")
        )
    }

    /// Starts an empty session in the same directory, with the chat's model: the `--model` it launched
    /// with, or the last `/model` pick (else the `chain` setting's first step, else the settings' model).
    /// The old MCP servers stop once the
    /// new chat is built. On an error the chat is unchanged.
    pub async fn new_session(&mut self) -> Result<()> {
        self.replace_session(None).await
    }

    /// `new_session` with the new session's header naming `parent` as its parent session, as given.
    /// Nothing checks that `parent` exists, as pi does not.
    pub async fn new_session_with_parent(&mut self, parent: &str) -> Result<()> {
        self.replace_session(Some(parent)).await
    }

    async fn replace_session(&mut self, parent: Option<&str>) -> Result<()> {
        let model = self.model_id.borrow().clone();
        let header_lane = self.session.borrow().header().lane.clone();
        // Only a chat built as a lane re-stamps its lane onto the replacement; a root chat
        // holding a lane-headed session must not (origin/main 1232aad9e4f).
        let lane = if self.lane.is_some() { header_lane } else { None };
        let trigger = self.lane.as_ref().and_then(|_| self.session.borrow().header().trigger);
        // The rebuild follows the launch flags, so a live `/plan` toggle rides along as an override.
        let overrides = RunOverrides {
            plan: self.plan.get(),
            no_subagents: !self.subagents.get(),
            // The editor's servers were given to this session; the new session id gets none.
            mcp_servers: Vec::new(),
            vibe: false,
            ..self.overrides.clone()
        };
        let mut next = Box::pin(build_agent(
            Some(&self.cwd),
            model.as_deref(),
            self.account.as_deref(),
            self.trust_override,
            &SessionFlags {
                no_session: self.no_session,
                continue_session: false,
                session: None,
                name: None,
                fork: None,
                session_id: None,
                claimed: None,
                lease_session: self.lease_session,
                session_dir: Some(&self.session_dir),
                overrides: &overrides,
            },
            self.ask.clone(),
            self.approvals.clone(),
            self.task_look.clone(),
            SessionStartReason::New,
            Rc::clone(&self.lanes),
            None,
            None,
            Some(&self.jobs),
            Some(Arc::clone(&self.children)),
            self.todo.is_lane(), // the new header is unstamped while it builds
            false,
        ))
        .await?;
        if let Some(parent) = parent {
            next.session.borrow_mut().set_parent_session(parent)?;
        }
        if let Some(lane) = lane {
            next.session.borrow_mut().set_lane(&lane);
        }
        if let Some(trigger) = trigger {
            next.session.borrow_mut().set_trigger(trigger);
        }
        self.carry_runtime(&next);
        // An explicit `session_dir` would become its own root, so the all-projects scope would collapse.
        next.sessions_root.clone_from(&self.sessions_root);
        let mut old = std::mem::replace(self, next);
        old.retire_into(self).await;
        Ok(())
    }

    /// Opens the session `session` names, and restores the model and level it recorded, unless the
    /// chat has a model (its launch `--model` or a `/model` pick) or a `chain` is set. `session` is
    /// an id, looked up in the directories `/resume` reads, or a file path resolved against this
    /// chat's working directory, so a client that holds no path of this machine names a session by
    /// its id. On an error the chat is unchanged.
    pub async fn switch_session(&mut self, session: &str) -> Result<()> {
        let roots = project_session_dirs(&self.sessions_root, &self.session_dir);
        let dirs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        let path = session_path(session, &dirs, &self.cwd)?;
        // A leased chat's own manager still holds the write lease on this file, so re-opening it would be refused.
        if self.lease_session && self.session_file().as_deref() == Some(path.as_path()) {
            return Ok(());
        }
        let text = path
            .to_str()
            .with_context(|| format!("session path {} is not UTF-8", path.display()))?;
        let model = self.model_id.borrow().clone();
        // The rebuild follows the launch flags, so a live `/plan` toggle rides along as an override.
        let overrides = RunOverrides {
            plan: self.plan.get(),
            no_subagents: !self.subagents.get(),
            vibe: false,
            ..self.overrides.clone()
        };
        // A switch keeps the generation this chat runs on: it reads no settings, theme or prompt
        // asset again, and the rebuild keeps that load when the session records the same profile.
        let generation = self.shared.generation();
        let mut reuse = overrides.profile.is_none().then(|| Reuse {
            built_stamp: self.built_stamp.get(),
            setup: Arc::clone(&generation.setup),
            shared: Arc::clone(&self.shared),
            mcp: None,
        });
        if let Some(reuse) = reuse.as_mut() {
            reuse.mcp = Some(&mut self.mcp);
        }
        let mut next = Box::pin(build_agent(
            Some(&self.cwd),
            model.as_deref(),
            self.account.as_deref(),
            self.trust_override,
            &SessionFlags {
                no_session: false,
                continue_session: false,
                session: Some(text),
                name: None,
                fork: None,
                session_id: None,
                claimed: None,
                lease_session: self.lease_session,
                session_dir: Some(&self.session_dir),
                overrides: &overrides,
            },
            self.ask.clone(),
            self.approvals.clone(),
            self.task_look.clone(),
            SessionStartReason::Resume,
            Rc::clone(&self.lanes),
            None,
            reuse,
            Some(&self.jobs),
            Some(Arc::clone(&self.children)),
            false, // resume: the saved header already names its lane
            false,
        ))
        .await?;
        self.carry_runtime(&next);
        // An explicit `session_dir` would become its own root, so the all-projects scope would collapse.
        next.sessions_root.clone_from(&self.sessions_root);
        let mut old = std::mem::replace(self, next);
        old.retire_into(self).await;
        self.readopt_children()?;
        Ok(())
    }

    /// The name the session holds now: the newest `session_info` name, trimmed.
    pub fn session_name(&self) -> Option<String> {
        self.session.borrow().session_name()
    }

    /// Appends `name` as a `session_info` entry. Returns the name recorded, which is the text
    /// trimmed with line breaks flattened. pi `setSessionName` (agent-session.ts:3967).
    /// pi also emits a `session_info_changed` extension event; it is sent here, once the entry is
    /// written.
    pub fn set_session_name(&self, name: &str) -> Result<String> {
        let recorded = self.session.borrow_mut().append_session_info(name)?;
        self.registry
            .emit_session_event(&self.root, EventName::SessionInfoChanged, || {
                SessionEvent::SessionInfoChanged {
                    name: Some(recorded.clone()),
                }
            });
        Ok(recorded)
    }

    /// Appends a label for entry `id` as a child of the leaf. A blank label, or `None`, clears it,
    /// and the answer is the label the entry carries afterwards. An id the session does not hold is
    /// an error, and nothing is written. pi `setLabel`
    /// (agent-session.ts:3445@746d995) writes the same entry; the label reaches the tree at once
    /// here, because the reader resolves labels from the entries rather than from a side index.
    pub fn set_label(&self, id: &str, label: Option<&str>) -> Result<Option<String>> {
        let mut session = self.session.borrow_mut();
        session.append_label_change(id, label)?;
        Ok(session.labels().get(id).cloned())
    }

    /// The magic keywords this chat applies, in the order the settings list them. The input box
    /// highlights them, so a client reads the same list the turn obeys.
    pub fn magic_words(&self) -> Vec<String> {
        self.shared
            .generation()
            .settings()
            .get::<MagicKeywordsSettings>()
            .words
            .keys()
            .cloned()
            .collect()
    }

    /// Appends `text` as the session title after [`frank_session::session::sanitize_session_title`] makes it
    /// one line and cuts it to `session.titleMaxChars`. A blank title is an error, so `/title`
    /// given only spaces shows the current title instead of blanking it.
    pub fn set_session_title(&self, text: &str) -> Result<String> {
        let title = frank_session::session::sanitize_session_title(
            text,
            self.next_turn.borrow().title_max_chars,
        )
        .map_err(|reason| anyhow::anyhow!(reason))?;
        self.set_session_name(&title)
    }

    /// The header line of the session this chat has open: its id, timestamp and parent session.
    pub fn session_header(&self) -> SessionHeader {
        self.session.borrow().header().clone()
    }

    /// `row` of each session file line the store skipped when it read this session. The lines are
    /// borrowed, not copied.
    pub fn tombstones<T>(&self, row: impl FnMut(&Tombstone) -> T) -> Vec<T> {
        self.session.borrow().tombstones().iter().map(row).collect()
    }

    /// Moves the leaf back to just before the `turns`-th user turn from the end of the branch and
    /// reports the seqs it kept and removed. The agent then runs the shortened branch.
    pub fn rewind(&self, turns: usize) -> Result<RewindOutcome> {
        let outcome = self.session.borrow_mut().rewind(turns)?;
        self.btw_thread.borrow_mut().clear();
        self.replace_from_session()?;
        self.freeze_after_move();
        Ok(outcome)
    }

    /// The record of the file changes of this session's last turn that changed a file.
    fn change_log(&self) -> ChangeLog {
        let generation = self.shared.generation();
        ChangeLog::new(
            &self.agent_dir.join("scratch"),
            generation.settings().get::<ReadToolSettings>(),
            &self.session.borrow().header().id,
        )
    }

    /// Puts the files the last turn's `edit` and `write` calls changed back, or, with `redo` or
    /// after an earlier undo, puts the turn's versions back. The conversation does not change.
    pub async fn undo(&self, redo: bool) -> Result<Undone> {
        self.change_log().undo(redo, &self.cwd).await
    }

    /// What a turn that starts now records its file changes with.
    fn turn_changes(&self) -> TurnChanges {
        let generation = self.shared.generation();
        let tools = generation.settings().get::<ToolsSettings>();
        let local = |own: &str| {
            let own = own.trim();
            let host = if own.is_empty() { tools.host.as_str() } else { own };
            HostSpec::parse(host).is_ok_and(|host| host.is_local())
        };
        TurnChanges {
            recorder: Arc::new(TurnRecorder::new(self.change_log())),
            cwd: self.cwd.clone(),
            tools: [("edit", &tools.edit.host), ("write", &tools.write.host)]
                .into_iter()
                .filter(|(_, host)| local(host))
                .map(|(name, _)| name)
                .collect(),
            conflicts: Arc::clone(&self.conflicts),
        }
    }

    /// Stores the prompt after the leaf has moved. The move already happened, so a failed store is a
    /// warning in the chat, not an error for the caller.
    fn freeze_after_move(&self) {
        if let Err(error) = self.freeze() {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: could not store the prompt after the tree move: {error:#}"
            ));
        }
    }

    /// Rebuilds the agent's transcript from the branch the session holds. A rewind, a branch move and
    /// a handoff each change the branch and then call this, so the next provider request reads it.
    fn replace_from_session(&self) -> Result<()> {
        let messages = self
            .session
            .borrow()
            .build_session_context(Some(self.bash_run_context_bytes()))?
            .messages;
        self.agent.replace_messages(messages)
    }

    /// Forks the session at `seq`, or at the last entry when `seq` is past the end, and makes the
    /// child current. The agent then runs the child's branch.
    pub fn fork_at(&self, seq: usize) -> Result<ForkAt> {
        let mut session = self.session.borrow_mut();
        let parent = session.path().map(Path::to_path_buf);
        let fork = frank_session::session::fork_at_keep_lane(&mut session, seq, self.lane.is_some())?;
        self.warnings.borrow_mut().extend(carry_todo(&session, parent.as_deref(), session.path())?);
        self.agent.replace_messages(
            session
                .build_session_context(Some(self.bash_run_context_bytes()))?
                .messages,
        )?;
        Ok(fork)
    }

    /// The newest messages of `history` that fit `max_bytes`, without reading the bodies that
    /// window leaves out. `(messages, first_index, total, older_bytes)`.
    pub fn history_page(
        &self,
        max_bytes: usize,
    ) -> impl Future<Output = Result<(Revision, (Vec<Message>, usize, usize, u64))>> + use<> {
        let cap = self.bash_run_context_bytes();
        self.read_off_loop(move |reader| {
            let page = reader.context_page(Some(cap), max_bytes)?;
            Ok((reader.revision().clone(), page))
        })
    }

    /// A `history_page` read at `since` with what the session appended after it, read here and
    /// now. `None` when the history was rewritten since, so the page is read again. See
    /// `SessionManager::extend_page`.
    pub fn catch_up_history_page(
        &self,
        since: &Revision,
        page: (Vec<Message>, usize, usize, u64),
        max_bytes: usize,
    ) -> Result<Option<(Vec<Message>, usize, usize, u64)>> {
        let cap = self.bash_run_context_bytes();
        self.session
            .borrow()
            .extend_page(since, page, Some(cap), max_bytes)
    }

    /// A read-only copy of the session, for history reads while a command holds this chat.
    pub fn session_reader(&self) -> Result<SessionReader> {
        self.session.borrow().reader()
    }

    /// Runs `read` on the blocking pool over a snapshot of the session. The snapshot is taken before
    /// this returns, so no borrow of the session lives across an await.
    pub(crate) fn read_off_loop<T, F>(&self, read: F) -> impl Future<Output = Result<T>> + use<T, F>
    where
        T: Send + 'static,
        F: FnOnce(SessionReader) -> Result<T> + Send + 'static,
    {
        let reader = self.session.borrow().reader();
        async move {
            let reader = reader?;
            crate::rpc_port::on_blocking_pool(move || read(reader)).await
        }
    }

    /// The messages of the current session's context, as the model sees them.
    pub fn history(&self) -> Result<Vec<Message>> {
        let before = frank_session::session::session_body_bytes_read();
        let messages = self
            .session
            .borrow()
            .build_session_context(Some(self.bash_run_context_bytes()))?
            .messages;
        if std::env::var_os("FRANK_SESSION_BODY_BYTES").is_some() {
            eprintln!(
                "frank: session body bytes read {}",
                frank_session::session::session_body_bytes_read() - before
            );
            let digest = <sha2::Sha256 as sha2::Digest>::digest(
                serde_json::to_vec(&messages).unwrap_or_default(),
            );
            eprintln!("frank: session context sha256 {:x}", digest);
        }
        Ok(messages)
    }

    /// `history` for a reader that takes the messages once and keeps none: a resume, a turn's
    /// settle, an RPC read. It builds the window without filling the session's context cache, so
    /// the messages are not held twice (the agent's transcript and the cache).
    pub fn history_once(&self) -> Result<Vec<Message>> {
        Ok(self
            .session
            .borrow()
            .build_session_context_handoff(Some(self.bash_run_context_bytes()))?
            .messages)
    }

    /// The messages the daemon panel's seed reads from the session's context: the `todo` and
    /// `task` tool results the context keeps, the newest assistant reply and where the newest
    /// reply ends. Read without building the rest of the context.
    pub fn panel_seed(&self) -> Result<Vec<Message>> {
        self.session
            .borrow()
            .panel_seed_messages(&|name| is_roster_name(name))
    }

    /// The messages the agent's transcript holds now, cloned, without reading the session file.
    /// Between runs for a resume this is the window `assemble` installed with `replace_messages`:
    /// the same `build_session_context_handoff` result `history_once` would rebuild from disk.
    pub fn seeded_history(&self) -> Vec<Message> {
        self.agent.with_messages(<[Message]>::to_vec)
    }

    /// When the branch's newest assistant reply was written. See
    /// `SessionManager::last_reply_written_ms`.
    pub fn last_reply_written_ms(&self) -> Result<Option<u64>> {
        self.session.borrow().last_reply_written_ms()
    }

    /// The first user message of the current session's context, without cloning the rest. It is
    /// built with the bash cap `history` uses, so it is `history`'s first user message exactly.
    pub fn first_user_message(&self) -> Result<Option<Message>> {
        self.session
            .borrow()
            .first_user_message(Some(self.bash_run_context_bytes()))
    }

    /// The token and cost totals over the current branch's assistant replies.
    pub fn usage_totals(&self) -> frank_session::session::store::SessionTotals {
        self.session.borrow().usage_totals()
    }

    /// The end the branch's last reply left the session in, read from the transcript with the same rule as `seeded_end`. The walk stops at the first user or assistant message, so it reads only the tail.
    pub fn last_reply_end(&self) -> anyhow::Result<Option<crate::panel::ReplyEnd>> {
        // Chat's fields live in runtime.rs, outside this unit's target, so the per-session memo
        // sits in thread-local storage keyed by the session `Rc` (weak, so nothing is kept alive).
        std::thread_local! {
            static LAST_REPLY_END: RefCell<Vec<(std::rc::Weak<RefCell<SessionManager>>, Revision, Option<crate::panel::ReplyEnd>)>> = const { RefCell::new(Vec::new()) };
        }
        let before = self.session.borrow().revision();
        let cached = LAST_REPLY_END.with(|memo| {
            memo.borrow()
                .iter()
                .find_map(|(weak, revision, value)| {
                    if *revision == before
                        && weak
                            .upgrade()
                            .is_some_and(|session| Rc::ptr_eq(&session, &self.session))
                    {
                        Some(*value)
                    } else {
                        None
                    }
                })
        });
        if let Some(value) = cached {
            return Ok(value);
        }
        let mut outcome = Ok(None);
        {
            let session = self.session.borrow();
            for message in session.branch_messages_newest_first() {
                match message {
                    Ok(message) => {
                        if let Some(end) = crate::panel::end_of(&message) {
                            outcome = Ok(end);
                            break;
                        }
                    }
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
        }
        let after = self.session.borrow().revision();
        if before == after && let Ok(value) = &outcome {
            LAST_REPLY_END.with(|memo| {
                let mut memo = memo.borrow_mut();
                memo.retain(|(weak, _, _)| {
                    weak.upgrade()
                        .is_some_and(|session| !Rc::ptr_eq(&session, &self.session))
                });
                memo.push((Rc::downgrade(&self.session), after, *value));
            });
        }
        outcome
    }

    /// Journals this chat's background jobs to `journal` and re-adopts the ones it holds. See
    /// `Jobs::adopt_journal`. A journaled answer for an ask that is no longer open on the branch is
    /// dropped from the journal; one for an open ask is restored to the inbox. When a question has
    /// more than one journaled answer, only the newest is restored.
    pub fn adopt_jobs_journal(&self, journal: &Path) {
        self.jobs.adopt_journal(journal);
        let pending = self.jobs.pending_answers();
        let open = match pending.first().map(|_| self.branch_open_questions()) {
            Some(Err(error)) => {
                eprintln!(
                    "frank-coding: the session branch cannot be read, so its pending answers stay journaled: {error:#}"
                );
                return;
            }
            read => read.and_then(Result::ok).unwrap_or_default(),
        };
        for (index, (ask, body)) in pending.iter().enumerate() {
            if self.answers.queued(ask) {
                continue;
            }
            // A question answered again after a dropped answer has two records: only the newest is delivered.
            let superseded = pending[index + 1..].iter().any(|(later, _)| later == ask);
            if !superseded && open.iter().any(|question| &question.id == ask) {
                self.answers.restore_answer(ask, body);
            } else {
                self.jobs.take_answer(ask, body);
            }
        }
    }

    /// The background jobs of this chat that are still running.
    pub fn running_jobs(&self) -> usize {
        self.jobs.summaries().iter().filter(|job| job.running).count()
    }

    /// Every conversation message on the current branch, root to leaf. Compaction is ignored, so
    /// this is the full history, not what the model sees. The todo tool restores from the same branch.
    pub fn branch_messages(&self) -> Result<Vec<Message>> {
        self.session.borrow().branch_messages()
    }

    /// The earliest timestamp among the branch's context heads, from the loaded session. A chat
    /// client used to re-read the whole session file for this before drawing a windowed transcript.
    pub fn branch_message_floor_ms(&self) -> Option<i64> {
        self.session.borrow().branch_message_floor_ms()
    }

    /// The asks the current branch's transcript shows open. Pass them through `still_open` before
    /// raising them.
    pub fn open_questions(
        &self,
    ) -> impl Future<Output = Result<(Revision, Vec<OpenQuestion>)>> + use<> {
        let text = self.ask_text();
        self.read_off_loop(move |reader| {
            let asks = if reader.branch_has_message_role(Role::ToolResult) {
                open_questions_in(
                    &reader.branch_messages_roles(&[Role::ToolResult, Role::User])?,
                    &text,
                )
            } else {
                Vec::new()
            };
            Ok((reader.revision().clone(), asks))
        })
    }

    /// An `open_questions` read at `since` brought up to date with the messages appended after it.
    /// `None` when the history was rewritten since, so the questions are read again.
    pub fn catch_up_open_questions(
        &self,
        since: &Revision,
        mut asks: Vec<OpenQuestion>,
    ) -> Result<Option<Vec<OpenQuestion>>> {
        let appended = self.session.borrow().branch_messages_since(since)?;
        Ok(appended.map(|appended| {
            extend_open_questions(&mut asks, &appended, &self.ask_text());
            asks
        }))
    }

    /// The asks of `open_questions` to raise again for a client that attaches. An ask whose answer
    /// is queued in the inbox is not raised again; an answer that is not queued (for example one a
    /// refused wake turn dropped) raises the question again.
    pub fn still_open(&self, mut asks: Vec<OpenQuestion>) -> Vec<OpenQuestion> {
        asks.retain(|question| !self.answers.queued(&question.id));
        asks
    }

    /// The asks open on the current branch, before any answer the journal holds is taken into account.
    fn branch_open_questions(&self) -> Result<Vec<OpenQuestion>> {
        let session = self.session.borrow();
        if !session.branch_has_message_role(Role::ToolResult) {
            return Ok(Vec::new());
        }
        let messages = session.branch_messages_roles(&[Role::ToolResult, Role::User])?;
        Ok(open_questions_in(&messages, &self.ask_text()))
    }

    /// Delivers the answers to an ask no tool is waiting on, such as one a handover restored: the
    /// answer message goes to the inbox the way an answer to a running ask does.
    pub fn deliver_answer(
        &self,
        id: &str,
        questions: &[frank_types::Question],
        answers: Vec<frank_types::Answer>,
    ) {
        let body = answer_message(&self.ask_text(), id, questions, &answers);
        self.answers.push_answer(id, &body);
    }

    fn ask_text(&self) -> frank_config::text::AskText {
        self.shared.generation().setup.app.text_table.tools.ask.clone()
    }

    /// The session tree `/tree` shows: every entry in file order.
    pub fn tree(&self) -> Result<Vec<SessionEntry>> {
        Ok(self
            .session
            .borrow()
            .entries()?
            .into_iter()
            .map(Cow::into_owned)
            .collect())
    }

    /// The branch's entries that are not messages: the compactions, the goal, the labels and the
    /// rest of the controls a client replays a session's shape from without the transcript.
    pub fn control_entries(&self) -> Result<Vec<SessionEntry>> {
        let session = self.session.borrow();
        let entries = session
            .entries_of_kinds(true, |kind| !matches!(kind, Kind::Message(_)))?
            .into_iter()
            .map(Cow::into_owned)
            .collect();
        Ok(entries)
    }

    /// The newest run of each mirror list in `views`, from the index `first` answers given the
    /// list's place in `views` and each item's serialized length. The items are those of
    /// `history`, `branch_messages`, `control_entries` and `tree`, the user messages a fork can
    /// start from, and the roster's tool results, built only for the runs.
    pub fn transcript_tails(
        &self,
        views: &[frank_rpc::port::TranscriptView],
        first: &mut dyn FnMut(usize, &[usize]) -> usize,
    ) -> Result<Vec<Vec<serde_json::Value>>> {
        use frank_rpc::port::TranscriptView as Asked;
        use frank_session::session::store::TranscriptView as Stored;
        let views: Vec<Stored<'_>> = views
            .iter()
            .map(|view| match view {
                Asked::Messages => Stored::Context {
                    bash_run_cap: Some(self.bash_run_context_bytes()),
                },
                Asked::Branch => Stored::Branch,
                Asked::Roster => Stored::Results(&is_roster_result),
                Asked::Control => Stored::Controls,
                Asked::Tree => Stored::Tree,
                Asked::Forks => Stored::Forks,
            })
            .collect();
        self.session.borrow().view_tails(&views, first)
    }

    /// Whether a round is open on the branch at `at_ms`. See `SessionManager::round_open_at`.
    pub fn round_open_at(&self, at_ms: i64) -> Result<bool> {
        self.session.borrow().round_open_at(at_ms)
    }

    /// The leaf id `/tree` opens on.
    pub fn leaf_id(&self) -> Option<String> {
        self.session.borrow().leaf_id().map(str::to_owned)
    }

    /// Whether the chat has the todo reminder: `todo.reminders` is on and the `todo` tool is offered.
    pub fn todo_reminders_on(&self) -> bool {
        self.todo_reminders
    }

    /// The error a lane that ends on `report` settles with for what its job still owes its todo list, by the
    /// reminder's own rule (`todo_reminder::owed`). `hand_in` is whether `report` is an accepted `yield`, judged as the
    /// hand-in refusal judges it. `None` when it owes nothing or has no reminder.
    pub async fn owed_todos(&self, report: &serde_json::Value, hand_in: bool) -> Result<Option<String>> {
        if !self.todo_reminders {
            return Ok(None);
        }
        let (brief, check) = {
            let session = self.session.borrow();
            let check = crate::todo_reminder::SkipCheck::of(&self.shared.generation().setup, &session);
            (session.original_brief()?, check)
        };
        let owed = crate::todo_reminder::owed(&self.todo, brief.as_deref(), report, &check, hand_in).await;
        Ok(owed.map(|owed| owed.error()))
    }

    /// The complete finish plan, including done and blocked items.
    pub fn todo_phases(&self) -> Vec<TodoPhase> {
        self.todo.phases()
    }

    /// The todo items the session's list still holds pending or in progress, in list order.
    pub fn open_todos(&self) -> Vec<String> {
        self.todo
            .phases()
            .iter()
            .flat_map(|phase| &phase.tasks)
            .filter(|item| {
                matches!(
                    item.status,
                    frank_tool_api::todo::TodoStatus::Pending
                        | frank_tool_api::todo::TodoStatus::InProgress
                )
            })
            .map(|item| item.content.clone())
            .collect()
    }

    /// The seq of the entry the leaf points at, `None` when the session has no leaf.
    pub fn leaf_seq(&self) -> Option<usize> {
        let session = self.session.borrow();
        session.seq_of(session.leaf_id()?)
    }

    /// Moves the leaf to the entry `id`, as pi `navigateTree` does (agent-session.ts:4117-4127@746d995).
    /// A user message moves the leaf to its parent, or before the first entry when it has none, and
    /// its text comes back for the input box. Any other entry becomes the leaf. The agent then runs
    /// the branch that ends there, at the thinking level that branch recorded. A `custom` entry of
    /// type `tree_move` is appended under the new leaf so a reopen lands there, and the next prompt
    /// appends under it. `session_before_tree` hooks run
    /// first and may cancel the move or label the entry `id`.
    pub async fn navigate(&self, id: &str) -> Result<Navigated> {
        let (target, _) = self.move_target(id)?;
        let cancel = CancellationToken::new();
        let answer = self.before_tree(id, target.as_deref(), false, None, &cancel).await?;
        let moved = self.move_to(id)?;
        if let Some(label) = answer.and_then(|answer| answer.label) {
            self.set_label(id, Some(&label))?;
        }
        Ok(moved)
    }

    /// The move [`Self::navigate`] makes, with no hook: replay is not a user moving in the tree.
    pub(crate) fn move_to(&self, id: &str) -> Result<Navigated> {
        let (target, editor_text) = self.move_target(id)?;
        self.move_leaf(target.as_deref(), None, None, None)?;
        self.freeze_after_move();
        Ok(Navigated { editor_text })
    }

    /// The most recent turn call on the active branch that ended on a reply. A compaction's summary
    /// call is skipped, so the footer shows the turn. The footer seeds from it
    /// after a resume, since the calls are session entries and not messages.
    /// A child's calls sit on the parent's branch too, so calls with a lane are skipped: the footer shows the session's own turn.
    pub fn last_call(&self) -> Result<Option<Call>> {
        Self::last_turn_call(&self.session.borrow())
    }

    /// `last_call` of a session that has no chat yet.
    pub(super) fn last_turn_call(session: &SessionManager) -> Result<Option<Call>> {
        session.newest_call(&|call| {
            call.purpose == Purpose::Turn && call.lane.is_none() && completed_reply(call)
        })
    }

    /// Sends `text` as one user message and runs the model until its reply and tool traffic
    /// finish. Each message the run finishes is appended to the session as it ends. The exchange
    /// stays in the transcript for the next `send`. A compaction runs before the run when the last
    /// reply left the context past the window, and after the run when this one did. A compaction
    /// that fails does not fail the run: it comes back as the `Some` of the result.
    /// When the run overflows the model's context window and compaction is enabled, the failed
    /// attempt is left out of the session, the session is compacted once, and the same turn
    /// continues once from the compacted transcript. After a second overflow, or a recovery that cannot
    /// compact, the turn continues once more with its tool results cut and its images removed; when
    /// that does not fit either it fails with `RECOVERY_FAILED`. A cancel during the recovery compaction ends the turn
    /// without an error.
    /// A `/skill:name args` line is expanded before the model sees it, to the skill's `<skill>`
    /// block or, with `skillInvocation = "reference"`, to a block naming the skill and its path,
    /// and a `/playbook:name args` line to the playbook's step prompt. A `/name args` line
    /// naming a prompt template is expanded after skills and playbooks. An unknown `/skill:` name
    /// passes through unchanged. A skill file that cannot be read, or an unknown `/playbook:` name,
    /// is an `Err`, and nothing is sent.
    /// The root's UserPromptSubmit hooks see `text` first, tagged with the source that sent it. A
    /// block ends the call with an error, and nothing is sent.
    /// A magic keyword in the expanded prompt appends its instruction to what the model reads and
    /// raises the level this turn runs at. The level the session holds comes back when the turn
    /// ends, so the footer and the next turn are unaffected.
    pub async fn send(
        &self,
        text: &str,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        self.send_from(PromptSource::Interactive, text, cancel, on_event)
            .await
    }

    /// `send`, for text the host wrote rather than the user typed: `source` tells the hooks which.
    pub async fn send_from(
        &self,
        source: PromptSource,
        text: &str,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        self.send_sourced(source, text, Vec::new(), None, cancel, on_event)
            .await
    }

    /// Reads the settings again when a settings file changed since the generation read them, and
    /// points the agent's stream at the options that came back. A changed generation also marks the
    /// surface for rebuild, so the next turn's settle installs the tools and the spawn gate the new
    /// settings decide, before its first request.
    fn refresh_next_turn(&self) -> Result<()> {
        // On a shared host generation another chat may have performed this reload first, so the
        // reload's return alone would leave this chat pointing at the old settings for good.
        self.shared.reload_settings_if_stale();
        let generation = self.shared.generation();
        if generation.id == self.seen_generation.get() {
            return Ok(());
        }
        self.rebuild_pending.set(true);
        self.advisor.set(Self::advisor_for(
            self.lane.is_none(),
            &self.overrides,
            generation.settings(),
            self.no_session,
        ));
        self.load_next_turn(generation.settings());
        let disabled = generation.disabled_providers();
        self.follow_default(&generation)?;
        let accounts_changed = !Arc::ptr_eq(&generation.accounts, &self.accounts.borrow());
        if accounts_changed || disabled != self.disabled.borrow().as_slice() {
            let used = self.route.borrow().current().1.map(|row| row.label.clone());
            let mut route = match self.chain.borrow().as_deref() {
                Some(name) => accounts::route_for_chain(
                    name,
                    &generation.accounts,
                    &self.agent_dir,
                    self.account.as_deref(),
                    self.cooldown,
                    disabled,
                )?,
                None => {
                    let row = self.row_for_route(self.row.borrow().clone());
                    accounts::route_for_row(
                        &row,
                        &generation.accounts,
                        &self.agent_dir,
                        self.account.as_deref(),
                        self.cooldown,
                        disabled,
                    )?
                }
            }
            .rotated(self.rotation);
            if let Some(label) = &used {
                route.start_on_account(label);
            }
            *self.accounts.borrow_mut() = Arc::clone(&generation.accounts);
            *self.disabled.borrow_mut() = disabled.to_vec();
            *self.pending_route.borrow_mut() = None;
            *self.route.borrow_mut() = route;
        }
        self.seen_generation.set(generation.id);
        let row = self.row.borrow().clone();
        self.point_stream(&row)
    }

    /// Moves an idle chat to the usable default model when its provider is switched off, the conversation
    /// kept, and drops its own `/model` pick then. A chat on the default the settings name, with no pick,
    /// follows that default when it changes. A pick stays unless its provider is off. Runs before the route
    /// rebuild, so the rebuild routes the model the chat moved to.
    fn follow_default(&self, generation: &Generation) -> Result<()> {
        if self.lane.is_some() {
            return Ok(());
        }
        let disabled = generation.disabled_providers();
        let row = self.row.borrow().clone();
        let off = accounts::is_off(&row, disabled);
        let known = self
            .followed_default
            .borrow()
            .clone()
            .or_else(|| self.default_model.clone());
        let on_default = known
            .is_some_and(|(provider, id)| provider == row.model.provider && id == row.model.id);
        let picked = self.model_id.borrow().is_some();
        if !off && (picked || !on_default) {
            return Ok(());
        }
        // A fault in the default or its route keeps the route the chat has, unless its provider is off: then the
        // route's refusal ends the turn, as it did before the default was followed.
        let keep = |error: anyhow::Error| -> Result<()> {
            if off {
                return Err(error);
            }
            self.warnings.borrow_mut().push(format!(
                "frank: warning: the default model did not take over, the chat keeps {}/{}: {error:#}",
                row.model.provider, row.model.id
            ));
            Ok(())
        };
        let next = match usable_default_model(
            &generation.setup.loaded,
            &generation.setup.app,
            &generation.catalog,
            disabled,
        ) {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(()),
            Err(error) => return keep(error),
        };
        if next.model.provider == row.model.provider && next.model.id == row.model.id {
            *self.followed_default.borrow_mut() = Some((next.model.provider, next.model.id));
            return Ok(());
        }
        let next = self.row_for_route(next);
        let route = match accounts::route_for_row(
            &next,
            &generation.accounts,
            &self.agent_dir,
            None,
            self.cooldown,
            disabled,
        ) {
            Ok(route) => route.rotated(self.rotation),
            Err(error) => return keep(error),
        };
        let followed = (next.model.provider.clone(), next.model.id.clone());
        self.switch_row(
            next,
            ChatRoute {
                route,
                chain: None,
                pinned: false,
            },
            ModelSource::Restored,
            !self.in_turn.get(),
        )?;
        *self.followed_default.borrow_mut() = Some(followed);
        // The tools and prompt of the model moved to install at the next settle, as a switch leaves them.
        self.rebuild_pending.set(true);
        if off {
            *self.model_id.borrow_mut() = None;
        }
        Ok(())
    }

    /// The check a run makes before each request and at each wait tick (the `refresh` of `Agent::prompt`). When the
    /// provider the route serves is switched off, the run moves to a usable model before its next request goes out,
    /// and keeps its conversation. The route's current row decides, not the roster row, so a lane that a fallback
    /// moved onto the switched-off provider is caught too. The move stages through `switch_row` with `idle` false:
    /// the run takes it at its next boundary, and a waiting call is woken. With no usable model the next send is
    /// refused (`off_refusal`), since it would go to the switched-off provider.
    pub(super) fn move_off_serving(&self) {
        if self.pending_route.borrow().is_some() {
            return;
        }
        self.shared.reload_settings_if_stale();
        let generation = self.shared.generation();
        let disabled = generation.disabled_providers();
        let serving = self.route.borrow().current().0.clone();
        if !accounts::is_off(&serving, disabled) {
            self.off_refusal.borrow_mut().take();
            return;
        }
        let moved = self.usable_route(&generation, &serving).and_then(|(row, next)| {
            let followed = (row.model.provider.clone(), row.model.id.clone());
            self.switch_row(row, next, ModelSource::Restored, false)
                .map(|(notice, _)| (notice, followed))
        });
        match moved {
            Ok((notice, followed)) => {
                self.off_refusal.borrow_mut().take();
                // The bookkeeping the idle path keeps for a move off a switched-off model (`follow_default`): the
                // row moved onto is the one followed, so `follow_default` compares against it when the default
                // comes back on, and a pick of the switched-off model is dropped.
                *self.followed_default.borrow_mut() = Some(followed);
                *self.model_id.borrow_mut() = None;
                if let Some(notice) = notice {
                    self.warnings.borrow_mut().push(notice);
                }
            }
            Err(error) => *self.off_refusal.borrow_mut() = Some(format!("{error:#}")),
        }
    }

    /// The route and row a run moves to off a switched-off provider: the current route's first step whose provider is
    /// on, else the chat's chain (`route_for_chain` skips disabled steps), else the model a run with no `--model`
    /// starts on (`default_model_for_run`). The accounts file is read now: `provider off` rewrites the chains in it,
    /// and the generation's snapshot keeps the chains of its last load. With no usable model the error names the
    /// switched-off providers (`(disabledProviders)`), which revival reads.
    fn usable_route(&self, generation: &Generation, serving: &ModelRow) -> Result<(ModelRow, ChatRoute)> {
        let disabled = generation.disabled_providers();
        let auth_dir = accounts::auth_dir(generation.setup.global_only.settings.auth_dir.as_deref());
        let file = accounts::load(&self.agent_dir, auth_dir)?.file;
        let on: Vec<ModelRow> = self
            .route
            .borrow()
            .steps
            .iter()
            .map(|step| step.row.clone())
            .filter(|row| !accounts::is_off(row, disabled))
            .collect();
        let mut route_error = None;
        if !on.is_empty() {
            match accounts::route_for_rows(&on, &file, &self.agent_dir, None, self.cooldown, disabled) {
                Ok(route) => {
                    let route = route.rotated(self.rotation);
                    let row = route.current().0.clone();
                    return Ok((
                        row,
                        ChatRoute {
                            route,
                            chain: None,
                            pinned: false,
                        },
                    ));
                }
                Err(error) => route_error = Some(error),
            }
        }
        let chain = self.chain.borrow().clone();
        let mut chain_error = None;
        if let Some(name) = &chain {
            match accounts::route_for_chain(
                name,
                &file,
                &self.agent_dir,
                self.account.as_deref(),
                self.cooldown,
                disabled,
            ) {
                Ok(route) => {
                    let route = route.rotated(self.rotation);
                    let row = route.current().0.clone();
                    return Ok((
                        row,
                        ChatRoute {
                            route,
                            chain: chain.clone(),
                            pinned: false,
                        },
                    ));
                }
                Err(error) => chain_error = Some(error),
            }
        }
        let next = match default_model_for_run(
            &generation.setup,
            &generation.setup.loaded,
            &generation.setup.app,
            &generation.catalog,
            &file,
            disabled,
        ) {
            Ok(next) => next,
            Err(error) => {
                return Err(route_error.or(chain_error).unwrap_or(error).context(format!(
                    "{} is switched off, and no other provider has a usable model {}",
                    serving.model.provider,
                    frank_types::FailureCode::PROVIDERS_OFF
                )));
            }
        };
        let row = self.row_for_route(next);
        let route = accounts::route_for_row(
            &row,
            &file,
            &self.agent_dir,
            None,
            self.cooldown,
            disabled,
        )?
        .rotated(self.rotation);
        Ok((
            row,
            ChatRoute {
                route,
                chain: None,
                pinned: false,
            },
        ))
    }

    /// The `[compaction]` settings of this chat's project as they stand now: the same refresh a
    /// turn start performs, so idle compaction tests and cuts by the live project rows, not the
    /// daemon-start snapshot. Re-reads the settings files when they changed since the last turn.
    pub fn compaction_settings(&self) -> Result<frank_settings::session::CompactionSettings> {
        self.refresh_next_turn()?;
        Ok(self.next_turn.borrow().compaction.clone())
    }

    pub async fn send_images(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        self.send_images_from(PromptSource::Interactive, text, images, cancel, on_event)
            .await
    }

    /// `send_images`, for a prompt whose `source` the hooks read.
    pub async fn send_images_from(
        &self,
        source: PromptSource,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        self.send_sourced(source, text, images, None, cancel, on_event).await
    }

    /// The rest the last plan round asked for.
    pub fn plan_wait(&self) -> Option<crate::plan::PlanWait> {
        self.plan_wait.borrow().clone()
    }

    /// Takes the rest after a finished plan round: while work runs, or until a time the reply
    /// named, the plan rests from the list and work as the round left them, unless the reply says a
    /// row can be worked now (`wait_minutes` 0).
    pub fn set_plan_wait(&self, reply: Option<&str>, now_ms: i64) {
        let minutes = reply.and_then(crate::goal::wait_minutes);
        let work = self.running_plan_work();
        let wait = if minutes == Some(0) || (minutes.is_none() && work.is_empty()) {
            None
        } else {
            match crate::plan::PlanState::of(&self.todo_phases()) {
                Ok(mut state) => {
                    state.hold_timed(now_ms, &work);
                    Some(crate::plan::PlanWait {
                        until_ms: minutes.map_or(i64::MAX, |minutes| {
                            let ms = i64::try_from(minutes.saturating_mul(60_000)).unwrap_or(i64::MAX);
                            now_ms.saturating_add(ms)
                        }),
                        mark: state.mark_with(&work),
                    })
                }
                Err(error) => {
                    eprintln!("frank: plan wait not taken, the list is not read: {error:#}");
                    None
                }
            }
        };
        *self.plan_wait.borrow_mut() = wait;
    }

    /// A message or a job result has had its turn: the plan's rest is over.
    pub fn end_plan_wait(&self) {
        self.plan_wait.borrow_mut().take();
    }

    /// Runs one round Frank starts on its own for an ask. The model reads `text` as a prompt; the
    /// session keeps it as an `ask-round` message the chat shows as `line`, never as a message the
    /// user typed.
    pub async fn send_round(
        &self,
        line: &str,
        text: &str,
        plan: Option<crate::plan::RoundBlock>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        *self.plan_sending.borrow_mut() = plan;
        let sent = self
            .send_sourced(PromptSource::Ask, text, Vec::new(), Some(line), cancel, on_event)
            .await;
        // A send that failed before its turn leaves no block for a later one.
        self.plan_sending.borrow_mut().take();
        sent
    }

    async fn send_sourced(
        &self,
        source: PromptSource,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        round_line: Option<&str>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        // The start worked: a turn that fails from here keeps the fork.
        if let Some(copy) = &self.fork_copy {
            copy.keep();
        }
        let sent = self
            .while_serving(async {
                if source == PromptSource::Goal {
                    let job_limit = std::time::Duration::from_secs(
                        self.goal_settings().background_wait_secs,
                    );
                    if !self.wait_running_work(job_limit, cancel).await {
                        return Ok(None);
                    }
                }
                self.refresh_next_turn()?;
                let hooked = self.prompt_submit(text, source).await?;
                let raw = text;
                let base = hooked.text.as_deref().unwrap_or(text);
                let pre_reply = self.pre_reply(base).await;
                let context = [pre_reply.as_deref().unwrap_or(""), hooked.context.as_str()]
                    .into_iter()
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let text = if context.is_empty() {
                    base.to_owned()
                } else {
                    format!("{context}\n{base}")
                };
                let generation = self.shared.generation();
                // The template goes first, so a template whose body is `/playbook:` or `/skill:`
                // expands once more into that command.
                let text = templates::expand(&text, &generation.templates);
                let text = skills::expand_command(
                    &text,
                    &self.skills(),
                    &generation.playbooks,
                    generation.settings().skill_invocation.into(),
                    &generation.setup.agent_dir,
                    generation.setup.seed(),
                    generation.settings().get::<FactorySettings>().enabled,
                    generation.settings().get::<frank_settings::research::ResearchSettings>().online,
                )?;
                let keywords =
                    magic::effects(&text, generation.settings().get::<MagicKeywordsSettings>());
                let text = keywords
                    .as_ref()
                    .map_or(text.as_ref(), |applied| applied.text.as_str());
                let held = self.thinking.get();
                let lifted = keywords
                    .as_ref()
                    .and_then(|applied| applied.thinking)
                    .filter(|level| level.rank() > held.rank());
                self.spent_wakes.set(0);
                if let Some(level) = lifted {
                    self.lift.set(Some(Lift { held, level }));
                    self.apply_thinking_level(level);
                }
                // Recorded last: an expansion or thinking step that fails aborts the send, and its
                // flag must not outlive a send that never reached the session.
                self.record_orchestrate(raw);
                let text = self.with_recall(text).await;
                let mut messages = self.take_settings_notices();
                messages.push(match round_line {
                    Some(line) => Message::Custom(CustomMessage {
                        custom_type: frank_types::ASK_ROUND_TYPE.to_owned(),
                        content: UserMessageContent::Text(text.to_string()),
                        display: true,
                        details: Some(serde_json::json!({ "line": line })),
                        timestamp: now_ms(),
                    }),
                    None => user_images(&text, images),
                });
                let run = self.run_messages(messages, cancel, on_event).await;
                // The lift ends at the level the session holds: `held`, or the level a save during the run
                // left it on, a pick or a route hop's clamp of `asked`.
                if let Some(lift) = self.lift.take() {
                    self.apply_thinking_level(lift.held);
                }
                run
            })
            .await;
        self.drain_notices();
        sent
    }

    /// Runs one turn on `messages` the user did not type, such as the notices of background jobs
    /// that settled. It runs like `send`, but expands no skill or template and does not refill the
    /// wake count.
    pub async fn send_messages(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        let mut queued = self.take_settings_notices();
        queued.extend(messages);
        let sent = self
            .while_serving(self.run_messages(queued, cancel, on_event))
            .await;
        self.drain_notices();
        sent
    }

    /// `send_messages` for a turn a restart cut. `waits` are the wait calls it left open: they run again
    /// under their own ids before the turn's first model request. `messages` holds the results of its other
    /// open calls, then what the turn is asked.
    pub async fn send_resumed(
        &self,
        messages: Vec<Message>,
        waits: Vec<ToolCall>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        self.agent.set_open_calls(waits);
        let sent = self.send_messages(messages, cancel, on_event).await;
        // A turn that failed before its run took them leaves none for the next prompt.
        self.agent.set_open_calls(Vec::new());
        sent
    }

    /// Runs the extension command `name` with `args` for the root session while serving the
    /// extensions. A `Text` reply is the answer. A `Turn` reply is for the caller to send with
    /// `send`. Cancelling `cancel` ends the wait with an error.
    pub async fn run_extension_command(
        &self,
        name: &str,
        args: &str,
        cancel: &CancellationToken,
    ) -> Result<CommandReply> {
        self.while_serving(async {
            let reply = self.registry.run_command(&self.root, name, args, cancel).await;
            match reply {
                Err(_) if cancel.is_cancelled() => Err(anyhow!("/{name} was cancelled")),
                reply => reply,
            }
        })
        .await
    }

    /// Settles the extension commands against `builtin`, the chat's own command names, and returns the
    /// ones the chat may run, in registry order. A clash is dropped with a warning, drained by
    /// `take_warnings`. A later call with the same names drops nothing.
    pub fn extension_commands(&self, builtin: &[&str]) -> Vec<ext::CommandSpec> {
        self.registry.resolve_commands(builtin);
        self.registry.command_specs()
    }

    /// The extension commands as the last `extension_commands` call settled them, without settling
    /// again. A read-only caller uses this, so it does not replace the built-in names the registry holds.
    pub fn extension_command_specs(&self) -> Vec<ext::CommandSpec> {
        self.registry.command_specs()
    }

    /// The panel's extensions section: the connected extensions, the skills on offer and the tabs
    /// the extensions published. `None` when there is none of the three.
    pub fn extensions_view(&self) -> Option<ExtensionsView> {
        let loaded = self.registry.extension_rows();
        let generation = self.shared.generation();
        let skills: Vec<SkillView> = generation
            .skills
            .iter()
            .map(|skill| SkillView {
                name: skill.name.clone(),
                source: "frank".to_owned(),
                description: skill.description.clone(),
                path: home_path(&skill.file_path),
            })
            .collect();
        let tabs: Vec<ExtensionTabView> = self
            .registry
            .extension_tabs()
            .into_iter()
            .map(|tab| ExtensionTabView {
                id: tab.id,
                title: tab.title,
                body: tab.body,
            })
            .collect();
        if loaded.is_empty() && skills.is_empty() && tabs.is_empty() {
            return None;
        }
        Some(ExtensionsView { loaded, skills, tabs, loaded_unknown: false })
    }

    /// Serves the extension requests the registry's pump delivers while `work` runs. Each request
    /// is answered in its own future. A restart's SessionStart holds `work` back until it finishes.
    /// When `work` ends, the handlers still running are cancelled and awaited: a dropped handler
    /// would leave its tool running with nothing to stop it. A call that starts while another holds
    /// the pump runs `work` without serving.
    pub(super) async fn while_serving<T>(&self, work: impl Future<Output = T>) -> T {
        let Some(pump) = self.pump.borrow_mut().take() else {
            return work.await;
        };
        let mut lent = Lent {
            slot: &self.pump,
            pump: Some(pump),
        };
        let served: RefCell<Vec<Served>> = RefCell::new(Vec::new());
        let mut seq = 0_u64;
        let mut handlers: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + '_>>> =
            FuturesUnordered::new();
        let mut restarts: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + '_>>> =
            FuturesUnordered::new();
        let mut work = pin!(work);
        let output = poll_fn(|cx| {
            let pump = lent.pump.as_mut().expect("the pump is lent to this call");
            loop {
                match pump.poll_recv(cx) {
                    Poll::Ready(Some(Pump::Request(request))) => {
                        if request.method == "notifications/cancelled" {
                            cancel_served(&served, &request);
                        } else {
                            seq += 1;
                            let cancel = self.request_token(&request);
                            served.borrow_mut().push(Served {
                                seq,
                                ext: request.ext.clone(),
                                id: request.id.clone(),
                                cancel: cancel.clone(),
                            });
                            handlers.push(Box::pin(self.serve(request, seq, cancel, &served)));
                        }
                    }
                    Poll::Ready(Some(Pump::Restarted(ext))) => {
                        restarts.push(Box::pin(async move { self.restart_session(&ext).await }));
                    }
                    Poll::Ready(None) | Poll::Pending => break,
                }
            }
            while let Poll::Ready(Some(())) = handlers.poll_next_unpin(cx) {}
            while let Poll::Ready(Some(())) = restarts.poll_next_unpin(cx) {}
            if !restarts.is_empty() {
                return Poll::Pending;
            }
            work.as_mut().poll(cx)
        })
        .await;
        for entry in served.borrow().iter() {
            entry.cancel.cancel();
        }
        while handlers.next().await.is_some() {}
        self.callers.settle();
        output
    }

    /// The token a request runs under. A request that names a running `tools/call` as its parent runs
    /// under a child of that call's token, so the call's timeout or cancel ends it too.
    fn request_token(&self, request: &ServerRequest) -> CancellationToken {
        let outer = request
            .params
            .as_ref()
            .and_then(|params| params.get("parentToolCallId"))
            .and_then(|parent| parent.as_str())
            .and_then(|parent| {
                self.registry
                    .extensions
                    .iter()
                    .find(|ext| *ext.name == *request.ext)
                    .and_then(|ext| ext.client.outer_token(parent))
            });
        outer.map_or_else(CancellationToken::new, |outer| outer.child_token())
    }

    /// Answers one request from the extension that sent it, through that extension's client. A
    /// request its extension cancels gets no answer.
    async fn serve(
        &self,
        request: ServerRequest,
        seq: u64,
        cancel: CancellationToken,
        served: &RefCell<Vec<Served>>,
    ) {
        let _stop = cancel.clone().drop_guard();
        if let Some(extension) = self
            .registry
            .extensions
            .iter()
            .find(|extension| *extension.name == *request.ext)
        {
            let js_eval = frank_extensions::extension::is_bundled_js_eval(&extension);
            let answer = self
                .answer(
                    &extension.name,
                    extension.row.host_tools,
                    js_eval,
                    &request.id,
                    &request.method,
                    request.params,
                    &cancel,
                )
                .await;
            if !cancel.is_cancelled() {
                extension.client.respond(request.id, answer).await;
            }
        }
        served.borrow_mut().retain(|entry| entry.seq != seq);
    }

    /// The name of the bundled kernel that owns `tool`, when that kernel's lease is held. A nested
    /// call to it would wait on the cell that made the call, so `answer` refuses it at once.
    fn busy_kernel(&self, tool: &str) -> Option<Arc<str>> {
        let found = self
            .registry
            .tools
            .iter()
            .find(|candidate| candidate.name.as_ref() == tool)?;
        let extension = self
            .registry
            .extensions
            .iter()
            .find(|extension| extension.name == found.ext)?;
        let lease = extension.lease.as_ref()?;
        let held = lease.0.try_lock().is_err();
        held.then(|| extension.name.clone())
    }

    /// The safety flag of each call in a host batch, in input order. Runs nothing: the kernel runs the
    /// calls its batch marks unsafe one at a time. A call the caller is not offered is not safe.
    fn answer_concurrency(&self, host_tools: bool, params: Option<Value>) -> Result<Value, RpcError> {
        if !host_tools {
            return Err(rpc(HOST_TOOLS_OFF, "host tools are off for this extension"));
        }
        let lookup: HostConcurrency = serde_json::from_value(params.unwrap_or(Value::Null))
            .map_err(|error| rpc(INVALID_PARAMS, error.to_string()))?;
        if lookup.session_id != self.root {
            return Err(rpc(
                UNKNOWN_SESSION,
                format!("unknown session {}", lookup.session_id),
            ));
        }
        let agent = self.callers.owner(lookup.parent_tool_call_id.as_deref());
        if self.callers.host_tools(agent) == Some(false) {
            return Err(rpc(HOST_TOOLS_OFF, "host tools are off for the calling agent"));
        }
        let safe = lookup
            .calls
            .into_iter()
            .map(|call| {
                self.callers.offers(agent, &call.name)
                    && self.callers.offers(hooks::ROOT, &call.name)
                    && self.agent.is_concurrency_safe(&call.name, call.arguments)
            })
            .collect();
        serde_json::to_value(HostConcurrencyAnswer { safe })
            .map_err(|error| rpc(INTERNAL_ERROR, error.to_string()))
    }

    /// Answers one `frank.config/call` request from an eval kernel. Reads are open to lanes;
    /// `set` is refused in a lane before any settings file is touched.
    fn answer_config(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let params = params.unwrap_or(Value::Null);
        if let Some(session) = params.get("sessionId").and_then(Value::as_str)
            && session != self.root
        {
            return Err(rpc(
                UNKNOWN_SESSION,
                format!("unknown session {session}"),
            ));
        }
        let op = params
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| rpc(INVALID_PARAMS, "config op must be a string"))?;
        let args = params.get("args").cloned().unwrap_or(Value::Null);
        if op == "set" && self.lane.is_some() {
            return Err(rpc(
                INVALID_PARAMS,
                "frank.config.set is not available in a lane; use frank config set from the terminal",
            ));
        }
        let agent_dir = self.agent_dir.clone();
        if op == "schema" || op == "get" {
            let prefix = match &args {
                Value::String(prefix) => Some(prefix.as_str()),
                Value::Object(_) => args.get("prefix").and_then(Value::as_str),
                _ => None,
            };
            let (loaded, _) = frank_settings::config_api::load_for_agent(&agent_dir)
                .map_err(|error| rpc(INTERNAL_ERROR, error))?;
            return if op == "schema" {
                frank_settings::config_api::schema_json(&agent_dir, &loaded, prefix)
            } else {
                frank_settings::config_api::get_json(&agent_dir, &loaded, prefix)
            }
            .map_err(|error| rpc(INTERNAL_ERROR, error));
        }
        if op != "set" {
            return Err(rpc(
                INVALID_PARAMS,
                format!("unknown config op {op}"),
            ));
        }
        let changes = args.get("changes").cloned().unwrap_or_else(|| args.clone());
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut push_pair = |key: &str, value: &Value| -> Result<(), RpcError> {
            let text = match value {
                Value::String(text) => text.clone(),
                other => serde_json::to_string(other)
                    .map_err(|error| rpc(INTERNAL_ERROR, error.to_string()))?,
            };
            pairs.push((key.to_owned(), text));
            Ok(())
        };
        match &changes {
            Value::Object(map) => {
                for (key, value) in map {
                    push_pair(key, value)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    if let Some(pair) = item.as_array()
                        && pair.len() == 2
                        && let Some(key) = pair[0].as_str()
                    {
                        push_pair(key, &pair[1])?;
                        continue;
                    }
                    if let (Some(key), Some(value)) = (
                        item.get("key").and_then(Value::as_str),
                        item.get("value"),
                    ) {
                        push_pair(key, value)?;
                        continue;
                    }
                    return Err(rpc(
                        INVALID_PARAMS,
                        "each config change must be a [key, value] pair or {key, value} object",
                    ));
                }
            }
            _ => {
                return Err(rpc(
                    INVALID_PARAMS,
                    "changes must be an object map or a list of pairs",
                ));
            }
        }
        let opts = args.get("opts").cloned().unwrap_or(Value::Null);
        let dry_run = opts
            .get("dryRun")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let file = opts
            .get("file")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let (loaded, global_file) = frank_settings::config_api::load_for_agent(&agent_dir)
            .map_err(|error| rpc(INTERNAL_ERROR, error))?;
        let result = frank_settings::config_api::set(
            &agent_dir,
            &global_file,
            &loaded,
            &pairs,
            &frank_settings::config_api::SetOpts {
                dry_run,
                file,
                who: frank_settings::who_here("eval"),
                catalog_rows: Vec::new(),
                why: None,
            },
        )
        .map_err(|error| rpc(INTERNAL_ERROR, error))?;
        serde_json::to_value(result).map_err(|error| rpc(INTERNAL_ERROR, error.to_string()))
    }

    /// The answer to one `frank/tools/call` request, or the RPC error that refuses it. A tool that
    /// runs and fails answers with a result whose `isError` is set, not with an RPC error.
    async fn answer(
        &self,
        row: &str,
        host_tools: bool,
        js_eval: bool,
        id: &Value,
        method: &str,
        params: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<Value, RpcError> {
        if method == ext::TOOLS_CONCURRENCY {
            return self.answer_concurrency(host_tools, params);
        }
        if method == "frank.config/call" {
            if js_eval {
                return self.answer_config(params);
            }
            return Err(rpc(METHOD_NOT_FOUND, format!("unknown method {method}")));
        }
        if method != ext::TOOLS_CALL {
            return Err(rpc(METHOD_NOT_FOUND, format!("unknown method {method}")));
        }
        if !host_tools {
            return Err(rpc(HOST_TOOLS_OFF, "host tools are off for this extension"));
        }
        let call: HostToolCall = serde_json::from_value(params.unwrap_or(Value::Null))
            .map_err(|error| rpc(INVALID_PARAMS, error.to_string()))?;
        if call.session_id != self.root {
            return Err(rpc(
                UNKNOWN_SESSION,
                format!("unknown session {}", call.session_id),
            ));
        }
        let parent = call.parent_tool_call_id.as_deref();
        let agent = self.callers.owner(parent);
        if self.callers.host_tools(agent) == Some(false) {
            return Err(rpc(HOST_TOOLS_OFF, "host tools are off for the calling agent"));
        }
        if !self.callers.offers(agent, &call.name) || !self.callers.offers(hooks::ROOT, &call.name) {
            if let Some(line) = self.registry.bun_skip_line(&call.name) {
                return Err(rpc(UNKNOWN_TOOL, line.to_owned()));
            }
            return Err(rpc(UNKNOWN_TOOL, format!("unknown tool {}", call.name)));
        }
        if let Some(kernel) = parent.and_then(|_| self.busy_kernel(&call.name)) {
            return serde_json::to_value(ToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: format!("kernel {kernel} is busy"),
                })],
                is_error: true,
            })
            .map_err(|error| rpc(INTERNAL_ERROR, error.to_string()));
        }
        let id = match parent {
            Some(parent) => self.callers.nested_id(parent, agent),
            None => match id {
                Value::String(id) => format!("ext:{row}:{id}"),
                other => format!("ext:{row}:{other}"),
            },
        };
        let tool_call = ToolCall {
            id,
            name: call.name,
            arguments: call.arguments,
            arguments_error: None,
            thought_signature: None,
        };
        let card = frank_tools::card_dispatch::has_card_body(&tool_call.name)
            || tool_call.name == frank_tools_lanes::tools::task::NAME.as_str();
        let result = self.agent.call_tool(tool_call, parent, cancel, card).await;
        serde_json::to_value(ToolResult {
            content: result.content,
            is_error: result.is_error,
        })
        .map_err(|error| rpc(INTERNAL_ERROR, error.to_string()))
    }

    /// One invocation, with its file changes recorded for `/undo`.
    async fn run_messages(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        let turn = Arc::new(self.turn_changes());
        let run = TURN_CHANGES
            .scope(
                Arc::clone(&turn),
                Box::pin(self.run_recorded(messages, cancel, on_event)),
            )
            .await;
        RecordChanges::warn(turn.recorder.finish().await);
        run
    }

    /// One invocation: opens its run record, runs the turn, and closes the record with its terminal
    /// phase, claim verdict and file.
    async fn run_recorded(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        // The run's messages as they end: a compaction rewrites the history, so an index into it would
        // not find them. Only collected when the advisor or the result check is on.
        let advisor = self.advisor.get();
        let check = self.result_check_on();
        let collect = advisor || check;
        let mut reviewed = Vec::new();
        self.start_prewalk().await?;
        self.begin_run();
        let mut on_event = self.watch_prewalk(on_event);
        let started = std::time::SystemTime::now();
        let mut run = self
            .run_turn(messages, cancel, &mut |event| {
                if collect && let AgentEvent::MessageEnd { message } = &event {
                    reviewed.push(message.clone());
                }
                if check {
                    self.forward_reply(event, &mut on_event);
                } else {
                    on_event(event);
                }
            })
            .await;
        // A turn that ended in a provider error, an abort or a refusal gets no review and no re-run: the note
        // would send the failed work back as a second main request.
        let turn_failed = super::result_check::last_assistant(&reviewed).is_some_and(|reply| {
            matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted | StopReason::Refusal)
        });
        if run.is_ok() && advisor && self.advisor.get() && !cancel.is_cancelled() && !turn_failed {
            match self.advisor_review(&reviewed, cancel).await {
                Ok(Some(note)) => {
                    // The actions run blocking commands: keep them off the daemon's event loop.
                    let (actions, cwd, poll_ms) = {
                        let generation = self.shared.generation();
                        let settings = generation.settings();
                        (settings.actions.clone(), self.cwd.to_path_buf(), settings.get::<frank_settings::hooks::HooksSettings>().poll_ms)
                    };
                    let owned_note = note.clone();
                    let content = match frank_proc::process_groups::spawn_blocking_owned(
                        move || crate::runtime::actions::advisory_text(&owned_note, &actions, &cwd, poll_ms),
                    )
                    .await
                    {
                        Ok(content) => content,
                        Err(_) => format!("<advisory>\n{note}\n</advisory>"),
                    };
                    run = self
                        .run_turn(
                            vec![Message::Custom(CustomMessage {
                                custom_type: frank_types::ADVISOR_TYPE.to_owned(),
                                // The envelope stays: it is the stored text the archive's
                                // `text NOT GLOB '<advisory*'` filters key on.
                                content: UserMessageContent::Text(content),
                                display: true,
                                details: Some(json!({"origin": "frank-harness", "customType": frank_types::ADVISOR_TYPE})),
                                timestamp: now_ms(),
                            })],
                            cancel,
                            &mut |event| {
                                if check && let AgentEvent::MessageEnd { message } = &event {
                                    reviewed.push(message.clone());
                                }
                                if check {
                                    self.forward_reply(event, &mut on_event);
                                } else {
                                    on_event(event);
                                }
                            },
                        )
                        .await;
                }
                Ok(None) => {}
                // One line in the chat: a skipped review is otherwise only in a log.
                Err(error) => {
                    if !cancel.is_cancelled() {
                        let reason = format!("{error:#}").replace(['\n', '\r'], " ");
                        on_event(AgentEvent::FixedContextNote { note: format!("advisor: review skipped: {reason}") });
                    }
                }
            }
        }
        if check {
            run = self
                .finish_with_result_check(run, reviewed, started, cancel, &mut on_event)
                .await;
            self.release_held_reply(&mut on_event);
        }
        self.end_run(&run);
        self.registry
            .emit_session_event(&self.root, EventName::AgentSettled, || {
                SessionEvent::AgentSettled {
                    aborted: cancel.is_cancelled(),
                }
            });
        run
    }

    /// Opens the run record of one invocation: `Prepare` now, and the prompt receipt hashed from
    /// the sections the system prompt was built from. The chat's own run has no lane, which only a
    /// child's calls carry.
    fn begin_run(&self) {
        if self.run.borrow().is_some() {
            return;
        }
        let session_id = self.session.borrow().header().id.clone();
        let run_id = format!("{session_id}-{}", frank_types::now_ms());
        let mut record = RunRecord::new(run_id.clone(), Some(session_id), None);
        // `Start -> Prepare` is legal, so this never leaves the record at `Start`.
        let _ = record.advance(Phase::Prepare);
        let receipt = self.build_receipt(&run_id);
        *self.receipt.borrow_mut() = Some(receipt.clone());
        *self.run.borrow_mut() = Some(RunWatch {
            record,
            receipt,
            last_text: None,
            tool_calls: 0,
            require_evidence: self.next_turn.borrow().require_evidence,
        });
    }

    /// The receipt of this run's prompt: one part per section of the assembled prompt, hashed under
    /// the section's own title, and the rendered prompt text as the posted body. The serialized
    /// request body is built inside the stream layer, which has no way back to the chat, so the body
    /// hash here covers the rendered prompt the request carries rather than the wire bytes.
    fn build_receipt(&self, run_id: &str) -> PromptReceipt {
        let prompt = self.prompt.borrow();
        let parts: Vec<(PartKind, &str, &str)> = prompt
            .0
            .iter()
            .map(|section| {
                (
                    PartKind::of_section(section.name),
                    section.name,
                    section.text.as_str(),
                )
            })
            .collect();
        receipt::receipt(run_id, &parts, &prompt.render())
    }

    /// Folds one agent event into the record of the run in flight. A chat with no run ignores it.
    fn observe_run(&self, event: &AgentEvent) {
        let mut held = self.run.borrow_mut();
        let Some(run) = held.as_mut() else {
            return;
        };
        // A nested call's card shows while it runs, but the model made one call, the eval cell, so its
        // events count nowhere.
        if matches!(
            event,
            AgentEvent::ToolExecutionStart { nested: true, .. }
                | AgentEvent::ToolExecutionEnd { nested: true, .. }
        ) {
            return;
        }
        // Every tool execution counts, the task and yield ones included, so a delegating run is not
        // taken for one that made no tool call.
        if matches!(event, AgentEvent::ToolExecutionEnd { .. }) {
            run.tool_calls += 1;
        }
        match event {
            AgentEvent::TurnStart => run.advance_phase(Phase::Model),
            AgentEvent::ToolExecutionStart { .. } => run.advance_phase(Phase::Tools),
            AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } if tool_name == frank_tools_lanes::tools::task::NAME.as_str() => {
                run.fold_yields(result);
            }
            // This agent's own yield is the only terminal yield it reports; a `task` child's is
            // folded into `yields` above, because the child keeps no record of its own.
            AgentEvent::ToolExecutionEnd { tool_name, .. }
                if tool_name == frank_tools_lanes::tools::yield_tool::NAME.as_str() =>
            {
                run.advance_phase(Phase::Yield);
            }
            AgentEvent::Call { call } => run
                .record
                .meters
                .add_call(&call.usage, call.cost.map(|cost| cost.0)),
            AgentEvent::MessageEnd {
                message: Message::Assistant(message),
            } => {
                if let Some(text) = message.content.iter().find_map(|part| match part {
                    frank_types::AssistantContent::Text(text) if !text.text.is_empty() => {
                        Some(text.text.clone())
                    }
                    _ => None,
                }) {
                    run.last_text = Some(text);
                }
            }
            _ => {}
        }
    }

    /// Closes the record: the terminal phase, the claim verdict over the last assistant text and the
    /// receipt hashes, then one JSON file at `<session dir>/runs/<run_id>.json`. A chat that saves
    /// nothing writes none, and a write that fails is a warning rather than a failed run.
    fn end_run(&self, result: &Result<Option<CompactionFailed>>) {
        let Some(mut run) = self.run.borrow_mut().take() else {
            return;
        };
        let outcome = match result {
            Ok(_) => Phase::Done,
            Err(_) => Phase::Failed,
        };
        // Both outcomes are terminal, so a record that already reached one keeps it.
        let _ = run.record.finish(outcome);
        // The prompt receipt hashes say nothing about whether the reply's claim is true, so no
        // receipt is offered and a claim on a reply reads as unbacked rather than backed on the
        // strength of the run having been recorded at all.
        run.record.claim = Some(
            run.record
                .claim_check(run.last_text.as_deref().unwrap_or_default(), &[]),
        );
        run.record.receipt_sha256 = Some(run.receipt.posted_body_sha256.clone());
        if run.require_evidence
            && let Some(files) =
                evidence_gap(run.last_text.as_deref().unwrap_or_default(), run.tool_calls)
        {
            let note = format!(
                "reply names {} with no tool call or file:line citation",
                files.join(", ")
            );
            if let Err(error) = self.session.borrow_mut().append_custom("evidence", &note) {
                self.warnings.borrow_mut().push(format!(
                    "frank: warning: could not record the evidence flag: {error:#}"
                ));
            }
            self.warnings.borrow_mut().push(format!("frank: warning: {note}"));
        }
        if self.no_session {
            return;
        }
        if let Some(path) = self.session_file() {
            frank_tools_lanes::answers::record_ask_outcomes_detached(
                Arc::<Shared>::clone(&self.shared),
                path,
            );
        }
        let dir = self.session_dir.join("runs");
        let record = run.record;
        drop(tokio::task::spawn_blocking(move || {
            if let Err(e) = record.write(&dir) {
                eprintln!("frank: warning: could not write the run record: {e:#}");
            }
        }));
    }

    /// The turn, then the steering queue's fate when the turn failed.
    pub(super) async fn run_turn(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        // A change made before this turn installs before its first request; one made during the turn
        // installs when the turn ends.
        self.settle_or_warn().await;
        let started = self.turns_started.get() + 1;
        self.turns_started.set(started);
        // A root chat reloads its packet every ROOT_CONTEXT_EVERY_TURNS turns: the rebuild reads
        // `daemon/root-context.md` again. A failed rebuild is a warning; the turn runs on the prompt it has.
        if self.lane.is_none()
            && started.is_multiple_of(ROOT_CONTEXT_EVERY_TURNS)
            && let Err(error) = self.refresh_prompt().await
        {
            self.warnings
                .borrow_mut()
                .push(format!("frank: warning: root context refresh failed: {error:#}"));
        }
        self.in_turn.set(true);
        let result = self.run_turn_passes(messages, cancel, on_event).await;
        self.in_turn.set(false);
        self.settle_or_warn().await;
        result
    }

    /// `settle`, with a failure kept as a warning, so the turn runs on the surface it already has.
    async fn settle_or_warn(&self) {
        if let Err(error) = self.settle().await {
            self.warnings.borrow_mut().push(format!("{error:#}"));
        }
    }

    /// The turn itself: the compaction before it, the run, the recovery an overflow needs, the
    /// context a tool changed, the route the run moved to, then the compaction after it.
    async fn run_turn_passes(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        let before = self.compact_if_needed(cancel, false, on_event).await;
        self.write_route_events();
        let mut messages = messages;
        self.note_plan_round(&mut messages)?;
        let mut armed = true;
        let mut mid_run = None;
        let mut messages = Some(messages);
        let mut from_queue = false;
        let mut after = None;
        let mut recovered: Option<CompactionFailed> = None;
        loop {
            let omitted = self
                .run_checked(
                    messages.take(),
                    from_queue,
                    &mut armed,
                    &mut mid_run,
                    cancel,
                    on_event,
                )
                .await?;
            if let Some(reply) = omitted {
                recovered = recovered.or(self
                    .overflow_recovery(reply, &mut armed, &mut mid_run, cancel, on_event)
                    .await?);
            }
            while self.apply_context_request(cancel, on_event).await? {
                let omitted = self
                    .run_checked(None, false, &mut armed, &mut mid_run, cancel, on_event)
                    .await?;
                if let Some(reply) = omitted {
                    recovered = recovered.or(self
                        .overflow_recovery(reply, &mut armed, &mut mid_run, cancel, on_event)
                        .await?);
                }
            }
            self.record_route().map_err(|error| unsaved(format!("{error:#}")))?;
            let compacted = self.compact_if_needed(cancel, true, on_event).await;
            self.write_route_events();
            after = after.or(compacted);
            // A prompt that busy_prompt queued while the run or this compaction was in flight is
            // answered before the turn ends. The next run takes the queue as its messages, so
            // every pass consumes what it found: a run that ends early (budget, error, refused tools)
            // cannot make the loop spin on a queue it never drains.
            if cancel.is_cancelled() {
                break;
            }
            let queued = self.agent.take_queued();
            if queued.is_empty() {
                break;
            }
            messages = Some(queued);
            from_queue = true;
        }
        if let Err(error) = self.say_fixed_context(on_event) {
            after = after.or(Some(CompactionFailed(format!(
                "the fixed-context note could not be recorded: {error:#}"
            ))));
        }
        Ok(recovered.or(before).or(mid_run).or(after))
    }

    /// One run and each continuation the mid-run check stops it for. A stopped run is compacted,
    /// then runs on from the compacted transcript. A compaction that does not land (nothing to
    /// summarise, or a cancel) turns the check off for the rest of the turn, so the run cannot stop
    /// again at the same size: the run goes on past the threshold, and the end-of-run check compacts
    /// it. A compaction that fails is kept in `failed`, the turn's report. Returns the overflow reply
    /// the run ended in and left out of the session, as `run_saved` does.
    async fn run_checked(
        &self,
        messages: Option<Vec<Message>>,
        from_queue: bool,
        armed: &mut bool,
        failed: &mut Option<CompactionFailed>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<AssistantMessage>> {
        let due = Rc::new(Cell::new(false));
        let mut omitted = self
            .run_saved(messages, from_queue, armed.then_some(&due), cancel, on_event)
            .await?;
        while omitted.is_none() && due.replace(false) && !cancel.is_cancelled() {
            let landed = match self.compact_automatic(cancel, on_event).await {
                Ok(landed) => landed,
                Err(CompactError::Failed(reason)) if !cancel.is_cancelled() => {
                    *failed = Some(CompactionFailed(reason));
                    false
                }
                Err(_) => false,
            };
            self.write_route_events();
            if !landed {
                *armed = false;
            }
            omitted = self
                .run_saved(None, false, armed.then_some(&due), cancel, on_event)
                .await?;
        }
        Ok(omitted)
    }

    /// Applies a `rewind`, `new_context` or `compact` request a context tool queued, and reports whether the
    /// turn continues in the changed context. A rewind branches the session back to the marked
    /// branch point and appends the report, so the model reads what the exploration learned and
    /// nothing else; `new_context` writes a handoff summary and rebuilds the transcript from it. A
    /// handoff that cannot be written leaves the context as it was and warns, because the tool has
    /// already answered the model. `compact` is applied by `apply_compact`.
    async fn apply_context_request(
        &self,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool> {
        if cancel.is_cancelled() {
            // A compaction left queued would run in the next turn, which did not ask for it.
            if self.branch.compact_requested() {
                self.branch.take_request();
            }
            return Ok(false);
        }
        let Some(request) = self.branch.take_request() else {
            return Ok(false);
        };
        match request {
            frank_tool_api::api::ContextRequest::Rewind { parent, report } => {
                self.session
                    .borrow_mut()
                    .branch_with_summary(parent.as_deref(), &report, None, None)?;
                self.btw_thread.borrow_mut().clear();
                self.replace_from_session()?;
            }
            frank_tool_api::api::ContextRequest::NewContext { focus } => {
                let handed_off = self
                    .run_compaction(
                        focus.as_deref(),
                        cancel,
                        true,
                        Some(CompactionMethod::handoff()),
                        false,
                        on_event,
                    )
                    .await;
                self.write_route_events();
                match handed_off {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        self.warnings.borrow_mut().push(
                            "frank: warning: new_context found nothing to hand off; the context is unchanged"
                                .into(),
                        );
                        return Ok(false);
                    }
                    Err(error) => {
                        let reason = match error {
                            CompactError::Nothing(reason) => reason.to_string(),
                            CompactError::Already => {
                                "the branch already ends in a compaction".to_owned()
                            }
                            CompactError::Cancelled => "cancelled".to_owned(),
                            CompactError::Failed(reason) => reason,
                        };
                        self.warnings.borrow_mut().push(format!(
                            "frank: warning: new_context could not write a handoff: {reason}"
                        ));
                        return Ok(false);
                    }
                }
            }
            frank_tool_api::api::ContextRequest::Compact { focus } => {
                return self.apply_compact(focus.as_deref(), cancel, on_event).await;
            }
        }
        Ok(true)
    }

    /// Compacts the session for the `compact` tool, and reports whether the turn continues. It does
    /// unless the model already ended its turn, which happens when the run stopped at the reply
    /// cap. When no summary is made the history stays as it was, and one line after the tool
    /// results tells the model why. A cancel continues too: the cancelled run sends no request and
    /// records its aborted reply.
    async fn apply_compact(
        &self,
        focus: Option<&str>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool> {
        // `Chat::compact` emits no events, so the start and the landing are sent here.
        on_event(AgentEvent::CompactionStart);
        let compacted = self.compact(focus, cancel).await;
        self.write_route_events();
        let continues = self
            .agent
            .with_messages(|messages| !matches!(messages.last(), None | Some(Message::Assistant(_))));
        let reason = match compacted {
            Ok(outcome) => {
                let timestamp = self
                    .session
                    .borrow()
                    .compaction_branch()?
                    .iter()
                    .rev()
                    .find_map(|entry| match &**entry {
                        SessionEntry::Compaction(compaction) => Some(compaction.timestamp.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                on_event(AgentEvent::Compaction {
                    tokens_before: outcome.tokens_before,
                    tokens_after: Some(outcome.tokens_after),
                    timestamp,
                });
                return Ok(continues);
            }
            Err(_) if cancel.is_cancelled() => return Ok(continues),
            Err(CompactError::Nothing(reason)) => reason.to_string(),
            Err(CompactError::Already) => "the conversation was just compacted".to_owned(),
            Err(CompactError::Cancelled) => "it was cancelled".to_owned(),
            Err(CompactError::Failed(reason)) => reason.replace(['\n', '\r'], " "),
        };
        let note = format!("The conversation was not compacted: {reason}. The context is unchanged; carry on.");
        if !continues {
            self.warnings.borrow_mut().push(format!("frank: warning: {note}"));
            return Ok(false);
        }
        let message = Message::Custom(CustomMessage {
            custom_type: "compact".to_owned(),
            content: UserMessageContent::Text(note),
            display: true,
            details: Some(json!({"origin": "frank-harness", "customType": "compact"})),
            timestamp: now_ms(),
        });
        self.session.borrow_mut().append_message(message.clone())?;
        let mut messages = self.agent.state().messages;
        messages.push(message.clone());
        self.agent.replace_messages(messages)?;
        on_event(AgentEvent::MessageStart { message: message.clone() });
        on_event(AgentEvent::MessageEnd { message });
        Ok(true)
    }

    /// Runs one turn on `messages` and appends each message it finishes to the session. `None`
    /// continues from the transcript as it stands. Returns the reply of a
    /// context overflow that was left out of the session, or `None`. Only compaction-enabled
    /// chats leave one out, because without compaction there is no recovery and the failure is
    /// saved as it always was. The transcript is rebuilt from the session after an omitted attempt,
    /// so the transcript and the file agree.
    async fn run_saved(
        &self,
        messages: Option<Vec<Message>>,
        from_queue: bool,
        due: Option<&Rc<Cell<bool>>>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<AssistantMessage>> {
        let omit_overflow = self.auto_compaction_enabled();
        let record_request_context = self.next_turn.borrow().record_request_context;
        let bad_reply = self.next_turn.borrow().bad_reply;
        let mut omitted = None;
        let mut saved: Result<()> = Ok(());
        // Each job notice saved here marks its jobs reported in the journal once the writer has it.
        let mut noticed = Vec::new();
        let mut sink = |event: AgentEvent| {
            if let AgentEvent::RequestEnvelope {
                model,
                api,
                provider,
                thinking_level,
                message_count,
                context,
            } = &event
            {
                let appended = self.session.borrow_mut().append_request_envelope(
                    model,
                    api,
                    provider,
                    *thinking_level,
                    *message_count,
                    context,
                    record_request_context,
                );
                if saved.is_ok() {
                    saved = appended.map(|_| ());
                }
            }
            if let AgentEvent::MessageEnd { message } = &event {
                let window = row_window(self.route.borrow().current().0);
                let max_tokens = self.route.borrow().current().0.model.max_tokens;
                let percent = self
                    .next_turn
                    .borrow()
                    .compaction
                    .length_stop_percent
                    .clamp(1, 100) as u64;
                let recoverable =
                    omit_overflow && recoverable_length(message, window, max_tokens, percent);
                self.agent.set_reply_omitted(recoverable);
                if recoverable
                    || (omit_overflow && is_overflow_failure(message, self.agent.failure_code()))
                {
                    // Both checks above match only an assistant reply.
                    if let Message::Assistant(reply) = message {
                        omitted = Some(reply.clone());
                    }
                } else {
                    if let Message::Assistant(reply) = message {
                        self.keep_refused_yields(&reply.content);
                    }
                    let appended = self.session.borrow_mut().append_message(message.clone());
                    let ids = if appended.is_ok() { noticed_jobs(message) } else { Vec::new() };
                    if !ids.is_empty() {
                        let jobs = Arc::clone(&self.jobs);
                        let path = self.session_file();
                        let sent = message.clone();
                        noticed.push(tokio::spawn(async move {
                            if frank_session::session::store::transcript_written().await
                                && !path.as_deref().is_some_and(|p| {
                                    frank_session::session::store::message_unwritten(p, &sent)
                                })
                            {
                                jobs.notice_saved(&ids);
                            }
                        }));
                    }
                    if let Ok(entry_id) = &appended
                        && matches!(message, Message::User(_))
                    {
                        self.record_user_ask(entry_id);
                    }
                    if appended.is_ok()
                        && let Some(text) = queued_text(message)
                        && let Some(ask) = frank_tools_lanes::tools::ask::answered_question(&text)
                    {
                        self.jobs.take_answer(ask, &text);
                    }
                    if appended.is_ok()
                        && let Some(text) = delivered_text(message)
                        && let ids = frank_tools_lanes::tools::task::card::job_ids(&text)
                        && !ids.is_empty()
                        && let Some(dir) =
                            frank_tools_lanes::tools::task::agents::dir_of(&self.session.borrow())
                    {
                        let host = frank_tools_lanes::spawn_host::SpawnSource::current(&*self.shared);
                        frank_tools_lanes::tools::task::agents::note_delivered(
                            &*host,
                            &dir,
                            ids.iter().map(String::as_str),
                        );
                    }
                    if saved.is_ok() {
                        saved = appended.map(|_| ());
                    }
                }
            }
            if let AgentEvent::BriefAmended {
                edit,
                message_timestamp: Some(at),
                ..
            } = &event
            {
                let appended = self.session.borrow_mut().append_brief_amend(edit, *at);
                if saved.is_ok() {
                    saved = appended.map(|_| ());
                }
            }
            if let AgentEvent::Call { call } = &event {
                let appended = self.session.borrow_mut().append_call(call);
                if saved.is_ok() {
                    saved = appended.map(|_| ());
                }
            }
            self.observe_run(&event);
            self.registry.emit_event(&self.root, &event);
            on_event(event);
        };
        let threshold = due.map(|flag| self.mid_run_check(flag)).transpose()?;
        let branch = self.branch.clone();
        // A queued `compact` stops the run before its next request and leaves `due` unset, so the
        // threshold does not compact at the same boundary.
        let check: frank_agent::agent::ContextCheck = Rc::new(move |messages: &[Message]| {
            branch.compact_requested() || threshold.as_ref().is_some_and(|check| check(messages))
        });
        let output_budget = self.output_budget_check()?;
        self.agent.set_context_due(Some(check));
        self.agent.set_output_budget(Some(output_budget));
        self.agent
            .set_thinking_floor(self.session.borrow().thinking_floor()?);
        self.agent
            .set_conversation_key(frank_types::prompt_cache_key(self.session_id().as_deref()));
        self.agent.set_record_request_context(record_request_context);
        self.agent.set_bad_reply(bad_reply);
        // Every request boundary and wait tick of the run reads the settings again and moves the run off a
        // provider that was switched off since the run started.
        let refresh = || self.move_off_serving();
        let run = match messages {
            Some(messages) if from_queue => {
                self.agent
                    .prompt_queued(messages, cancel, &mut sink, &refresh)
                    .await
            }
            Some(messages) => {
                self.agent
                    .prompt(messages, cancel, &mut sink, &refresh)
                    .await
            }
            None => self.agent.continue_from(cancel, &mut sink, &refresh).await,
        };
        self.agent.set_context_due(None);
        self.agent.set_output_budget(None);
        self.agent.set_record_request_context(false);
        self.agent.set_bad_reply(BadReplyPolicy::default());
        for notice in noticed {
            // A mark that panicked leaves the job unreported, so a restart tells it again.
            let _ = notice.await;
        }
        let recorded = self.record_route();
        run?;
        if omitted.is_some() {
            self.agent.replace_messages(self.history_once()?)?;
        }
        // A write that failed is named the same whether an append saw it or the check after them.
        saved.and(recorded).map_err(|error| unsaved(format!("{error:#}")))?;
        self.check_transcript().await?;
        Ok(omitted)
    }

    /// Fails the turn when a line of it did not reach the transcript. A failed write is otherwise
    /// seen only by the next append, and the last one has none. The error is left in place, so that
    /// append still writes the line.
    async fn check_transcript(&self) -> Result<()> {
        if self.session_file().is_none() {
            return Ok(());
        }
        if !frank_session::session::store::transcript_written().await {
            return Err(unsaved("the writer is gone"));
        }
        if let Some(error) = self.session.borrow().write_error() {
            return Err(unsaved(error));
        }
        Ok(())
    }

    /// Records a failed overflow recovery: the omitted `reply` is saved as an error reply carrying
    /// `failure`, and the transcript is rebuilt from the session so both agree.
    fn save_failed_overflow(&self, mut reply: AssistantMessage, failure: &str) -> Result<()> {
        reply.stop_reason = StopReason::Error;
        reply.error_message = Some(failure.to_owned());
        self.keep_refused_yields(&reply.content);
        self.session
            .borrow_mut()
            .append_message(Message::Assistant(reply))?;
        self.agent.replace_messages(self.history_once()?)
    }

    /// The one compact-and-retry for an overflowed run. Compacts the session now, then continues
    /// the turn once from the compacted transcript. The text is not sent again, because the user
    /// message is already in the session. After a dead end or a second overflow, `cut_live_context`
    /// shortens the live transcript and the turn continues once more. When nothing can be cut, or
    /// that run overflows too, the recovery fails with `RECOVERY_FAILED`. A compaction that failed is
    /// returned when the cut run succeeds; otherwise it bails when nothing is queued, and with queued
    /// steers or follow-ups it returns the failure so the queued messages are sent as the next turn's messages,
    /// and the queues are not cleared. Every failure first saves the `omitted` reply (the newest one
    /// after a further overflow) with the failure's text; a cancel and a success save nothing.
    async fn recover_overflow(
        &self,
        mut omitted: AssistantMessage,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        let compacted = self.run_compaction(None, cancel, true, None, true, on_event).await;
        // Written here because a failed compaction below ends the turn with no further run.
        self.write_route_events();
        let mut compaction_failed = None;
        let failure = match compacted {
            Ok(Some(landed)) => {
                on_event(landed.event());
                if matches!(
                    self.agent.state().messages.last(),
                    None | Some(Message::Assistant(_))
                ) {
                    format!("{RECOVERY_FAILED} (the compaction kept no message to continue from)")
                } else {
                    match self.run_saved(None, false, None, cancel, on_event).await? {
                        None => return Ok(None),
                        Some(second) => omitted = second,
                    }
                    RECOVERY_FAILED.to_owned()
                }
            }
            Ok(None) => format!("{RECOVERY_FAILED} (the session had nothing to compact)"),
            Err(CompactError::Cancelled) => return Ok(None),
            Err(CompactError::Failed(reason)) => {
                let failure = format!("{RECOVERY_FAILED} ({reason})");
                compaction_failed = Some(CompactionFailed(reason));
                failure
            }
            Err(_) => RECOVERY_FAILED.to_owned(),
        };
        if self.cut_live_context()? {
            match self.run_saved(None, false, None, cancel, on_event).await? {
                None => return Ok(compaction_failed),
                Some(newest) => omitted = newest,
            }
        }
        self.save_failed_overflow(omitted, &failure)?;
        if compaction_failed.is_some() {
            let (steering, follow_up) = self.agent.queued();
            if !steering.is_empty() || !follow_up.is_empty() {
                return Ok(compaction_failed);
            }
        }
        bail!("{failure}")
    }

    /// Cuts the tool results and images of the live transcript (`cut_for_overflow`), and returns
    /// whether the turn can run on from it: something was cut, and the transcript does not end in a
    /// reply. The session file keeps the full text, so a transcript rebuilt from it is whole again.
    fn cut_live_context(&self) -> Result<bool> {
        let mut messages = self.agent.with_messages(<[Message]>::to_vec);
        if matches!(messages.last(), None | Some(Message::Assistant(_)))
            || !frank_session::session::prune::cut_for_overflow(&mut messages)
        {
            return Ok(false);
        }
        self.agent.replace_messages(messages)?;
        Ok(true)
    }

    /// The recovery for an overflowed run. Each promotion to a row's `contextPromotionTarget` reruns
    /// the turn from the transcript, and a rerun that still overflows gets the next promotion that
    /// applies. When none applies, the one compact-and-retry of `recover_overflow` runs, with the
    /// newest `omitted` reply.
    async fn overflow_recovery(
        &self,
        mut omitted: AssistantMessage,
        armed: &mut bool,
        mid_run: &mut Option<CompactionFailed>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        while self.promote_for_overflow().await? {
            match self
                .run_checked(None, false, armed, mid_run, cancel, on_event)
                .await?
            {
                Some(reply) => omitted = reply,
                None => return Ok(None),
            }
        }
        self.recover_overflow(omitted, cancel, on_event).await
    }

    /// Moves the chat to its row's `contextPromotionTarget` for an overflow. It applies when
    /// `contextPromotion.enabled` is on, the target is another row with a larger window, and the
    /// target resolves a key on the account it routes to. A configured target that does not apply
    /// queues its reason as a warning, and the overflow compacts as before. Returns whether the chat
    /// moved. The row is cloned out of its cell so no borrow spans an await.
    async fn promote_for_overflow(&self) -> Result<bool> {
        if !self.next_turn.borrow().context_promotion.enabled {
            return Ok(false);
        }
        let current = self.row.borrow().clone();
        let Some(target) = current.context_promotion_target.clone() else {
            return Ok(false);
        };
        let candidate = match catalog::find(&target, &self.agent_dir) {
            Ok(row) => row,
            Err(error) => return self.promotion_skipped(&target, format!("{error:#}")),
        };
        if candidate.model.key() == current.model.key() {
            return self.promotion_skipped(&target, "it is the active model".into());
        }
        let (Some(now), Some(next)) = (row_window(&current), row_window(&candidate)) else {
            return self.promotion_skipped(&target, "a contextWindow is unset".into());
        };
        if next <= now {
            return self.promotion_skipped(&target, "its contextWindow is not larger".into());
        }
        let generation = self.shared.generation();
        let mut route = match self.route_for(&candidate, &generation) {
            Ok(route) => route,
            Err(error) => return self.promotion_skipped(&target, format!("{error:#}")),
        };
        if let Err(error) = route.settle_credential().await {
            return self.promotion_skipped(&target, format!("{error:#}"));
        }
        if let Err(error) = frank_ai::credentials::api_key_for(&candidate, route.current().1).await {
            return self.promotion_skipped(&target, format!("{error:#}"));
        }
        if let Some(warning) = self.apply_model(&target, ModelSource::Promotion).await? {
            self.warnings.borrow_mut().push(warning);
        }
        Ok(true)
    }

    /// Queues why a configured `contextPromotionTarget` did not apply, and reports no promotion.
    fn promotion_skipped(&self, target: &str, why: String) -> Result<bool> {
        self.warnings
            .borrow_mut()
            .push(format!("contextPromotion: {target} not used: {why}"));
        Ok(false)
    }

    /// As at startup, only lanes may fall back to the peer's own accounts on a relay outage.
    pub(super) fn row_for_route(&self, mut row: ModelRow) -> ModelRow {
        if self.lane.is_none() && row.relay.is_none() {
            let current = self.row.borrow();
            if current.relay.is_some()
                && current.model.provider == row.model.provider
                && current.model.id == row.model.id
            {
                let mut retained = current.clone();
                retained.fallback = None;
                return retained;
            }
        }
        if self.lane.is_none() && row.relay.is_some() {
            row.fallback = None;
        }
        row
    }

    /// The route `row` takes in this chat: its accounts, under the chat's cooldown and rotation.
    fn route_for(&self, row: &ModelRow, generation: &Generation) -> Result<Route> {
        Ok(accounts::route_for_row(
            &self.row_for_route(row.clone()),
            &self.accounts.borrow(),
            &self.agent_dir,
            None,
            self.cooldown,
            generation.disabled_providers(),
        )?
        .rotated(self.rotation))
    }

    /// Stages the fallback list `models` for this chat's next request. The row it serves now, on the account
    /// it uses now, stays first, so the list decides only what comes after a failure. A reply that streams takes
    /// it at the request boundary, an idle chat at its next request.
    pub fn stage_fallbacks(&self, models: &[String]) -> Result<()> {
        let generation = self.shared.generation();
        // The route that sends the next request says which model and account that is: `self.row` follows a
        // failover only when the run ends, so mid-run it still names the model that failed.
        let (current, account) = {
            let pending = self.pending_route.borrow();
            let live = self.route.borrow();
            let (row, account) = pending.as_ref().map_or_else(|| live.current(), |next| next.route.current());
            (self.row_for_route(row.clone()), account.map(|account| account.label.clone()))
        };
        // What a failure walks to is the list after the current model; a model the list does not name is
        // followed by the whole list.
        let mut after = 0;
        for (index, selector) in models.iter().enumerate() {
            if after == 0 && catalog::find(selector, &self.agent_dir)?.model.key() == current.model.key() {
                after = index + 1;
            }
        }
        let mut rows = vec![current.clone()];
        for selector in &models[after..] {
            let row = self.row_for_route(catalog::find(selector, &self.agent_dir)?);
            if rows.iter().all(|kept| kept.model.key() != row.model.key()) {
                rows.push(row);
            }
        }
        let route = accounts::route_for_rows(
            &rows,
            &self.accounts.borrow(),
            &self.agent_dir,
            account.as_deref(),
            self.cooldown,
            generation.disabled_providers(),
        )?
        .rotated(self.rotation);
        *self.pending_route.borrow_mut() = Some(ChatRoute {
            route,
            chain: self.chain.borrow().clone(),
            pinned: self.account_pinned.get(),
        });
        self.agent.set_next_request(RequestSettings {
            model: row_model_ref(&self.row.borrow()),
            thinking_level: self.thinking.get(),
            on_apply: Some(self.route_switch()),
        });
        Ok(())
    }

    /// The `id` of the catalog row this chat talks to.
    pub fn model_id(&self) -> String {
        self.row.borrow().model.id.clone()
    }

    /// The `provider` of the catalog row this chat talks to. With `model_id`, the full identity
    /// `/model` marks in its picker.
    pub fn provider(&self) -> String {
        self.row.borrow().model.provider.clone()
    }

    /// Whether the row supports reasoning, and the thinking level the session runs at.
    pub fn thinking(&self) -> (bool, ThinkingLevel) {
        (self.row.borrow().model.reasoning, self.thinking.get())
    }

    /// The `provider/id` the catalog resolves `selector` to, whether that row reasons, and the
    /// thinking levels it offers, so a caller can refuse a level before `set_model` clamps it.
    pub fn model_levels(&self, selector: &str) -> Result<(String, bool, Vec<ThinkingLevel>)> {
        let row = catalog::find(selector, &self.agent_dir)?;
        let levels = supported_levels(&row);
        Ok((
            format!("{}/{}", row.model.provider, row.model.id),
            row.model.reasoning,
            levels,
        ))
    }

    /// The `chain` setting the chat's route was built from, `None` when it runs one model row.
    pub fn chain(&self) -> Option<String> {
        self.chain.borrow().clone()
    }

    /// The model's context window in tokens. `None` when the row declares none.
    pub fn context_window(&self) -> Option<u64> {
        row_window(&self.row.borrow())
    }

    /// The cap one `!` run's message to the model may take, in bytes: `bash.runContextPermille` of
    /// the row's window, capped at `[tools] maxBytes`.
    pub fn bash_run_context_bytes(&self) -> usize {
        self.tools.byte_cap(
            self.context_window(),
            self.next_turn.borrow().bash_run_permille,
            self.chars_per_token(),
        )
    }

    /// Characters per token of the compaction estimate, the figure the live panel estimate reads.
    pub fn chars_per_token(&self) -> u64 {
        self.limits.chars_per_token
    }

    /// Every shipped row and the user's models file, in catalog order. An exact `/model` reference
    /// resolves against this list, so `enabledModels` does not limit it. A bad `models.toml` row is
    /// left out, so it does not stop a session from attaching.
    pub fn catalog_models(&self) -> Result<(Vec<ModelChoice>, Vec<catalog::SkippedRow>)> {
        let loaded = catalog::load_lenient(&self.agent_dir)?;
        let choices = loaded.rows.into_iter().map(choice_of).collect();
        Ok((choices, loaded.skipped))
    }

    /// The `modelRoles` rows the chat resolved, for the Models tab's role table.
    pub fn model_roles(&self) -> std::collections::BTreeMap<String, String> {
        self.shared.generation().settings().model_roles.clone()
    }

    /// The roles the loaded seats name with `@role`, in seat order, so a seat's own role leads the
    /// Models tab's role table.
    pub fn seat_roles(&self) -> Vec<String> {
        self.shared
            .generation()
            .seats
            .seats
            .iter()
            .flat_map(|seat| seat.models.iter())
            .filter_map(|model| model.strip_prefix('@').map(str::to_owned))
            .collect()
    }

    /// The rows `enabledModels` leaves in, for the `/model` picker, its autocomplete and the rpc
    /// model list. An empty `enabledModels` offers every row its provider lists, less a row that
    /// cannot work: one whose provider has no catalog entry and which neither carries its own
    /// credential (`credentialCommand`, its provider's key) nor names an account the accounts file
    /// defines.
    pub fn available_models(&self) -> Result<Vec<ModelChoice>> {
        let generation = self.shared.generation();
        let providers = catalog::providers(&self.agent_dir)?;
        let accounts = &generation.accounts;
        let on = catalog::load_lenient(&self.agent_dir)?
            .rows
            .into_iter()
            .filter(|row| {
                frank_ai::registry::listed(&row.model.api)
                    && !generation.disabled_providers().contains(&row.model.provider)
                    && row_usable(row, &providers, accounts)
            })
            .map(choice_of)
            .collect();
        offered(on, &generation.settings().enabled_models)
    }

    /// The `(provider, id)` of the startup default the settings or `assets/config/app.toml` name,
    /// as read when the chat last built its agent, which `/new`, `/resume` and `/reload` do. `None`
    /// when that row is not in the catalog. pi marks it `· default` in the model picker.
    pub fn default_model(&self) -> Option<(&str, &str)> {
        self.default_model
            .as_ref()
            .map(|(provider, id)| (provider.as_str(), id.as_str()))
    }

    /// The thinking levels the current model supports, in ladder order. pi
    /// `getSupportedThinkingLevels` (models.ts:1230-1239@746d995).
    pub fn available_thinking_levels(&self) -> Vec<ThinkingLevel> {
        supported_levels(&self.row.borrow())
    }

    /// The level `level` runs at on this chat's model: `level` clamped to what the model supports.
    pub fn clamped_thinking(&self, level: ThinkingLevel) -> ThinkingLevel {
        clamp_with_notice(level, &self.available_thinking_levels()).0
    }

    /// Sets the thinking level, clamped to what the current model supports, and returns the level
    /// that took effect and the note its clamp raised. A change is saved to the session; a level the
    /// session already has saves nothing. A change made during a run applies from that run's next
    /// model request. pi `setThinkingLevel` (agent-session.ts:2637-2660).
    pub fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(ThinkingLevel, Option<String>)> {
        self.set_thinking_level_saving(level)
    }

    /// `set_thinking_level` for a caller that just switched the row: the new row's clamp reaches the
    /// agent and `thinking` even when the session cannot record it, because the row changed and the
    /// old row's level must not outlive the switch. During an ultrathink lift the new row's
    /// clamp of `asked` is saved as on master, and the send runs at the higher of that and the lifted
    /// level, clamped to the new row, so a route hop or an overflow promotion keeps the lift.
    pub(super) fn set_thinking_level_for_row(&self) -> Result<(ThinkingLevel, Option<String>)> {
        if let Some(lift) = self.lift.get() {
            let asked = self.asked.get();
            let saved = self.set_thinking_level_saving(asked);
            // The save took `asked` as the lift's level; the send keeps the lifted level.
            if let Some(now) = self.lift.get() {
                self.lift.set(Some(Lift {
                    level: lift.level,
                    ..now
                }));
            }
            let level = if lift.level.rank() > asked.rank() {
                lift.level
            } else {
                asked
            };
            let applied = self.apply_thinking_level(level);
            return saved.map(|_| applied);
        }
        let saved = self.set_thinking_level_saving(self.asked.get());
        if saved.is_err() {
            self.apply_thinking_level(self.asked.get());
        }
        saved
    }

    /// Saves `level` to the session when it changed and then applies it, so a failed append leaves
    /// the agent, `thinking` and `asked` on the saved level.
    fn set_thinking_level_saving(
        &self,
        level: ThinkingLevel,
    ) -> Result<(ThinkingLevel, Option<String>)> {
        // During an ultrathink lift the session still holds the level before it, so a pick is
        // compared with that level, not the lifted one.
        let previous = self
            .lift
            .get()
            .map_or_else(|| self.thinking.get(), |lift| lift.held);
        // The clamp is computed first and saved before anything is applied, so a failed append
        // leaves the agent, `thinking` and `asked` on the saved level.
        let clamped = clamp_with_notice(level, &self.available_thinking_levels()).0;
        if clamped != previous {
            self.session.borrow_mut().append_thinking_level_change(clamped)?;
        }
        self.asked.set(level);
        let (clamped, notice) = self.apply_thinking_level(level);
        // The pick becomes the level the send runs at, so a hop re-applies it, and it stays after the
        // send instead of the level before the lift. A hop applies the pick itself, before the
        // new row's clamp, as `asked` does off a lift.
        if self.lift.get().is_some() {
            self.lift.set(Some(Lift { held: clamped, level }));
        }
        if clamped != previous {
            self.registry
                .emit_session_event(&self.root, EventName::ThinkingLevelSelect, || {
                    SessionEvent::ThinkingLevelSelect {
                        level: clamped.name().to_owned(),
                        previous_level: previous.name().to_owned(),
                    }
                });
        }
        Ok((clamped, notice))
    }

    /// The level-to-warning map the `/thinking` picker shows: a row without per-message effort
    /// sends the level in its top-level effort, so the provider renders the change into the prompt
    /// and the cached prefix of the last completed turn is rewritten. The map is empty when the row
    /// keeps the cache, when the last turn ran on another row, when it is older than the short
    /// cache window, or no turn has completed. The cost is the last turn's cached tokens at the
    /// tier rates the turn's usage selects, cache-write instead of cache-read.
    pub fn thinking_cache_notes(&self) -> Result<BTreeMap<String, String>> {
        let row = self.row.borrow();
        // An openai-completions row sends its level as the request's reasoning_effort, outside the
        // prompt, so a level change rewrites no cached prefix.
        if row.model.per_message_effort_beta().is_some() || row.model.api == "openai-completions" {
            return Ok(BTreeMap::new());
        }
        // The estimate describes the cache the next request would read, so it holds only for the
        // row the last turn ran on and within the short cache window. A row whose marker lives an
        // hour loses the note for minutes 5 to 60 rather than overstating a cold cache.
        let call = self.last_call()?.filter(|call| {
            call.provider == row.model.provider
                && call.model_requested == row.model.id
                && call
                    .timing
                    .request_start_ms
                    .is_some_and(|started| now_ms().saturating_sub(started) <= 5 * 60 * 1000)
        });
        let Some(usage) = call.map(|call| call.usage) else {
            return Ok(BTreeMap::new());
        };
        let (Some(read), Some(write)) = (usage.cache_read, usage.cache_write) else {
            return Ok(BTreeMap::new());
        };
        let cached = read.saturating_add(write);
        if cached == 0 {
            return Ok(BTreeMap::new());
        }
        let Some(rates) = row.model.cost.rates_for(&usage) else {
            return Ok(BTreeMap::new());
        };
        let usd = |cost: frank_types::Cost| cost.0 as f64 / 1e9;
        let dollars = rates
            .cache_write
            .zip(rates.cache_read)
            .map(|(write, read)| {
                format!(
                    " (about ${:.2} instead of ${:.2})",
                    usd(write.cost_of(cached)),
                    usd(read.cost_of(cached))
                )
            })
            .unwrap_or_default();
        let note = format!(
            "{} carries no mid-chat effort: this change rewrites the ~{cached} cached tokens{}",
            row.model.id, dollars
        );
        Ok(self
            .available_thinking_levels()
            .into_iter()
            .filter(|level| *level != self.thinking.get())
            .map(|level| (level.name().to_owned(), note.clone()))
            .collect())
    }

    /// The hook a staged model or level carries: it swaps in the route a switch made during the turn left pending, with that route's chain, when the settings take effect.
    fn route_switch(&self) -> Rc<dyn Fn()> {
        let pending = self.pending_route.clone();
        let route = self.route.clone();
        let chain = self.chain.clone();
        Rc::new(move || {
            if let Some(next) = pending.borrow_mut().take() {
                *route.borrow_mut() = next.route;
                *chain.borrow_mut() = next.chain;
            }
        })
    }

    /// Clamps `level` to what the model supports and sets it on the agent and the chat. A clamp queues
    /// its notice once until `take_warnings` drains it, and returns it for the caller's reply. It writes
    /// nothing to the session: `set_thinking_level` saves a change, and `navigate` takes the level the
    /// branch recorded.
    pub(super) fn apply_thinking_level(&self, level: ThinkingLevel) -> (ThinkingLevel, Option<String>) {
        let (clamped, notice) = clamp_with_notice(level, &self.available_thinking_levels());
        // A reply that runs takes the level at its next request; an idle agent takes it now.
        self.agent.set_next_request(RequestSettings {
            model: row_model_ref(&self.row.borrow()),
            thinking_level: clamped,
            on_apply: Some(self.route_switch()),
        });
        self.thinking.set(clamped);
        if let Some(notice) = &notice {
            let mut warnings = self.warnings.borrow_mut();
            if !warnings.contains(notice) {
                warnings.push(notice.clone());
            }
        }
        (clamped, notice)
    }

    /// Switches to the model `selector` names, `provider/id` or a unique bare id, and applies the
    /// current thinking level to it. Returns the new row's catalog `warning`, when it has one, for
    /// the caller to show: printing it here would corrupt the TUI. A reply that runs takes the model at
    /// its next request; its tools and prompt install when the turn settles. An idle switch fails before
    /// anything changes if the prompt cannot be built. pi `setModel` (agent-session.ts:2502-2522), without its auth check.
    /// The pick becomes the chat's model, so a `/new` or `/resume` keeps it.
    /// The tool definitions are rebuilt for the new row's context window, so a switch rescales the
    /// tool-result byte cap, and its descriptions, without a reload. The system prompt is rebuilt
    /// with them, so a switch also carries the instruction files as they read now.
    pub async fn set_model(&self, selector: &str) -> Result<Option<String>> {
        self.apply_model(selector, ModelSource::User).await
    }

    /// Installs the tools and prompt a model switch left for the next idle moment: the start and the end of
    /// each turn. A reply that streams keeps its surface until then. A build that fails keeps the flag, so the
    /// next settle tries again.
    async fn settle(&self) -> Result<()> {
        if !self.rebuild_pending.get() || self.in_turn.get() {
            return Ok(());
        }
        let generation = self.shared.generation();
        let row = self.row.borrow().clone();
        let mut warnings = Vec::new();
        let surface = self.build_surface(&generation, &row, &mut warnings).await;
        self.warnings.borrow_mut().extend(warnings);
        let mut surface = surface?;
        // A stored key that still matches means no model or mode switch waits here, only settings or
        // `/fast`: the chat keeps the instruction files it read, so a write of an unrelated key does
        // not bring in an edit of `AGENTS.md`. The project text it read is the one it was last told, and a
        // switch reads them again, as an idle one does.
        let stored = self.session.borrow().frozen_prompt();
        let same_key = stored.is_some_and(|stored| stored.context_key == self.context_key(&generation, &row));
        if same_key {
            let read = self.delivered.borrow().project.clone();
            prompt_build::keep_instructions(&mut surface.prompt, read.as_deref(), generation.settings().context_max_bytes);
        }
        let installed = Box::pin(self.install_surface(&generation, &row, surface, same_key)).await?;
        self.rebuild_pending.set(installed == Installed::Held);
        self.agent.replace_messages(self.history_once()?)?;
        if installed == Installed::Replaced { self.freeze() } else { Ok(()) }
    }

    /// The tools and prompt `row` decides, built from the instruction files as they read now.
    async fn build_surface(
        &self,
        generation: &Generation,
        row: &ModelRow,
        warnings: &mut Vec<String>,
    ) -> Result<RunSurface> {
        let landed_base = self.lane_landed_base(&generation.setup, warnings).await;
        let loaded_rules = read_rules(
            generation,
            self.lane.as_ref().and_then(|lane| lane.seat.as_deref()),
        )
        .await?;
        self.surface(generation, row, warnings, None, landed_base, &loaded_rules)
    }

    /// The built-in tool names in `names`, in order: MCP and extension tools are left out.
    fn builtin_tool_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        names.filter(|name| crate::tool_table::lookup(name).is_some()).collect()
    }

    /// Whether a rebuild's fresh tools change what this chat's tool policy gives or refuses:
    /// a built-in tool added or removed, or a direct tool the gate now denies. A changed schema
    /// text, a new build that keeps the name, and a direct tool newly offered are not a policy
    /// change, so a running chat keeps the tool list it started with.
    pub(super) fn tool_selection_moved(
        &self,
        fresh: &[Box<dyn AgentTool>],
        filter: &frank_tool_api::dispatch::ToolFilter,
    ) -> bool {
        let old = self.agent.offered_list();
        // Membership only: a loaded device sits at the end of the stored wire order but at its
        // active position in a fresh build, and that reordering alone is not a policy change.
        let mut old_builtins = Self::builtin_tool_names(old.iter().map(|tool| tool.name.as_str()));
        let fresh_names: Vec<String> = fresh
            .iter()
            .filter(|tool| tool.offered())
            .map(|tool| tool.definition().name.clone())
            .collect();
        let mut fresh_builtins = Self::builtin_tool_names(fresh_names.iter().map(String::as_str));
        old_builtins.sort_unstable();
        fresh_builtins.sort_unstable();
        if old_builtins != fresh_builtins {
            return true;
        }
        old.iter()
            .filter(|tool| crate::tool_table::lookup(&tool.name).is_none())
            .any(|tool| !filter.allows_injected(&tool.name))
    }

    /// Whether any direct (MCP or extension) tool the chat currently offers is no longer offered
    /// by a full rebuild: a revoked grant or a removed server row. A configured MCP server whose
    /// connection timed out keeps its tools offered (as on resume), and a newly offered direct
    /// tool does not rewrite the running list, so a late connection does not either.
    fn direct_tool_gone(
        old: &[frank_types::Tool],
        fresh: &[Box<dyn AgentTool>],
        filter: &frank_tool_api::dispatch::ToolFilter,
        configured: &[String],
    ) -> bool {
        let fresh_names: Vec<&str> = fresh
            .iter()
            .filter(|tool| tool.offered())
            .map(|tool| tool.definition().name.as_str())
            .collect();
        let configured_tool = |name: &str| {
            configured.iter().any(|server| {
                let prefix: String = format!("mcp__{server}__")
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '_' {
                            c.to_string()
                        } else {
                            "_".repeat(c.len_utf16())
                        }
                    })
                    .collect();
                name.starts_with(&prefix)
            })
        };
        old.iter()
            .filter(|tool| crate::tool_table::lookup(&tool.name).is_none())
            .any(|tool| {
                !filter.allows_injected(&tool.name)
                    || (!fresh_names.contains(&tool.name.as_str())
                        && !configured_tool(&tool.name))
            })
    }

    /// Gives the agent the tools, the stream and the prompt `surface` built for `row`. Only an idle agent takes
    /// them, so the caller holds the turn back while a run streams.
    /// With `same_key` the front stays as the chat sent it when the tools and devices the surface gives are the
    /// ones the agent holds and no MCP server restarted: the changed blocks reach the model as updates. Any
    /// other change installs the front and the tools the surface built.
    async fn install_surface(
        &self,
        generation: &Generation,
        row: &ModelRow,
        mut surface: RunSurface,
        same_key: bool,
    ) -> Result<Installed> {
        // Every fallible step runs before the chat stores anything, so a failure leaves it as it was.
        let mut warnings = Vec::new();
        let (mcp, mut direct) = self.direct_tools(&generation.setup, &mut warnings).await?;
        let spend = Rc::new(self.spend_gate()?);
        // Same lazy mounting and refusals as `install()`, so a rebuild offers a lazy tool as its
        // device, not its full definition, and a denied name never becomes loadable.
        let texts =
            crate::prompt::PromptTexts::load(&generation.setup.agent_dir, generation.setup.seed())?;
        let tool_settings = generation
            .setup
            .loaded
            .settings
            .get::<frank_settings::tools::ToolsSettings>();
        let lazy = surface.devices.deferred(&tool_settings.lazy, &tool_settings.lane_lazy);
        let write_present = surface
            .definitions
            .iter()
            .any(|definition| definition.tool.definition().name == "write");
        // The devices mount into this surface's own map. A kept front keeps the agent's devices, so the map is
        // compared with the agent's below and dropped when they match.
        direct = finish(
            direct,
            &lazy,
            &surface.devices,
            write_present,
            &mut surface.prompt,
            &texts,
        );
        let (filter, _) = tool_gate(&generation.setup, &self.overrides)?;
        direct.extend(filter.refusals(
            &crate::tool_table::names().collect::<Vec<_>>(),
            crate::tool_table::catalog(),
        ));
        self.plan.set_offered(
            surface
                .definitions
                .iter()
                .map(|definition| definition.tool.definition().name.clone()),
        );
        // The tools the surface gives the agent, in the order it holds them: the built definitions, then the direct tools.
        let offered: Vec<frank_types::Tool> = surface
            .definitions
            .iter()
            .map(|definition| definition.tool.definition().clone())
            .chain(direct.iter().map(|tool| tool.definition().clone()))
            .collect();
        // The front holds only when nothing the model can call changed: the tools and devices the agent holds are
        // these, and no MCP server restarted, since its old tools would answer that the server is closed.
        let kept = same_key
            && !matches!(mcp, SurfaceResult::Applied { .. })
            && same_tools(offered, self.agent.tool_list())
            && mounts(&surface.devices) == mounts(&self.devices.borrow());
        let installed = if kept {
            if self.deliver_updates(&surface.prompt)? {
                Installed::Kept
            } else {
                Installed::Held
            }
        } else {
            self.carry_devices(&surface.devices, &surface.definitions);
            let tools: Vec<Box<dyn AgentTool>> = surface
                .definitions
                .into_iter()
                .map(|definition| definition.tool)
                .chain(direct)
                .collect();
            // Under the prompt's key, a running chat keeps the wire tool list it already offers
            // unless its policy changed: a new build's schema text or an MCP server connecting does
            // not rewrite its cached prefix. The list is the one in memory (the stored offer filtered
            // for this lane's mcpExclude, or the held order when no offer is set), not the journal's.
            let stored = self.session.borrow().frozen_prompt();
            let same_key = stored
                .as_ref()
                .is_some_and(|entry| entry.context_key == self.context_key(generation, row));
            let old = self.agent.offered_list();
            let mcp = frank_mcp::mcp::config::load(
                &generation.setup.agent_dir,
                generation.setup.project_config().as_deref(),
                &generation.setup.plugin_mcp(&mut Vec::new())?,
                &generation.setup.app.mcp,
            );
            let lane = self.lane.as_ref();
            let configured: Vec<String> = mcp
                .servers
                .iter()
                .filter(|server| server.config.enabled && server.config.frank.is_none())
                .filter(|server| !lane.is_some_and(|lane| lane.mcp_exclude.contains(&server.name)))
                .filter(|server| {
                    lane.and_then(|lane| lane.mcp.as_deref())
                        .is_none_or(|names| names.contains(&server.name))
                })
                .map(|server| server.name.clone())
                .collect();
            let pinned = (same_key
                && !self.tool_selection_moved(&tools, &filter)
                && !Self::direct_tool_gone(&old, &tools, &filter, &configured))
                .then_some(old);
            self.agent.replace_tools(tools)?;
            if let Some(pinned) = pinned {
                self.agent.set_offered(Some(pinned))?;
            }
            Installed::Replaced
        };
        self.warnings.borrow_mut().extend(warnings);
        self.agent.set_model(
            Rc::new(RouteStream {
                route: self.route.clone(),
                options: self.next_turn.borrow().options,
                chain: self.chain.clone(),
                warnings: self.warnings.clone(),
                inflight: self.inflight.clone(),
                lane_id: self.lane_id.clone(),
                step_models: self.step_models.clone(),
                spend,
                journal: Some(self.route_journal()),
                off_refusal: self.off_refusal.clone(),
                max_wait: std::time::Duration::from_millis(
                    generation.settings().get::<RetrySettings>().max_agent_delay_ms,
                ),
            }),
            row_model_ref(row),
            loop_guard_for(&self.next_turn.borrow().loop_guard, row),
        )?;
        self.refresh_outage_wait(row);
        if installed == Installed::Replaced {
            self.record_applied_flags();
            self.agent.set_system_prompt(surface.prompt.render());
            *self.delivered.borrow_mut() = Delivered::of(&surface.prompt);
            *self.prompt.borrow_mut() = surface.prompt;
            *self.devices.borrow_mut() = surface.devices;
            self.browser_page.set(surface.browser);
        }
        Ok(installed)
    }

    /// Switches the chat to `selector`, recording `source` as why. A `User` pick is the chat's
    /// model from then on, which a `/new`, `/resume` and every child launch carry. A profile's
    /// root row is applied as `Profile`, so it never reaches a child as an explicit launch
    /// override.
    async fn apply_model(&self, selector: &str, source: ModelSource) -> Result<Option<String>> {
        let row = catalog::find(selector, &self.agent_dir)?;
        Ok(self.switch_to_row(row, source).await?.0)
    }

    /// Switches the chat to `row` on its own accounts, with no chain and no pin. See `switch_row`
    /// for what it returns.
    async fn switch_to_row(
        &self,
        row: ModelRow,
        source: ModelSource,
    ) -> Result<(Option<String>, Option<ChatRoute>)> {
        let row = self.row_for_route(row);
        let generation = self.shared.generation();
        let route = self.route_for(&row, &generation).map_err(|refused| {
            if source == ModelSource::User && self.lane.is_none() {
                generation.setup.sign_in_or(refused, &row, &self.accounts.borrow())
            } else {
                refused
            }
        })?;
        // The prompt names the tools the new row offers and carries the instruction files as they read now.
        // An idle switch installs it before anything changes, so a file that cannot be built fails the switch.
        // A reply that streams keeps its surface; `settle` installs the new one when the turn starts or ends.
        let idle = !self.in_turn.get();
        let mut warnings = Vec::new();
        if idle {
            let surface = self.build_surface(&generation, &row, &mut warnings).await?;
            Box::pin(self.install_surface(&generation, &row, surface, false)).await?;
        }
        self.warnings.borrow_mut().extend(warnings);
        let next = ChatRoute {
            route,
            chain: None,
            pinned: false,
        };
        self.switch_row(row, next, source, idle)
    }

    /// Puts the chat on `row` and `next` and records the model change with `source`. An idle chat,
    /// whose surface the caller installed, takes the route now and gets back the one it replaced;
    /// in a turn the route waits for the next request. Also returns the row's catalog warning and
    /// the level clamp, when there are any.
    fn switch_row(
        &self,
        row: ModelRow,
        next: ChatRoute,
        source: ModelSource,
        idle: bool,
    ) -> Result<(Option<String>, Option<ChatRoute>)> {
        let warning = row.warning.clone();
        // The row in effect before this switch, read before anything changes: `model_id` tracks only
        // user picks, so it cannot name the model a profile or restore switch replaced.
        let previous = {
            let current = self.row.borrow();
            format!("{}/{}", current.model.provider, current.model.id)
        };
        let pinned = self.account_pinned.replace(next.pinned);
        let replaced = if idle {
            *self.pending_route.borrow_mut() = None;
            Some(ChatRoute {
                route: self.route.replace(next.route),
                chain: self.chain.replace(next.chain),
                pinned,
            })
        } else {
            // A reply streams: its retries still read the route, so the new route waits for the next request boundary, where the staged model takes effect (route_switch).
            *self.pending_route.borrow_mut() = Some(next);
            None
        };
        *self.disabled.borrow_mut() = self.shared.generation().disabled_providers().to_vec();
        let switched = format!("{}/{}", row.model.provider, row.model.id);
        let appended = self.session.borrow_mut().append_model_change(
            &row.model.provider,
            &row.model.id,
            source,
            None,
            None,
            Vec::new(),
        );
        if source == ModelSource::User {
            *self.model_id.borrow_mut() = Some(format!("{}/{}", row.model.provider, row.model.id));
        }
        *self.row.borrow_mut() = row;
        self.rebuild_pending.set(!idle);
        // Re-applied even when the append failed, so the agent, the row and the level agree. A reply that
        // streams takes the level at its next request.
        let level = self.set_thinking_level_for_row();
        appended?;
        let (_, clamp) = level?;
        if idle {
            // A `!` run's cap is the row's window, so the held messages are recut for the new row.
            self.agent.replace_messages(self.history_once()?)?;
            self.freeze()?;
        }
        // pi's `_emitModelSelect` returns early when the model is unchanged, so a re-pick of the
        // current model sends nothing.
        if previous != switched {
            self.registry
                .emit_session_event(&self.root, EventName::ModelSelect, || SessionEvent::ModelSelect {
                    model: switched,
                    previous_model: Some(previous),
                });
        }
        let notice = [warning, clamp]
            .into_iter()
            .flatten()
            .reduce(|first, second| format!("{first}\n{second}"));
        Ok((notice, replaced))
    }

    /// Steps the thinking level to the next level the model supports, wrapping. `None` when the
    /// model has no reasoning. A level the list lacks takes its first entry, the donor's rule: pi
    /// `cycleThinkingLevel` (agent-session.ts:2666-2678) keeps `indexOf` at -1, so `(-1 + 1) % len`
    /// is 0.
    pub fn cycle_thinking_level(&self) -> Result<Option<ThinkingLevel>> {
        let (reasoning, current) = self.thinking();
        if !reasoning {
            return Ok(None);
        }
        let levels = self.available_thinking_levels();
        let next = match levels.iter().position(|&level| level == current) {
            Some(index) => levels[step(index, levels.len(), CycleDirection::Forward)],
            None => levels[0],
        };
        self.set_thinking_level(next).map(|(level, _)| Some(level))
    }

    /// Steps the model to the next or previous row `available_models` lists, wrapping. Fewer than
    /// two rows leaves nothing to step to: `OneScoped` when `enabledModels` names patterns, else
    /// `OneAvailable`. A current model the list lacks counts as index 0, the donor's rule: pi
    /// `_cycleScopedModel` (agent-session.ts:2561-2600). The switch is `set_model`, so it saves the
    /// same entries.
    pub async fn cycle_model(&self, direction: CycleDirection) -> Result<ModelCycle> {
        let rows = self.available_models()?;
        if rows.len() < 2 {
            let scoped = !self.shared.generation().settings().enabled_models.is_empty();
            return Ok(if scoped {
                ModelCycle::OneScoped
            } else {
                ModelCycle::OneAvailable
            });
        }
        let (provider, id) = (self.provider(), self.model_id());
        let position = rows
            .iter()
            .position(|row| row.provider == provider && row.id == id);
        let next = &rows[step(position.unwrap_or(0), rows.len(), direction)];
        let selector = format!("{}/{}", next.provider, next.id);
        let warning = self.set_model(&selector).await?;
        Ok(ModelCycle::Switched { warning })
    }

    /// The text a queued message carries: `text` with its prompt template expanded, then its
    /// `/skill:` or `/playbook:` command. A queued message cannot return an error, so an unreadable
    /// skill file or an unknown playbook leaves its command as typed; that error surfaces only
    /// from `send`.
    pub(super) fn expanded<'a>(&self, text: &'a str) -> Cow<'a, str> {
        // `expand_steer` with this chat's skills, so a root chat's queued text expands only
        // from the root catalog; `expand_steer` itself serves the daemon's pre-chat queue,
        // which has no chat (and no seat) yet.
        let generation = self.shared.generation();
        let templated = templates::expand(text, &generation.templates);
        match skills::expand_command(
            &templated,
            &self.skills(),
            &generation.playbooks,
            generation.settings().skill_invocation.into(),
            &generation.setup.agent_dir,
            generation.setup.seed(),
            generation.settings().get::<FactorySettings>().enabled,
            generation.settings().get::<frank_settings::research::ResearchSettings>().online,
        ) {
            Ok(Cow::Owned(owned)) => Cow::Owned(owned),
            _ => templated,
        }
    }

    /// Turns the newest queued follow-up into a steering message. `false` when none is queued.
    pub fn promote_follow_up(&self) -> bool {
        let (_, follow_ups) = self.queued_texts();
        let newest = follow_ups.last().cloned();
        let promoted = self.agent.promote_follow_up();
        if let Some(text) = newest
            && promoted
        {
            let mut table = self.queued_ids.borrow_mut();
            if let Some(entry) = table.iter_mut().rev().find(|entry| !entry.steer && entry.text == text) {
                entry.steer = true;
            }
        }
        promoted
    }

    /// Drops every queued steering and follow-up message, and returns the texts it dropped, steering
    /// then follow-up.
    pub fn clear_queues(&self) -> (Vec<String>, Vec<String>) {
        let dropped = self.queued_texts();
        self.agent.clear_all_queues();
        self.queued_ids.borrow_mut().clear();
        dropped
    }

    /// Records a queued steer or follow-up under the id its queue answer names: the client's own id when
    /// it sent one, else a new id. `text` is the text the queue holds the message by. Returns the id.
    pub fn track_queued(&self, steer: bool, id: Option<&str>, text: String) -> String {
        let id = match id {
            Some(id) => id.to_owned(),
            None => {
                let seq = self.queued_seq.get() + 1;
                self.queued_seq.set(seq);
                format!("r{}-{seq}", std::process::id())
            }
        };
        self.queued_ids.borrow_mut().push(QueuedId {
            id: id.clone(),
            steer,
            text,
        });
        self.prune_queued_ids();
        id
    }

    /// Drops the queued messages the ids name, and returns the ids it dropped, steering then follow-up.
    /// An id drops the first copy of its text the queue holds, so two copies of one text take two ids.
    /// An id whose message already ran names nothing and drops nothing.
    pub fn clear_queued_ids(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>) {
        self.prune_queued_ids();
        let mut dropped: (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for (steer, ids) in [(true, steering), (false, follow_up)] {
            for id in ids {
                let entry = {
                    let mut table = self.queued_ids.borrow_mut();
                    table
                        .iter()
                        .position(|entry| entry.steer == steer && entry.id == *id)
                        .map(|at| table.remove(at))
                };
                let Some(entry) = entry else {
                    continue;
                };
                let gone = if steer {
                    self.clear_queued(std::slice::from_ref(&entry.text), &[]).0
                } else {
                    self.clear_queued(&[], std::slice::from_ref(&entry.text)).1
                };
                if !gone.is_empty() {
                    if steer {
                        dropped.0.push(entry.id);
                    } else {
                        dropped.1.push(entry.id);
                    }
                }
            }
        }
        dropped
    }

    /// Forgets the queued ids whose copy the queue no longer holds: the message ran, or a clear by text
    /// dropped it. Per kind and text, the newest ids keep the copies the queue holds.
    fn prune_queued_ids(&self) {
        let (steers, follow_ups) = self.queued_texts();
        let mut copies: Vec<(bool, String, usize)> = Vec::new();
        for (steer, texts) in [(true, steers), (false, follow_ups)] {
            for text in texts {
                match copies.iter_mut().find(|(kind, held, _)| *kind == steer && *held == text) {
                    Some(slot) => slot.2 += 1,
                    None => copies.push((steer, text, 1)),
                }
            }
        }
        let entries = std::mem::take(&mut *self.queued_ids.borrow_mut());
        let mut kept = Vec::new();
        for entry in entries.into_iter().rev() {
            if let Some(slot) = copies
                .iter_mut()
                .find(|(kind, held, left)| *kind == entry.steer && *held == entry.text && *left > 0)
            {
                slot.2 -= 1;
                kept.push(entry);
            }
        }
        kept.reverse();
        *self.queued_ids.borrow_mut() = kept;
    }

    /// Drops the queued messages whose text is in `steering` or `follow_up`, the first copy in queue
    /// order for each listed text, and keeps every other queued message. A listed text the queue no
    /// longer holds is skipped, since the loop already took it. Returns the texts it dropped, steering
    /// then follow-up, so a caller restores only those.
    pub fn clear_queued(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>) {
        fn taker<'a>(listed: &[String], dropped: &'a mut Vec<String>) -> impl FnMut(&Message) -> bool + 'a {
            let mut left = listed.to_vec();
            move |message| {
                let Some(text) = queued_text(message) else {
                    return false;
                };
                let Some(at) = left.iter().position(|listed| *listed == text) else {
                    return false;
                };
                left.remove(at);
                dropped.push(text);
                true
            }
        }
        let (mut dropped_steering, mut dropped_follow_up) = (Vec::new(), Vec::new());
        self.agent.drop_queued(
            &mut taker(steering, &mut dropped_steering),
            &mut taker(follow_up, &mut dropped_follow_up),
        );
        (dropped_steering, dropped_follow_up)
    }

    /// The text of each queued steering message and follow-up, in queue order, as every attached
    /// client draws them.
    pub fn queued_texts(&self) -> (Vec<String>, Vec<String>) {
        let (steers, follow_ups) = self.queued_inputs();
        (
            steers.into_iter().map(|(text, _)| text).collect(),
            follow_ups.into_iter().map(|(text, _)| text).collect(),
        )
    }

    /// The text and images of each queued steering message and follow-up, in queue order. A queue
    /// saved and restored from these keeps the images a message carries.
    pub fn queued_inputs(&self) -> (QueuedInputs, QueuedInputs) {
        fn inputs(messages: Vec<Message>) -> QueuedInputs {
            messages.iter().filter_map(queued_input).collect()
        }
        let (steers, follow_ups) = self.agent.queued();
        (inputs(steers), inputs(follow_ups))
    }

    /// Takes the queued steering messages and follow-ups off the queue, steering first, oldest first,
    /// so the turn can answer them as its own messages before it ends.
    pub fn take_queued_messages(&self) -> Vec<Message> {
        self.agent.take_queued()
    }

    /// The text of each queued user message among `messages`, in order.
    pub fn queued_message_texts(&self, messages: &[Message]) -> Vec<String> {
        messages.iter().filter_map(queued_input).map(|(text, _)| text).collect()
    }

    /// The customType of the session entry that records the chat's queued steer texts. Its content
    /// is `{"steers": [text, ...]}`, each text masked as the loop masks it before the transcript
    /// holds it, so a steer the loop has not drained yet survives a daemon kill.
    pub const QUEUED_STEERS_ENTRY: &'static str = "queued_steers";

    /// Records the queued steer texts in the session transcript, masked as the loop masks them. A
    /// lane send calls this right after a steer is queued; a later record replaces an earlier one.
    /// A fresh session whose first conversation message has not been pushed yet is written now, so
    /// the record is in the session file and not only in memory. Returns the record's entry id.
    pub fn record_queued_steers(&self) -> Result<String> {
        let (steers, _) = self.queued_texts();
        let masked: Vec<String> = steers.iter().map(|text| self.mask_for_transcript(text)).collect();
        let content = serde_json::json!({ "steers": masked }).to_string();
        let mut session = self.session.borrow_mut();
        let id = session.append_custom(Self::QUEUED_STEERS_ENTRY, &content)?;
        if !session.is_flushed() {
            session.persist_now()?;
        }
        Ok(id)
    }

    /// Queues again every steer the newest `queued_steers` record on the branch lists that no user
    /// message on the branch after that record carries, so a lane resumed after a kill delivers a
    /// recorded steer the loop had not drained yet exactly once. Returns how many were queued.
    pub fn recover_queued_steers(&self) -> Result<usize> {
        let mut pending: Vec<String> = Vec::new();
        {
            let session = self.session.borrow();
            let entries = session.entries_of_kinds(true, |kind| {
                matches!(kind, Kind::Unknown | Kind::Message(Role::User))
            })?;
            for entry in entries {
                match entry.as_ref() {
                    SessionEntry::Unknown(unknown)
                        if unknown.kind == "custom"
                            && unknown.rest.get("customType").and_then(Value::as_str)
                                == Some(Self::QUEUED_STEERS_ENTRY) =>
                    {
                        let Some(content) = unknown.rest.get("content").and_then(Value::as_str) else {
                            continue;
                        };
                        let Ok(value) = serde_json::from_str::<Value>(content) else {
                            continue;
                        };
                        let Some(steers) = value.get("steers").and_then(Value::as_array) else {
                            continue;
                        };
                        pending = steers
                            .iter()
                            .filter_map(|steer| steer.as_str().map(str::to_owned))
                            .collect();
                    }
                    SessionEntry::Message(entry) => {
                        if let Message::User(user) = &entry.message {
                            let text = user_message_text(&user.content);
                            if let Some(at) = pending.iter().position(|queued| queued == &text) {
                                pending.remove(at);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let count = pending.len();
        for text in pending {
            self.queue_admitted_steer(&text);
        }
        Ok(count)
    }

    /// `text` masked the way the loop masks a message before it reaches the agent and the
    /// transcript: with the masking the chat's own agent holds, so the record's text is the text
    /// the loop will append.
    fn mask_for_transcript(&self, text: &str) -> String {
        self.agent.mask_text(text)
    }

    /// The failed transcript write of this chat's session that no later write has made good.
    pub fn transcript_write_error(&self) -> Option<String> {
        self.session.borrow().write_error()
    }

    /// Whether the active branch holds a user or assistant message, or a `bash_execution` run.
    pub fn has_conversation(&self) -> Result<bool> {
        self.session.borrow().has_conversation()
    }

    /// Copies the active branch into a new session, as `/clone` does. `None` when the copy is not
    /// written to disk. The agent keeps its messages, since the branch is unchanged.
    pub fn clone_session(&self) -> Result<Option<PathBuf>> {
        let mut session = self.session.borrow_mut();
        let Some(leaf) = session.leaf_id().map(str::to_owned) else {
            bail!("Nothing to clone");
        };
        let parent = session.path().map(Path::to_path_buf);
        let child = session.create_branched_session_keep_lane(&leaf, self.lane.is_some())?;
        self.name_session(session.header().id.clone());
        self.warnings.borrow_mut().extend(carry_todo(&session, parent.as_deref(), session.path())?);
        Ok(child)
    }

    /// Names the session this chat runs now to its job and child registries, as the build does, after
    /// a fork or clone moved the chat. Work started before stays with the session it ran under.
    fn name_session(&self, id: String) {
        self.jobs.set_session(Some(id.clone()));
        self.children.set_session(Some(id));
    }

    /// Copies the active branch into a new session file without replacing this session: the copy
    /// holds what the session has saved so far and the chat stays on its session.
    pub fn copy_session(&self) -> Result<Option<PathBuf>> {
        let session = self.session.borrow();
        let Some(leaf) = session.leaf_id().map(str::to_owned) else {
            bail!("Nothing to clone");
        };
        let child = session.copy_branch_keep_lane(&leaf, self.lane.is_some())?;
        self.warnings.borrow_mut().extend(carry_todo(&session, session.path(), child.as_deref())?);
        Ok(child)
    }

    /// Forks the session as `/fork` does: starts a new session before the user message `id` and
    /// returns that message's text for the input box. Forking before the root message starts an
    /// empty child session. The agent then runs the new branch.
    pub fn fork(&self, id: &str) -> Result<Option<String>> {
        let mut session = self.session.borrow_mut();
        if session.entry(id)?.is_none() {
            bail!("Entry {id} not found");
        }
        let Some(text) = session
            .user_messages()?
            .into_iter()
            .find(|(entry, _)| entry == id)
            .map(|(_, text)| crate::own_text(&text).to_owned())
        else {
            bail!("Invalid entry ID for forking");
        };
        let parent = match session.entry(id)?.as_deref() {
            Some(SessionEntry::Message(message)) => message.parent_id.clone(),
            _ => None,
        };
        let parent_file = session.path().map(Path::to_path_buf);
        match parent {
            Some(parent) => session.create_branched_session_keep_lane(&parent, self.lane.is_some())?,
            None => session.new_child_session_keep_lane(self.lane.is_some())?,
        };
        self.name_session(session.header().id.clone());
        self.warnings.borrow_mut().extend(carry_todo(&session, parent_file.as_deref(), session.path())?);
        self.agent.replace_messages(
            session
                .build_session_context(Some(self.bash_run_context_bytes()))?
                .messages,
        )?;
        Ok(Some(text))
    }

    /// Exports the session for `/export`. An `output` ending in `.jsonl` gets the active branch as
    /// JSONL, one ending in `.txt` gets the plain-text transcript; any other `output`, or none, gets
    /// an HTML page. Returns the path written.
    pub fn export(&self, output: Option<&Path>) -> Result<PathBuf> {
        let output = output
            .map(|path| {
                let text = path.to_str().context("the export path is not UTF-8")?;
                frank_fs::path_utils::expand_tilde(text)
            })
            .transpose()?;
        let output = output.as_deref();
        let by_extension = output.and_then(|path| {
            path.to_str()
                .filter(|text| text.ends_with(".jsonl") || text.ends_with(".txt"))
                .map(|_| path)
        });
        match by_extension {
            Some(path) => {
                self.session.borrow().refuse_damaged_rewind()?;
                let path = &self.cwd.join(path);
                if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                let text = if path.to_str().is_some_and(|text| text.ends_with(".txt")) {
                    frank_session::session::text_transcript(&self.session.borrow())?
                } else {
                    self.session.borrow().branch_jsonl()?
                };
                fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
                Ok(path.to_path_buf())
            }
            None => {
                let system = self.agent.system_prompt().unwrap_or_default();
                export_html::export_session(
                    &self.session.borrow(),
                    &system,
                    &self.agent.tool_list(),
                    output,
                    &self.export_html_name,
                    &self.cwd,
                )
            }
        }
    }

    /// The session's standalone HTML page as text, with this chat's system prompt and tools. It is
    /// the page `/export` writes and `/share` seals; nothing is written to disk here.
    pub fn session_html(&self) -> impl Future<Output = Result<String>> + use<> {
        let system = self.agent.system_prompt().unwrap_or_default();
        let tools = self.agent.tool_list();
        self.read_off_loop(move |reader| reader.html_for(Some(system.as_str()), &tools))
    }
}

/// Root turns between reloads of the root context packet (`daemon/root-context.md`) into the system
/// prompt. A named constant, not a settings key: the packet is written by `tools/root-context.py`, so
/// there is no per-install knob to set.
pub const ROOT_CONTEXT_EVERY_TURNS: u32 = 20;

/// The error a failed overflow recovery returns. A dead end appends its reason in parentheses.
const RECOVERY_FAILED: &str = "Context overflow recovery failed after one compact-and-retry attempt. Reduce the context or switch to a model with a larger context window.";

/// `path` with the home directory written as `~`, the way the rest of Frank prints a path.
fn home_path(path: &Path) -> String {
    let Some(home) = env::home_dir() else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The ids of the jobs a background job notice names, none for any other message.
fn noticed_jobs(message: &Message) -> Vec<String> {
    let Message::Custom(custom) = message else {
        return Vec::new();
    };
    if custom.custom_type != "background-job" {
        return Vec::new();
    }
    let jobs = custom.details.as_ref().and_then(|details| details["jobs"].as_array());
    jobs.into_iter()
        .flatten()
        .filter_map(|job| job["id"].as_str().map(str::to_owned))
        .collect()
}

/// The text the children ledger records for a delivered message: a user message's text, or a
/// background-task notice's (an earlier issue). Kept apart from `queued_text`, which the queue shows.
fn delivered_text(message: &Message) -> Option<String> {
    match message {
        Message::User(_) => queued_text(message),
        Message::Custom(custom) if custom.custom_type == "background-task" => {
            Some(user_message_text(&custom.content))
        }
        _ => None,
    }
}

/// The text a queued message shows its clients: `queued_input`'s text, with the images left out.
fn queued_text(message: &Message) -> Option<String> {
    queued_input(message).map(|(text, _)| text)
}

/// The text a queued message shows its clients, and its images: a user message's text blocks joined
/// with a newline, with the image blocks kept apart. An image-only message has empty text. Any other
/// message queues nothing.
fn queued_input(message: &Message) -> Option<(String, Vec<frank_types::ImageContent>)> {
    let Message::User(user) = message else {
        return None;
    };
    Some(match &user.content {
        UserMessageContent::Text(text) => (text.clone(), Vec::new()),
        UserMessageContent::Blocks(blocks) => {
            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    frank_types::UserContent::Text(text) => Some(text.text.as_str()),
                    frank_types::UserContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let images = blocks
                .iter()
                .filter_map(|block| match block {
                    frank_types::UserContent::Image(image) => Some(image.clone()),
                    frank_types::UserContent::Text(_) => None,
                })
                .collect();
            (text, images)
        }
    })
}

/// The customType of the session entry a send of the orchestrate prompt writes; its content is
/// `{"on": bool}`.
pub const ORCHESTRATE_ENTRY: &str = "orchestrate";

/// Whether the raw send `text` sets the orchestrate flag, given the `chat.orchestratePrompt` name:
/// `None` unless `text` is `/<name>` alone or `/<name>` followed by whitespace (the template parser's
/// rule), and `None` for an empty `name`, which names no template. Then `Some(false)` when the argument
/// after the command is exactly `off`, else `Some(true)`.
pub fn orchestrate_send(text: &str, name: &str) -> Option<bool> {
    if name.is_empty() {
        return None;
    }
    let command = format!("/{name}");
    let rest = text.trim().strip_prefix(command.as_str())?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim() != "off")
}

/// The `on` value of the newest `orchestrate` session entry in `entries` (root to leaf), or `None`
/// when the branch holds none.
pub fn orchestrate_flag(entries: &[SessionEntry]) -> Option<bool> {
    entries.iter().rev().find_map(|entry| {
        let SessionEntry::Unknown(unknown) = entry else {
            return None;
        };
        if unknown.kind != "custom" || unknown.rest.get("customType")?.as_str()? != ORCHESTRATE_ENTRY {
            return None;
        }
        let content: serde_json::Value =
            serde_json::from_str(unknown.rest.get("content")?.as_str()?).ok()?;
        content.get("on")?.as_bool()
    })
}

/// The text a queued steer or follow-up carries: `text` with its prompt template expanded, then its
/// `/skill:` or `/playbook:` command. A queued message cannot return an error, so an unreadable
/// skill file or an unknown playbook leaves its command as typed; that error surfaces only from
/// `send`. The daemon's pre-chat queue expands with its own generation, then hands the result to
/// the chat as it is, so the bytes the queue admits are the bytes the chat holds.
pub fn expand_steer<'a>(generation: &Generation, text: &'a str) -> Cow<'a, str> {
    let templated = templates::expand(text, &generation.templates);
    match skills::expand_command(
        &templated,
        &generation.skills,
        &generation.playbooks,
        generation.settings().skill_invocation.into(),
        &generation.setup.agent_dir,
        generation.setup.seed(),
        generation.settings().get::<FactorySettings>().enabled,
        generation.settings().get::<frank_settings::research::ResearchSettings>().online,
    ) {
        Ok(Cow::Owned(owned)) => Cow::Owned(owned),
        _ => templated,
    }
}

/// A user message holding `text`, built the way `Agent::prompt_text` builds its prompt.
pub(crate) fn user_text(text: &str) -> Message {
    Message::User(UserMessage {
        content: UserMessageContent::Text(text.to_owned()),
        timestamp: now_ms(),
    })
}

pub(super) fn user_images(text: &str, images: Vec<frank_types::ImageContent>) -> Message {
    if images.is_empty() {
        return user_text(text);
    }
    let mut content = vec![UserContent::Text(TextContent {
        text: text.to_owned(),
    })];
    content.extend(images.into_iter().map(UserContent::Image));
    Message::User(UserMessage {
        content: UserMessageContent::Blocks(content),
        timestamp: now_ms(),
    })
}

/// The index `direction` steps to from `current` in a list of `len` rows, wrapping. `len` is never
/// zero at the call sites. Each caller decides a `current` the list lacks, by its donor's rule.
fn step(current: usize, len: usize, direction: CycleDirection) -> usize {
    match direction {
        CycleDirection::Forward => (current + 1) % len,
        CycleDirection::Backward => (current + len - 1) % len,
    }
}

/// The clamp of `asked` to the row's levels, with the warning line a clamp prints. The line is
/// `None` when the row offers `asked` as it is, and on a row that offers only `off`: a non-reasoning
/// row's clamp is a fact about the row, and a default would repeat it on every launch.
pub(super) fn clamp_with_notice(
    asked: ThinkingLevel,
    supported: &[ThinkingLevel],
) -> (ThinkingLevel, Option<String>) {
    let used = clamp_level(asked, supported);
    let reasoning_row = supported != [ThinkingLevel::Off];
    let notice = (used != asked && reasoning_row).then(|| {
        format!(
            "frank: warning: {}",
            ThinkingLevel::clamp_notice(asked.name(), used, supported)
        )
    });
    (used, notice)
}

/// How the error of a turn that left a line out of the transcript starts.
pub const TRANSCRIPT_UNWRITTEN: &str = "the transcript was not written";

/// A line of a turn did not reach the transcript.
#[derive(Debug)]
pub struct Unsaved {
    reason: String,
    /// What `prompt` had produced when the turn that failed had already answered; empty otherwise.
    pub answered: Vec<Message>,
}

impl std::fmt::Display for Unsaved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{TRANSCRIPT_UNWRITTEN}: {}", self.reason)
    }
}

impl std::error::Error for Unsaved {}

fn unsaved(reason: impl Into<String>) -> anyhow::Error {
    Unsaved { reason: reason.into(), answered: Vec::new() }.into()
}

/// Sends `text` as one user message to the model `model_id` names, or, when `model_id` is `None`,
/// to the model the `chain` setting, the session, the settings and `assets/config/app.toml`
/// choose. `trust_override` is
/// `--approve` or `--no-approve`: it decides whether the project's `settings.toml`, `SYSTEM.md`
/// and `APPEND_SYSTEM.md` are read. The run is saved to the session `flags` choose. Returns the
/// messages the run produced: the prompt, then the model's reply and any tool traffic. Messages
/// already in the session are not returned. The run's built-in tools run in the process cwd: the
/// thirteen names `defaultTools` holds, less `ask` in print mode, less `web_search` when the
/// name list carries it and `webSearch.model` is empty, and `hub` when `msg.enabled` is off.
/// The MCP tools of the config's `direct` servers are offered too, and the servers stop when the
/// run ends, on success or error.
/// Each of `messages` is one turn, sent in order on the same session, which is built once.
/// `on_header` receives the session's header once, after it is built and before the first turn.
/// The second value is the failure of a compaction that ran after a turn, if one failed. A failed
/// turn ends the run and its error is returned. An [`Unsaved`] error carries the answer, when there is one.
#[allow(clippy::too_many_arguments)]
pub async fn prompt(
    model_id: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    messages: &[String],
    mut images: Vec<frank_types::ImageContent>,
    cancel: &CancellationToken,
    on_header: &mut dyn FnMut(&SessionHeader),
    on_event: &mut dyn FnMut(AgentEvent),
    spawner: Option<Rc<dyn frank_lanes::children::LaneSpawner>>,
) -> Result<(Vec<Message>, Option<CompactionFailed>)> {
    let chat = Chat::new(
        model_id,
        account,
        trust_override,
        flags,
        None,
        None,
        chat_theme::default_task_look()?,
    )
    .await?;
    if let Some(spawner) = spawner {
        chat.set_lane_spawner(spawner);
    }
    on_header(&chat.session_header());
    if let Some(line) = messages.iter().find_map(|text| chat.unknown_command(text)) {
        chat.close().await;
        bail!("{line}");
    }
    let mut produced = Vec::new();
    let mut failed = None;
    let mut sent = Ok(());
    for text in messages {
        if cancel.is_cancelled() {
            break;
        }
        let start = produced.len();
        // The first turn carries the run's images; `send_images` with none is `send`.
        let turn = chat
            .send_images(text, std::mem::take(&mut images), cancel, &mut |event: AgentEvent| {
                if let AgentEvent::AgentEnd { messages: ended } = &event {
                    produced.extend(ended.iter().cloned());
                }
                if let AgentEvent::FixedContextNote { note } = &event {
                    print_warnings(std::slice::from_ref(note));
                }
                on_event(event);
            })
            .await;
        match turn {
            Ok(next) => failed = next.or(failed),
            Err(mut error) => {
                if let Some(lost) = error.downcast_mut::<Unsaved>()
                    && matches!(produced[start..].last(), Some(Message::Assistant(reply))
                        if !matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted))
                {
                    lost.answered = std::mem::take(&mut produced);
                }
                sent = Err(error);
                break;
            }
        }
        // A provider error or abort is an Ok turn whose last assistant message says so; the run ends there.
        if let Some(Message::Assistant(reply)) = produced[start..].last() {
            let stop = match reply.stop_reason {
                StopReason::Error => "error",
                StopReason::Aborted => "aborted",
                _ => "",
            };
            if !stop.is_empty() {
                let detail = reply
                    .error_message
                    .as_deref()
                    .map(|message| format!(": {message}"))
                    .unwrap_or_default();
                sent = Err(anyhow!("the turn ended with stopReason {stop}{detail}"));
                break;
            }
        }
    }
    // The close runs the memory pass, so the warnings it raises print with this run's.
    chat.close().await;
    print_warnings(&chat.take_warnings());
    sent?;
    Ok((produced, failed))
}

/// What one `rebuild` hands its installer: the fresh route, if any, the definitions, the prompt
/// sections, the run's `fr://` device table the extension mounts join, and whether the prompt is a
/// fresh build (`false` when the stored prompt was reused).
type Rebuilt = (
    Option<Route>,
    Vec<frank_tool_api::api::ToolDefinition>,
    prompt::PromptSections,
    Rc<frank_tools::device::Devices>,
    Vec<frank_agent::agent::StreamRule>,
    bool,
);

/// What a rebuild of the same chat's agent may keep instead of reading again: the settings, theme
/// and prompt assets this process already loaded, and the generation built from them.
pub struct Reuse<'a> {
    pub setup: Arc<Setup>,
    pub shared: Arc<Shared>,
    /// The input stamp of `setup`, taken before `shared` was loaded from it.
    pub built_stamp: InputStamp,
    /// The MCP servers and their supervisor, which a switch keeps running instead of stopping one
    /// set and starting another.
    pub mcp: Option<&'a mut frank_mcp::mcp::McpServers>,
}

/// The seat `id` names, or `None` for a chat outside a lane. An id no seat has is an error naming it.
pub(super) fn named_seat<'g>(
    generation: &'g Generation,
    id: Option<&str>,
) -> Result<Option<&'g frank_loader::Seat>> {
    id.map(|id| {
        generation
            .seats
            .seats
            .iter()
            .find(|seat| seat.name == id)
            .with_context(|| format!("seat `{id}` is not defined"))
    })
    .transpose()
}

/// The run-start record the session's claim checks use (`ProcessGitView::run_start`: the land
/// line's tip, then the git common dir and the checked-out branch ref): the sidecar beside the session file when the first build
/// wrote one, else read from `cwd` and persisted for the next build. An empty sha line records
/// that the land line did not resolve at the run's start, so a later build does not start
/// refusing either. A failed write is a warning: the next build re-resolves
/// the land line, which can bring the #428 refusal of the lane's own landing back, so the run's
/// log names it.
pub(super) async fn session_landed_base(
    session_file: Option<std::path::PathBuf>,
    cwd: std::path::PathBuf,
    trunk: String,
    warnings: &mut Vec<String>,
) -> Option<String> {
    // The git check runs `git` and waits on it, so it runs on a blocking thread; the daemon's one
    // async thread keeps serving every client meanwhile.
    let (resolved, notes) = tokio::task::spawn_blocking(move || {
        let mut notes = Vec::new();
        let resolved = session_landed_base_blocking(session_file.as_deref(), &cwd, &trunk, &mut notes);
        (resolved, notes)
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
    warnings.extend(notes);
    resolved
}

fn session_landed_base_blocking(
    session_file: Option<&Path>,
    cwd: &Path,
    trunk: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    match session_file.and_then(frank_session::session::store::read_landed_base) {
        Some(text) => (!text.is_empty()).then_some(text),
        None => {
            let record = ProcessGitView::run_start(cwd, trunk);
            if let Some(file) = session_file
                && let Err(error) =
                    frank_session::session::store::write_landed_base(file, Some(&record))
            {
                warnings.push(format!(
                    "warning: the landed-base sidecar did not write: {error:#}"
                ));
            }
            (!record.is_empty()).then_some(record)
        }
    }
}

/// A run's tool definitions, its prompt sections, the job registry its tools share and the role kit
/// its seat selected. `fresh` is false when the prompt is the stored one.
pub(super) struct RunSurface {
    pub(super) definitions: Vec<frank_tool_api::api::ToolDefinition>,
    pub(super) jobs: Arc<frank_tools::jobs::Jobs>,
    pub(super) devices: Rc<frank_tools::device::Devices>,
    pub(super) prompt: prompt::PromptSections,
    pub(super) kit: Option<child::RoleKit>,
    pub(super) stream: Vec<frank_agent::agent::StreamRule>,
    pub(super) fresh: bool,
    pub(super) browser: Option<Arc<frank_browser::BrowserHost>>,
}

/// The report paths a lane's shell redirect may write under: its brief's `# Target` paths, when the lane's
/// built surface has neither `edit` nor `write`. `None` for a lane that has either tool, and for a run that is
/// not a lane. The spawner's tool ceiling does not decide it: a seat's own list cuts `edit` and `write` for a
/// reader role, and a spawn that names no tool flag has no ceiling.
/// Whether a session is a lane whose surface has neither `edit` nor `write`: its safety gate refuses
/// every write.
pub(super) fn lane_read_only(lane: bool, definitions: &[frank_tool_api::api::ToolDefinition]) -> bool {
    let writes = definitions.iter().any(|definition| {
        let definition = definition.tool.definition();
        definition.name == frank_tools::edit::NAME.as_str()
            || definition.name == frank_tools::write::NAME.as_str()
    });
    lane && !writes
}

/// The built-in tool names a run offers, in the order it offers them: a lane's seat list at its depth,
/// or the root's `overrides` selection, cut to the spawning run's ceiling. `task` leaves the list when
/// subagents are off, then the plan and vibe switches narrow it. `lane_surface` builds the request's
/// definitions from these names, and `frank prompt` lists the same names. It also records the ceiling
/// on `subagents`, which the `task` tool reads.
#[allow(clippy::too_many_arguments)]
pub fn offered_names(
    generation: &Generation,
    seat: Option<&frank_loader::Seat>,
    lane_depth: Option<u16>,
    overrides: &RunOverrides,
    subagents: &Subagents,
    subagents_on: bool,
    plan: bool,
    vibe: bool,
) -> Result<Vec<ToolName>> {
    let settings = &generation.setup.loaded.settings;
    let mut names = match (lane_depth, seat) {
        (Some(depth), Some(seat)) => task::child_tool_names(
            crate::tool_table::catalog(),
            seat,
            &resolve_tool_names(&settings.default_tools)?,
            &settings.get::<ToolsSettings>().reader_roles,
            depth,
            settings.get::<TaskSettings>().max_recursion_depth,
        ),
        (Some(depth), None) => resolve_tool_names(&settings.default_tools)?
            .into_iter()
            .filter(|name| {
                !(depth >= settings.get::<TaskSettings>().max_recursion_depth
                    && *name == frank_tools_lanes::tools::task::NAME)
            })
            .collect(),
        (None, _) => overrides.tool_names(&settings.default_tools)?,
    };
    // A child's list is cut to the spawning run's offered names. The same list is what its children inherit.
    let ceiling = overrides.tool_ceiling(&settings.default_tools)?;
    if let Some(ceiling) = &ceiling {
        names.retain(|name| ceiling.contains(name));
    }
    subagents.set_ceiling(ceiling);
    // The reference canSpawnAtDepth(0, 0) is false: a zero depth limit removes `task` from the root too.
    names.retain(|name| {
        !(*name == frank_tools_lanes::tools::task::NAME && (subagents.max_depth == 0 || !subagents_on))
    });
    let names = plan::offered(crate::write_scope::unmapped_fallback(names, settings, seat), plan);
    Ok(if vibe {
        let mut selected: Vec<_> = names
            .into_iter()
            .filter(|name| matches!(*name, frank_tools::read::NAME | frank_tools::todo::NAME))
            .collect();
        selected.extend([
            frank_tools_lanes::tools::vibe::SPAWN,
            frank_tools_lanes::tools::vibe::SEND,
            frank_tools_lanes::tools::vibe::WAIT,
            frank_tools_lanes::tools::vibe::KILL,
            frank_tools_lanes::tools::vibe::LIST,
        ]);
        selected
    } else {
        names
    })
}

/// The one build of a run's tool definitions and prompt. A lane gets its seat's tools at its depth,
/// its output schema, its role kit and its role block. The root gets `overrides`' tools with the
/// root's rules and no role block. `host` and `subagents` are the caller's wiring, and `jobs` is the
/// registry to share or `None` for a fresh one, and `jobs_journal` is the file a fresh registry is
/// journaled to. `plan`, `vibe` and `subagents_on` are the run's switches.
#[allow(clippy::too_many_arguments)]
pub(super) fn lane_surface(
    generation: &Generation,
    lane: Option<&LaneRun>,
    lane_brief: Option<&str>,
    overrides: &RunOverrides,
    row: &ModelRow,
    host: &ToolHost<SessionServices>,
    // The session header's `timestamp`, the source of the prompt's date.
    started: &str,
    subagents: &Rc<Subagents>,
    jobs: Option<&Arc<frank_tools::jobs::Jobs>>,
    last_assistant: &frank_tools_lanes::tools::yield_tool::LastAssistantText,
    landed_base: Option<String>,
    claim_repos: Vec<PathBuf>,
    root: &str,
    jobs_journal: Option<&Path>,
    plan: bool,
    vibe: bool,
    subagents_on: bool,
    frozen: Option<&SystemPromptEntry>,
    loaded_rules: &LoadedRules,
    warnings: &mut Vec<String>,
) -> Result<RunSurface> {
    let setup = &generation.setup;
    let settings = &setup.loaded.settings;
    let seat = named_seat(generation, lane.and_then(|lane| lane.seat.as_deref()))?;
    subagents.set_spawn_policy(seat);
    // The level this run delegates at: the root at `orchestrate`; a lane at its seat's level (its
    // `delegation` frontmatter, else `prompt.delegation`) capped at its parent's, so a lane never
    // sits above the agent that spawned it.
    let default_level = settings.get::<PromptSettings>().default_level();
    let level = match lane {
        None => frank_types::Delegation::Orchestrate,
        Some(lane) => {
            let own = seat.map_or(default_level, |seat| task::seat_delegation(seat, default_level));
            task::capped_delegation(own, lane.delegation_cap)
        }
    };
    subagents.set_delegation(level);
    // The mode this run runs under, which its `task` children inherit: the `--approval-mode` override,
    // else `tools.approvalMode`.
    let approval_mode = overrides
        .approval_mode
        .unwrap_or(settings.get::<ToolsSettings>().approval_mode);
    subagents.set_approval_mode(approval_mode);
    let names = offered_names(
        generation,
        seat,
        lane.map(|lane| lane.depth),
        overrides,
        subagents,
        subagents_on,
        plan,
        vibe,
    )?;
    let kit = seat.map(|seat| child::RoleKit::of(seat, generation, loaded_rules, warnings));
    // The root seat's skills, computed once for its catalog, listed names and prompt.
    let root_skills = seat.is_none().then(|| root_skills(generation, warnings));
    warnings.extend_from_slice(&loaded_rules.warnings);
    let root_rules = loaded_rules.rules.as_slice();
    // The same rules the prompt above was built from: the seat's selection, or every rule for the root.
    let interrupt = stream_rule_interrupt(&setup.agent_dir)?;
    let stream = stream_rules(kit.as_ref().map_or(root_rules, |kit| &kit.rules), &interrupt);
    let output = seat
        .and_then(|seat| {
            seat.output.as_ref().map(|schema| {
                frank_tools_lanes::tools::yield_tool::OutputSchema::parse(schema)
                    .map_err(|reason| anyhow::anyhow!("seat `{}`: output: {reason}", seat.name))
            })
        })
        .transpose()?;
    // The seat's required result openers, from `task.resultOpeners`. Empty for a seat that
    // declares none, so its `yield` accepts any report.
    let result_openers: Vec<String> = seat
        .and_then(|seat| {
            settings
                .get::<TaskSettings>()
                .result_openers
                .get(&seat.name)
                .cloned()
        })
        .unwrap_or_default();
    let depth = lane.map_or(0, |lane| lane.depth);
    if lane.is_some() {
        // What the session already sent stays sent: changing a lane's tools list mid-session
        // rewrites the prompt cache and voids signed thinking.
        let stored = host
            .services
            .session
            .as_ref()
            .and_then(|session| session.borrow().frozen_prompt());
        let sent = stored
            .iter()
            .flat_map(|entry| &entry.tools)
            .filter_map(|tool| tool.get("name")?.as_str().map(str::to_owned))
            .collect();
        host.services.devices.set_lane(sent);
    }
    // The user's protected paths, kept in every mode, and whether an approval may leave the box: the
    // `project` and `always-ask` modes, which hold an outside write for a yes; `setup` releases the sandbox
    // for those only while the box is on.
    let kept = chat_hooks::memo_deny_policy(generation, settings, &setup.cwd, &setup.agent_dir)?
        .user_protected();
    let project = matches!(
        approval_mode,
        frank_types::ApprovalMode::Project | frank_types::ApprovalMode::AlwaysAsk
    );
    let (definitions, jobs) = setup.definitions(
        &names,
        host,
        Some(Rc::clone(subagents)),
        depth,
        jobs,
        output.as_ref(),
        last_assistant,
        landed_base,
        claim_repos,
        &result_openers,
        root,
        jobs_journal,
        {
            let mut gate =
                crate::write_scope::write_gate(
                    setup,
                    seat,
                    lane.map(|lane| lane.can_write),
                    lane.is_some_and(|lane| lane.result_check),
                    lane_brief,
                    lane.and_then(|lane| lane.lane_id.as_deref()),
                    lane.and_then(|lane| lane.lane_folder.as_deref()),
                )?;
            gate.gate_handoff = lane.map_or(false, |lane| lane.gate_handoff);
            gate.start_head = lane.and_then(|lane| lane.start_head.clone());
            gate.kept = kept;
            gate.project = project;
            gate
        },
        Some(&generation.catalog),
        match (&kit, &root_skills) {
            (Some(kit), _) => Some(Arc::from(kit.skills.catalog.as_slice())),
            (None, Some(root_skills)) => Some(Arc::from(root_skills.catalog.as_slice())),
            (None, None) => None,
        },
        Arc::from(root_rules),
    )?;
    // A stored prompt is reused only under the context it was built in; any other build reads the
    // instruction files again.
    let roots = prompt_roots(setup);
    let root_skill_names: Vec<&str> = root_skills
        .as_ref()
        .map(|root_skills| {
            root_skills
                .listed
                .iter()
                .map(|skill| skill.name.as_str())
                .collect()
        })
        .unwrap_or_default();
    let profile = setup.selected_profile().name;
    let key = |slot| {
        prompt_key(
            &roots,
            overrides,
            slot,
            row,
            plan,
            vibe,
            subagents_on,
            &root_skill_names,
            &format!("{:?}", setup.loaded.settings.get::<frank_settings::tools::ToolsSettings>()),
        )
    };
    let (frozen, dropped) = match frozen.map(|entry| (entry, key(profile_slot(&profile)))) {
        // Earlier builds stored a reopened default chat's prompt under the name `default`.
        Some((entry, current))
            if entry.context_key != current
                && !(profile == DEFAULT_PROFILE
                    && entry.context_key == key(Some(DEFAULT_PROFILE))) =>
        {
            (None, Some((entry, current)))
        }
        _ => (frozen, None),
    };
    let fresh = frozen.is_none();
    let prompt = match frozen {
        Some(entry) => prompt::PromptSections(vec![frank_loader::prompt::Section {
            name: "frozen",
            text: prompt::from_tokens(&entry.text, &roots),
        }]),
        None => {
            let doc_pages = setup.doc_pages(seat.and_then(|s| s.spec.prompt_docs.as_deref()), warnings);
            let factory = settings.get::<FactorySettings>().enabled;
            let role = seat.zip(kit.as_ref()).map(|(seat, kit)| {
                child::role_text(seat, lane.and_then(|lane| lane.context.as_deref()), kit, warnings, factory)
            });
            let prompt = match &kit {
                Some(kit) => build_prompt(
                    setup,
                    &definitions,
                    &kit.skills.listed,
                    &kit.context_files,
                    &kit.rules,
                    role,
                    overrides,
                    doc_pages.as_deref(),
                    seat,
                    level != frank_types::Delegation::Off,
                    Some(started),
                ),
                None => build_prompt(
                    setup,
                    &definitions,
                    root_skills
                        .as_ref()
                        .map_or(&[], |root_skills| &root_skills.listed),
                    &loaded_rules.context,
                    root_rules,
                    None::<prompt::RoleText<'static>>,
                    overrides,
                    doc_pages.as_deref(),
                    None,
                    true,
                    Some(started),
                ),
            }?;
            mode_sections(setup, settings, prompt, plan, vibe, depth)?
        }
    };
    if let Some((entry, key)) = dropped {
        // The key is one hash, so the blocks that differ say which part of it moved.
        let changed = prompt_rewrite(&entry.blocks, &prompt.blocks());
        let lane = host
            .services
            .session
            .as_ref()
            .and_then(|session| session.borrow().header().lane.clone());
        eprintln!(
            "frank: {}: stored system prompt dropped: context key {} is now {key}; working directory {}; {}",
            lane.map_or_else(|| "session".to_owned(), |lane| format!("lane {lane}")),
            entry.context_key,
            roots.cwd,
            if changed.is_empty() {
                "no prompt block changed".to_owned()
            } else {
                format!("changed: {}", changed.join(", "))
            },
        );
    }
    Ok(RunSurface {
        definitions,
        jobs,
        devices: Rc::clone(&host.services.devices),
        prompt,
        kit,
        stream,
        fresh,
        browser: host.handles.get::<frank_browser::BrowserHost>(),
    })
}

/// The tool definitions a stored prompt offered, as the request sends them.
pub(super) fn stored_tools(entry: &SystemPromptEntry) -> Result<Vec<frank_types::Tool>> {
    entry
        .tools
        .iter()
        .map(|tool| Ok(serde_json::from_value(tool.clone())?))
        .collect()
}

/// The machine paths a stored prompt names by token: the checkout, the agent directory and the home.
fn prompt_roots(setup: &Setup) -> prompt::PromptRoots {
    prompt::PromptRoots {
        cwd: setup.cwd.display().to_string(),
        agent_dir: setup.agent_dir.display().to_string(),
        home: env::home_dir()
            .map(|home| home.display().to_string())
            .unwrap_or_default(),
    }
}

/// The profile as `prompt_key` holds it: the one the chat runs, however it was picked. A reload names
/// the recorded profile even when the user named none, so the launch flag would not do. The default
/// profile is `None`, as prompts stored with no profile named already are.
fn profile_slot(profile: &str) -> Option<&str> {
    (profile != DEFAULT_PROFILE).then_some(profile)
}

/// The key a stored prompt is valid under: the roots, then the run's overrides that shape the prompt,
/// the stored tool list or the skills, the profile, then the plan, vibe and subagent switches, which
/// change both the prompt and the tools it lists. The slot order is fixed: the values come in the order
/// of the format string below.
fn prompt_key(
    roots: &prompt::PromptRoots,
    overrides: &RunOverrides,
    profile: Option<&str>,
    row: &ModelRow,
    plan: bool,
    vibe: bool,
    subagents: bool,
    root_skills: &[&str],
    tools: &str,
) -> String {
    let model = format!("{}/{}", row.model.provider, row.model.id);
    prompt::context_key(
        roots,
        &format!(
            "{}\0{}\0{:?}\0{:?}\0{:?}\0{:?}\0{}\0{}\0{}\0{}\0{}\0{:?}\0{model}\0{plan}\0{vibe}\0{subagents}\0{}\0{tools}",
            overrides.no_context_files,
            overrides.append_system_prompt.join("\0"),
            overrides.system_prompt,
            overrides.tools,
            overrides.exclude_tools,
            overrides.allow,
            overrides.no_skills,
            overrides.no_prompt_templates,
            overrides.no_mcp,
            overrides.offline,
            overrides.no_extensions,
            profile,
            root_skills.join("\0"),
            tools = tools,
        ),
    )
}

/// The custom type of an instruction update message, which the transcript and `/resume` read back.
pub(super) const INSTRUCTION_UPDATE: &str = "instruction-update";

/// What the model was last told of the instructions: the prompt blocks it holds, by name and sha, and the
/// `project_context` text it was last shown, which a settle keeps. It is kept apart from the front the chat
/// sent, which stays as the provider's cached prefix, so a change reaches the model once.
#[derive(Clone)]
pub(super) struct Delivered {
    pub(super) blocks: Vec<PromptBlockRecord>,
    pub(super) project: Option<String>,
}

impl Delivered {
    /// What a prompt tells the model: its blocks, and the `project_context` text it carries.
    pub(super) fn of(prompt: &prompt::PromptSections) -> Self {
        Self {
            blocks: prompt.blocks(),
            project: prompt_build::project_text(prompt),
        }
    }

    /// What a resumed chat's model was told: the stored front's blocks, advanced by each instruction update the
    /// transcript holds that was delivered against this front. An update names its front by id, so one sent
    /// before a later front was stored is not replayed. With no stored front, what the prompt carries.
    pub(super) fn resumed(front: Option<&SystemPromptEntry>, prompt: &prompt::PromptSections, messages: &[Message]) -> Self {
        let Some(front) = front else {
            return Self::of(prompt);
        };
        let mut delivered = Self {
            blocks: front.blocks.clone(),
            project: prompt_build::project_text(prompt),
        };
        delivered.advance(front, messages);
        delivered
    }

    /// Advances the baseline by each instruction update in `messages` that was delivered against `front`.
    fn advance(&mut self, front: &SystemPromptEntry, messages: &[Message]) {
        let delivered = self;
        for message in messages {
            let Message::Custom(custom) = message else {
                continue;
            };
            let Some(details) = custom.details.as_ref() else {
                continue;
            };
            if custom.custom_type != INSTRUCTION_UPDATE || details.get("front").and_then(Value::as_str) != Some(front.id.as_str()) {
                continue;
            }
            if let Some(blocks) = details
                .get("blocks")
                .and_then(|blocks| serde_json::from_value::<Vec<PromptBlockRecord>>(blocks.clone()).ok())
            {
                delivered.blocks = blocks;
            }
            if let Some(project) = details.get("project") {
                delivered.project = project.as_str().map(str::to_owned);
            }
        }
    }

    /// After a compaction the model holds the stored front plus only the instruction updates the window still
    /// carries. The baseline becomes exactly that, so a block whose update was cut is sent again, and a block
    /// whose update survived is not repeated.
    pub(super) fn reseed(&mut self, front: &SystemPromptEntry, messages: &[Message]) {
        self.blocks = front.blocks.clone();
        self.advance(front, messages);
    }
}

/// One instruction update a delivery sends: its text, the blocks the model holds once it is sent, and the
/// `project_context` text it leaves (`Some(None)` when the block is removed), `None` for any other block.
struct Update {
    text: String,
    told: Vec<PromptBlockRecord>,
    project: Option<Option<String>>,
}

/// What `install_surface` did with a surface: it replaced the front and its tools, kept them and sent the
/// changes, or kept them with the changes held until the transcript closes its last tool call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Installed {
    Replaced,
    Kept,
    Held,
}

/// Whether the transcript ends in an assistant message that calls a tool: the call's result is still to come.
fn results_owed(messages: &[Message]) -> bool {
    let Some((index, calls)) = messages.iter().enumerate().rev().find_map(|(index, message)| match message {
        Message::Assistant(message) => Some((
            index,
            message
                .content
                .iter()
                .filter_map(|part| match part {
                    AssistantContent::ToolCall(call) => Some(call.id.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        _ => None,
    }) else {
        return false;
    };
    let answered: Vec<&str> = messages[index + 1..]
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    calls.iter().any(|id| !answered.contains(id))
}

/// Whether two tool lists hold the same definitions, in any order.
fn same_tools(mut now: Vec<frank_types::Tool>, mut held: Vec<frank_types::Tool>) -> bool {
    now.sort_by(|a, b| a.name.cmp(&b.name));
    held.sort_by(|a, b| a.name.cmp(&b.name));
    now == held
}

/// The devices a surface mounts, by name and summary: the lines the `fr://` catalog lists.
fn mounts(devices: &frank_tools::device::Devices) -> Vec<(String, String)> {
    devices
        .names()
        .into_iter()
        .filter_map(|name| {
            let summary = devices.get(&name)?.summary().to_owned();
            Some((name, summary))
        })
        .collect()
}

/// What a reload's prompt rewrites, named for the report: the blocks new, changed or removed since
/// the `stored` blocks, then the bytes the next call writes again. Those are the bytes of the `now`
/// blocks from the first position where the two lists differ by name and sha to the end of `now`.
/// A removed block is named but writes no bytes. Empty when no block changed.
fn prompt_rewrite(stored: &[PromptBlockRecord], now: &[PromptBlockRecord]) -> Vec<String> {
    let changed = now.iter().filter(|block| {
        stored
            .iter()
            .find(|old| old.name == block.name)
            .is_none_or(|old| old.sha != block.sha)
    });
    let removed = stored
        .iter()
        .filter(|old| now.iter().all(|block| block.name != old.name));
    let names: Vec<&str> = changed
        .map(|block| block.name.as_str())
        .chain(removed.map(|old| old.name.as_str()))
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    let first = (0..stored.len().min(now.len()))
        .find(|&i| stored[i].name != now[i].name || stored[i].sha != now[i].sha)
        .unwrap_or(stored.len().min(now.len()));
    let rewritten: u64 = now[first..].iter().map(|block| block.bytes).sum();
    let mut lines: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    lines.push(format!("the next call re-writes {rewritten} bytes of the prompt"));
    lines
}

/// The call sink the metrics install. It hands each call to the call index's writer thread, which
/// owns the connection and writes the call. The sink never waits on the disk and never reports a
/// failed write: the writer logs it, and the call is already in the session journal. The sink never
/// rebuilds, moves or replaces the index; the next catch-up indexes the call. The writer waits
/// `index::WRITER_BUSY_TIMEOUT_MS` for a lock, so `_busy_timeout_ms` is not used here. The writer
/// logs a write slower than `slow_index_call_ms`, retries included, with its session.
pub(crate) fn index_call_sink(
    path: PathBuf,
    _busy_timeout_ms: u64,
    slow_index_call_ms: u64,
) -> frank_session::session::store::CallSink {
    let sender = frank_archive::index::writer(&path);
    // The sink runs on the caller's thread. The channel is unbounded and the job is owned, so the
    // send cannot block; a send that fails means the writer has gone, and the call is in the journal.
    Box::new(move |session_id, lane, role, entry| {
        let _ = sender.send(frank_archive::index::Job::Call {
            session_id: session_id.to_owned(),
            lane: lane.map(str::to_owned),
            role: role.map(str::to_owned), machine: None,
            entry: Box::new(entry.clone()),
            slow_index_call_ms,
        });
        Ok(())
    })
}

/// Builds the agent for one run: the model `model_id` names, else the model the session recorded,
/// else the model the settings and `assets/config/app.toml` choose. It has the tools the settings
/// name (`ask` only when `ask` is `Some`) and the system prompt built from the settings and context
/// files. `trust_override` decides whether the project's `settings.toml`, `SYSTEM.md` and
/// `APPEND_SYSTEM.md` are read. The session the flags choose is opened after that decision. Its
/// messages are replayed into the agent, and its committed todo list seeds the todo tool.
/// The chat comes back with the catalog row it was built for, the session it saves to, and the
/// level it runs at. A resumed session keeps the level it saved; a new one, or one that saved none,
/// takes the settings level and saves it as a `thinking_level_change`. The compaction settings,
/// limits and cache options come back too, for `set_model` to rebuild the stream from. The skills
/// the run lists come back too, and `Chat` expands `/skill:` commands with them.
/// The trust choice and the session directory come back too, for `new_session` and
/// `switch_session`, which rebuild the chat the same way.
/// The prompt templates come back after the skills, and `Chat` expands `/name args` commands with
/// them.
/// It also connects the MCP servers the config enables and declares the tools of its `direct`
/// ones after the built-ins. The servers come back with the chat, and `Chat` stops them.
/// A `--model` the run names wins over the `chain` setting. Otherwise the chain's first step is
/// the row the run starts on.
/// `reuse` names what a rebuild of the same chat may keep, and the profile the opened session
/// records decides whether the load it names is kept.
/// The arguments are the separate inputs of one run, and a struct for them would only move the
/// list; the same precedent as `Setup::definitions`.
#[allow(clippy::too_many_arguments)]
async fn build_agent(
    cwd: Option<&Path>,
    model_id: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    ask: Option<AskSender>,
    approvals: Option<ApprovalSender>,
    task_look: TaskLook,
    reason: SessionStartReason,
    lanes: LaneSlot,
    lane: Option<LaneSpec<'_>>,
    mut reuse: Option<Reuse<'_>>,
    jobs: Option<&Arc<frank_tools::jobs::Jobs>>,
    children: Option<Arc<frank_lanes::children::ChildRegistry>>, replaces_lane: bool,
    install: bool,
) -> Result<Chat> {
    let call = build::Call { cwd, model_id, account, trust_override, flags, ask, approvals, task_look, reason, lanes, lane, jobs, children, replaces_lane, install };
    let mut launch = build::launch(&call, &reuse).await?;
    // Held until the chat is built, then by the chat until its first turn.
    let fork_copy = launch.fork_copy.take();
    let route = build::route_choice(launch, &call)?;
    let tools = build::tool_surface(route, &call, &mut reuse).await?;
    let wiring = build::wiring(tools, &call)?;
    let mut chat = build::assemble(wiring, call).await?;
    // `agent_for` has no session, so its stream is replaced by one that writes the route's events.
    let row = chat.row.borrow().clone();
    chat.point_stream(&row)?;
    chat.fork_copy = fork_copy;
    Ok(chat)
}

/// The registry's tools granted to `grants`, with a warning for each name no live extension
/// offers.
/// The command hooks the Claude plugins in `generation` declare, in plugin then file order.
pub(super) fn plugin_hooks(generation: &Generation) -> Vec<frank_loader::plugins::PluginHook> {
    generation
        .plugins
        .iter()
        .flat_map(|plugin| plugin.hooks.iter().cloned())
        .collect()
}

/// A `frank/tools/call` request the host is answering. The extension's `notifications/cancelled`
/// for its request id trips `cancel`.
struct Served {
    seq: u64,
    ext: Arc<str>,
    id: Value,
    cancel: CancellationToken,
}

/// Trips the token of each request in `served` that `notice` cancels: the same extension and
/// request id.
fn cancel_served(served: &RefCell<Vec<Served>>, notice: &ServerRequest) {
    for entry in served.borrow().iter() {
        if *entry.ext == *notice.ext && entry.id == notice.id {
            entry.cancel.cancel();
        }
    }
}

/// The pump lent to one `while_serving` call. Dropping it hands the pump back to the chat.
struct Lent<'a> {
    slot: &'a RefCell<Option<UnboundedReceiver<Pump>>>,
    pump: Option<UnboundedReceiver<Pump>>,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        *self.slot.borrow_mut() = self.pump.take();
    }
}

fn rpc(code: i64, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
    }
}

/// The provider settings one reply streams with, read from the settings a run loaded.
pub(super) fn stream_options(
    settings: &frank_settings::Settings,
    fast_mode: bool,
    seat_cache_retention: Option<frank_types::CacheRetention>,
) -> StreamOptions {
    crate::relay::install_provider(settings);
    StreamOptions {
        json_object: false,
        fast_mode,
        cache: CacheOptions {
            retention: seat_cache_retention.or(settings.cache_retention),
            message_window: settings.cache_message_window,
        },
        idle: settings.idle_timeout(),
        stream_event_max_bytes: settings.http_stream_event_max_bytes,
        thinking: {
            let budgets = settings.get::<frank_settings::providers::ThinkingBudgets>();
            ThinkingBudgets {
                minimal: budgets.minimal,
                low: budgets.low,
                medium: budgets.medium,
                high: budgets.high,
                progress_updates: settings.thinking_progress_updates,
            }
        },
    }
}
/// Clears a chat's lane id when it drops, so a turn that returns early on an error or a cancel leaves
/// the chat with none. Made by `Chat::lane_id_scope`.
pub struct LaneIdScope(Rc<RefCell<Option<Arc<str>>>>);

impl Drop for LaneIdScope {
    fn drop(&mut self) {
        *self.0.borrow_mut() = None;
    }
}

/// The agent for one run over `definitions` and the MCP tools `direct`: the model the route's
/// current step names, the system prompt `system`, and the settings' cache, queue and
/// tool-execution options. Its arguments are the separate inputs of one run, and a struct for them
/// would only move the list.
#[allow(clippy::too_many_arguments)]
pub(super) fn agent_for(
    setup: &Setup,
    route: &Rc<RefCell<Route>>,
    chain: &Rc<RefCell<Option<String>>>,
    notices: &Rc<RefCell<Vec<String>>>,
    thinking: ThinkingLevel,
    system: String,
    definitions: Vec<frank_tool_api::api::ToolDefinition>,
    direct: Vec<Box<dyn AgentTool>>,
    background: Option<BackgroundJobs>,
    hooks: Hooks,
    todo_start: crate::todo_start::Mounted,
    reminder: crate::todo_reminder::Mounted,
    budget: Budget,
    stream: Vec<frank_agent::agent::StreamRule>,
    fast_mode: bool,
    inflight: Rc<RefCell<Option<Arc<frank_types::inflight::InflightMeter>>>>,
    lane_id: Rc<RefCell<Option<Arc<str>>>>,
    step_models: Rc<RefCell<Option<(String, String)>>>,
    lane: bool,
    seat_cache_retention: Option<frank_types::CacheRetention>,
) -> Result<Agent> {
    let settings = &setup.loaded.settings;
    let masking = crate::secrets::for_session(
        settings.get::<SecretsSettings>(),
        &setup.agent_dir,
        &setup.cwd,
    )?;
    let policy = tool_policy(settings)?;
    let model = {
        let route = route.borrow();
        let (row, _) = route.current();
        ModelRef {
            api: row.model.api.clone(),
            provider: row.model.provider.clone(),
            id: row.model.id.clone(),
        }
    };
    let loop_guard = {
        let route = route.borrow();
        let (row, _) = route.current();
        loop_guard_for(settings.get::<frank_settings::loop_settings::LoopSettings>(), row)
    };
    let mut tools: Vec<Box<dyn AgentTool>> = definitions
        .into_iter()
        .map(|definition| definition.tool)
        .collect();
    tools.extend(direct);
    let (hooks, background) = todo_start.wire(hooks, background);
    let hooks = hooks::merge(
        hooks,
        Hooks {
            call: Arc::from([Arc::new(RecordChanges) as Arc<dyn CallHooks>]),
            ..Hooks::default()
        },
    );
    let agent = Agent::new(
        Box::new(RouteStream {
            route: route.clone(),
            options: stream_options(settings, fast_mode, seat_cache_retention),
            chain: chain.clone(),
            warnings: notices.clone(),
            inflight,
            lane_id,
            step_models,
            spend: Rc::new(SpendGate::of(setup, lane)?),
            journal: None,
            off_refusal: Rc::default(),
            max_wait: std::time::Duration::from_millis(
                settings.get::<RetrySettings>().max_agent_delay_ms,
            ),
        }),
        AgentOptions {
            model,
            system_prompt: Some(system),
            tools,
            tool_policy: policy,
            tool_alias: Some(crate::tool_table::alias),
            steering_mode: settings.steering_mode.into(),
            follow_up_mode: settings.follow_up_mode.into(),
            thinking_level: thinking,
            background_jobs: background,
            hooks,
            budget,
            retry: settings.get::<RetrySettings>().policy(),
            loop_guard,
            continuation_prompt: CONTINUATION_TURN.trim_end().to_owned(),
            aborted: setup.app.text_table.common.aborted.clone(),
            secrets: masking,
            stream_rules: stream,
            hold_tick: hold_tick(settings),
        },
    );
    todo_start.watch(&agent);
    reminder.watch(&agent);
    agent.set_persisted(Some(Rc::new(|| {
        let written: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> =
            Box::pin(async {
                frank_session::session::store::transcript_written().await;
            });
        written
    })));
    Ok(agent)
}

/// The process's shared input-stamp cache at `daemon.generationStampTtlMs`, the one the panel and the
/// lanes resolver read.
fn shared_stamps(settings: &frank_settings::Settings) -> Arc<StampCache> {
    let ttl = settings.get::<DaemonSettings>().generation_stamp_ttl_ms;
    StampCache::shared(Duration::from_millis(ttl))
}

/// The cadence a lane's Retry-After hold is announced at: a third of `lanes.stallSecs`, so a lane
/// waiting one out is never silent for a whole stall window. `None` when stall detection is
/// off.
fn hold_tick(settings: &frank_settings::Settings) -> Option<std::time::Duration> {
    let stall = settings.get::<frank_settings::lanes::LanesSettings>().stall_secs;
    (stall > 0).then(|| std::time::Duration::from_secs(stall) / 3)
}

const STREAM_RULE_INTERRUPT: &str = include_str!("../../assets/prompts/stream_rule_interrupt.md");
/// The file name of a stream rule's reminder under the agent folder's `texts/`, which replaces the
/// built-in text.
const STREAM_RULE_INTERRUPT_FILE: &str = "stream_rule_interrupt.md";

/// The reminder a stream rule's interrupt is built from: `<agentDir>/texts/stream_rule_interrupt.md` when the
/// agent folder has it, else the built-in text. It is read directly, not through `PromptTexts`, because
/// `PromptTexts::load` requires every `Text` to have a file in the shipped seed's `texts/`.
fn stream_rule_interrupt(agent_dir: &Path) -> Result<Cow<'static, str>> {
    let path = agent_dir
        .join(frank_loader::seed::TEXTS_DIR)
        .join(STREAM_RULE_INTERRUPT_FILE);
    if !path.is_file() {
        return Ok(Cow::Borrowed(STREAM_RULE_INTERRUPT));
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("prompt text {}", path.display()))?;
    Ok(Cow::Owned(text))
}

/// The model `row` names, as the agent's requests name it.
fn row_model_ref(row: &ModelRow) -> ModelRef {
    ModelRef {
        api: row.model.api.clone(),
        provider: row.model.provider.clone(),
        id: row.model.id.clone(),
    }
}

/// The stream loop guard `row` runs: the `loop.guard*` thresholds with the row's own level, which
/// is `off` on a Claude row and `exact` on every other row unless the row says otherwise.
pub(super) fn loop_guard_for(
    limits: &frank_settings::loop_settings::LoopSettings,
    row: &ModelRow,
) -> LoopGuardConfig {
    limits.guard(row.loop_guard, &row.model.api, &row.model.provider)
}

/// The rules whose `condition` regexes interrupt a reply as it streams (the reference's TTSR, text scope) or
/// whose `toolRun` interrupts a run of tool calls, from `rules`: the same selected set the run's prompt
/// was built from, so a lane watches the always-apply rules and the rules its role names, and the root
/// watches all. A rule with neither a condition nor a toolRun is prompt text only. A condition that is
/// not a valid regex is skipped and named on stderr, so one bad rule never silences the others. A rule
/// with `noToolCallBefore` carries that flag to the loop, which skips the rule once the turn has made a
/// tool call. Conditions are validated here and compiled on first use through `safety_gate::shared_regex`,
/// which shares them across lanes, and only once the streamed text is at least the pattern's minimum
/// match length. `interrupt` is the reminder text each rule's interrupt is built from, see
/// `stream_rule_interrupt`.
pub(crate) fn stream_rules(
    rules: &[rules::RuleFile],
    interrupt: &str,
) -> Vec<frank_agent::agent::StreamRule> {
    rules
        .iter()
        .filter(|rule| !rule.condition.is_empty() || rule.tool_run.is_some())
        .filter_map(|rule| {
            let reach = if rule.scope.iter().any(|scope| scope == "opening") {
                frank_agent::agent::StreamReach::Opening
            } else {
                frank_agent::agent::StreamReach::Text
            };
            let conditions: Vec<frank_agent::agent::StreamCondition> = rule
                .condition
                .iter()
                .filter_map(|pattern| match frank_agent::agent::StreamCondition::new(pattern) {
                    Ok(condition) => Some(condition),
                    Err(error) => {
                        eprintln!("frank: rule {}: condition skipped: {error}", rule.name);
                        None
                    }
                })
                .collect();
            let tool_run = rule
                .tool_run
                .as_ref()
                .map(|run| frank_agent::agent_loop::ToolRun {
                    tools: run.tools.clone(),
                    without: run.without.clone(),
                    limit: run.limit,
                });
            if conditions.is_empty() && tool_run.is_none() {
                return None;
            }
            Some(frank_agent::agent::StreamRule {
                reminder: interrupt
                    .trim_end()
                    .replace("{name}", &rule.name)
                    .replace("{path}", &rule.source.display().to_string())
                    .replace("{content}", rule.body.trim()),
                name: rule.name.clone(),
                conditions,
                reach,
                no_tool_call_before: rule.no_tool_call_before,
                tool_run,
            })
        })
        .collect()
}

/// Whether the row takes image input, which is what lets `read` attach an image block instead
/// of answering with the note alone.
pub fn row_images(row: &ModelRow) -> bool {
    row.model.input.contains(&InputModality::Image)
}

/// Whether a root chat is standing, so its todo list is the shared root list: its session name is
/// listed in `todo.standingChats`. A root `frank roots` registers keeps its own list by its session.
fn standing_chat(setup: &Setup, session: &SessionManager) -> bool {
    let name = session.session_name();
    name.as_deref().is_some_and(|name| {
        setup.loaded.settings.get::<frank_settings::todo::TodoSettings>().standing_chats.iter().any(|standing| standing == name)
    })
}

/// Whether `frank roots` registers a root for this session: one whose session id is `session_id` or
/// whose label is `name`. The registry is `<daemon dir>/<daemon.rootsFile>`, read as `frank roots`
/// reads it (`roots_cmd::roots_path`); a missing or unparsable registry registers none.
fn registered_root(setup: &Setup, session_id: &str, name: Option<&str>) -> bool {
    let daemon = setup.global_only.settings.get::<frank_settings::daemon::DaemonSettings>();
    let Ok(paths) = frank_rpc::daemon::DaemonPaths::resolve(&daemon.dir, &setup.agent_dir) else { return false };
    let Ok(registry) = frank_config::roots::RootRegistry::load(&paths.dir().join(&daemon.roots_file)) else { return false };
    registry.specs().iter().any(|spec| spec.session_id.as_deref() == Some(session_id) || name == Some(spec.label.as_str()))
}

/// What the first build and every rebuild of a chat hand the root tool host, so the two cannot
/// differ in what the host carries.
pub(super) struct SessionHost<'a> {
    /// The run's launch shape: `no_session` and `print` decide whether its todo list may touch
    /// the workspace store (see `SessionHost::build`).
    pub(super) no_session: bool,
    /// The run's launch shape: `no_session` and `print` decide whether its todo list may touch
    /// the workspace store (see `SessionHost::build`).
    pub(super) print: bool,
    pub(super) session: &'a Rc<RefCell<SessionManager>>,
    pub(super) branch: &'a frank_tool_api::api::BranchMark,
    pub(super) todo: &'a frank_session::session::todo::TodoList,
    pub(super) ask: Option<&'a AskSender>,
    pub(super) answers: &'a Arc<frank_tools_lanes::answers::AnswerInbox>,
    pub(super) filter: &'a Arc<frank_tool_api::dispatch::ToolFilter>,
    pub(super) read_scope: &'a Arc<frank_tool_api::api::ReadScope>,
    pub(super) session_dir: &'a Path,
    pub(super) sessions_root: &'a Path,
    pub(super) lane_msg: Option<&'a frank_tools_lanes::msg::Mount>,
    pub(super) shell: Option<&'a Rc<frank_tools::bash::ShellPolicy>>,
    pub(super) conflicts: &'a Arc<frank_tools::conflict::Conflicts>,
    pub(super) board: &'a frank_lanes::board::Mount,
    pub(super) write_limit: &'a frank_sandbox::WriteLimit,
    pub(super) released: &'a frank_sandbox::Released,
}

impl SessionHost<'_> {
    pub(super) fn build(self, setup: &Setup, row: &ModelRow) -> Result<ToolHost<SessionServices>> {
        // A host with a live mount carries it and opens no hub for its own cwd. Without one, a
        // print run mounts under its session-scoped id, never the root name, and any other
        // run carries the root mount.
        let msg = match self.lane_msg {
            Some(live) => Some(live.clone()),
            None => {
                let session = self.session.borrow();
                mount(setup, self.print.then(|| session.header().id.as_str()))?
            }
        };
        let base = base_prompt_host_as(setup, row, msg)?;
        let root_store;
        {
            let session = self.session.borrow();
            // A lane never mounts the root store. A print run or a `--no-session` run is
            // ephemeral: it resumes only its own branch (and sidecar, for a real session),
            // never the shared stores, so a probe neither inherits nor overwrites them.
            // An ordinary root chat owns its list by its session; only a standing one shares the root store.
            let shared = !(self.todo.is_lane() || self.no_session || self.print) && standing_chat(setup, &session);
            root_store = shared.then(|| {
                frank_tools::todo::RootTodoStore(frank_session::session::todo::root_path(
                    &setup.agent_dir,
                ))
            });
            let workspace = shared.then_some(setup.cwd.as_path());
            // A registered root that is not standing took the shared list before; it keeps only the
            // tasks its own calls named. `Some(Vec::new())` stops its sidecar from reloading that list.
            let migrated = !shared
                && !(self.todo.is_lane() || self.no_session || self.print)
                && registered_root(setup, session.header().id.as_str(), session.session_name().as_deref());
            let committed = match frank_tools::todo::latest_phases(session.branch_tool_results_newest_first())? {
                Some(phases) if migrated => Some(frank_tools::todo::own_phases(phases, session.branch_messages_newest_first())?),
                _ if migrated => Some(Vec::new()),
                other => other,
            };
            frank_tools::todo::resume_into(
                self.todo,
                committed,
                session.path(),
                workspace,
                root_store.as_ref().map(|store| store.0.as_path()),
            );
        }
        let mut handles = base.handles;
        if let Some(store) = root_store {
            handles.put(Arc::new(store));
        }
        // The marker the todo tool refuses the workspace store to: a print run keeps only its
        // session sidecar, never the project's workspace todo file.
        if self.print {
            handles.put(Arc::new(frank_tools::todo::PrintRun));
        }
        if let Some(kb) = kb_scope(setup)? {
            handles.put(Arc::new(kb));
        }
        if let Some(scope) = session_scope(setup, self.session_dir, self.sessions_root) {
            handles.put(Arc::new(scope));
        }
        Ok(ToolHost {
            branch: self.branch.clone(),
            window: base.window,
            images: base.images,
            filter: Arc::clone(self.filter),
            read_scope: Arc::clone(self.read_scope),
            history: Some(history_scope(setup, self.session_dir)),
            handles,
            services: SessionServices {
                session: Some(Rc::clone(self.session)),
                todo: self.todo.clone(),
                ask: self.ask.cloned(),
                answers: Arc::clone(self.answers),
                msg: base.services.msg.clone(),
                shell: self.shell.cloned(),
                conflicts: Arc::clone(self.conflicts),
                board: Some(self.board.clone()),
                devices: Rc::clone(&base.services.devices),
                write_limit: self.write_limit.clone(),
                released: self.released.clone(),
            },
        })
    }
}

/// The root prompt's tool host without a session directory's scopes: `root_prompt_host` adds them.
/// It carries the presence of a daemon root session's `ask` and `board`: an `ask` sender whose
/// receiver is dropped, and a board mount with no parent or lane, which a definition never calls.
pub(super) fn base_prompt_host(setup: &Setup, row: &ModelRow) -> Result<ToolHost<SessionServices>> {
    base_prompt_host_as(setup, row, mount(setup, None)?)
}

/// The hub mount a host built from `setup` alone carries: the root mount, unless the run is a
/// print run (`print_session` names its session id), which mounts under a session-scoped id
/// and never as the root chat. A caller with a live mount passes it through
/// `SessionHost::build`, which then does not call this.
pub(super) fn mount(
    setup: &Setup,
    print_session: Option<&str>,
) -> Result<Option<frank_tools_lanes::msg::Mount>> {
    match print_session {
        Some(id) => policy::print_mount(&setup.loaded.settings, &setup.agent_dir, &setup.cwd, Some(id)),
        None => policy::root_mount(
            &setup.loaded.settings,
            &setup.agent_dir,
            &setup.cwd,
            &setup.loaded.settings.get::<MsgSettings>().root_name,
        ),
    }
}

pub(super) fn base_prompt_host_as(
    setup: &Setup,
    row: &ModelRow,
    mount: Option<frank_tools_lanes::msg::Mount>,
) -> Result<ToolHost<SessionServices>> {
    let (ask, _) = tokio::sync::mpsc::unbounded_channel::<AskRequest>();
    let mut handles = setup.handles();
    frank_archive::index::mount_refusal(
        &mut handles,
        vec![
            frank_archive::index::LiveDatabase::Index(setup.index_location()),
            frank_archive::index::LiveDatabase::Archive(setup.sessions_archive_location()),
        ],
    );
    Ok(ToolHost {
        branch: frank_tool_api::api::BranchMark::default(),
        window: row_window(row),
        images: row_images(row),
        filter: Arc::default(),
        read_scope: Arc::default(),
        history: None,
        handles,
        services: SessionServices {
            msg: mount,
            ask: Some(ask),
            board: Some(frank_lanes::board::Mount::new("", "")),
            ..SessionServices::default()
        },
    })
}

/// Archives the one session file, then labels the user message `entry_id` in it. Nothing is done when
/// the archive is off. A failure is the warning it returns, never a failed turn.
fn label_user_message(host: &dyn SpawnHost, session_file: &Path, entry_id: &str) -> Option<String> {
    let search = host.settings().get::<SessionSearchSettings>();
    if !search.enabled {
        return None;
    }
    // The archive keys a file by its canonical path, so the same spelling answers `record_ask_outcomes`.
    // The caller has awaited the transcript writer, so a new session's first write is on disk.
    let session_file = match std::fs::canonicalize(session_file) {
        Ok(path) => path,
        Err(error) => return Some(format!("ask record: {}: {error:#}", session_file.display())),
    };
    let archive = match session_archive::archive_path(host.agent_dir(), search.archive_path.as_deref()) {
        Ok(path) => path,
        Err(error) => return Some(format!("ask record: {error:#}")),
    };
    let conn = match session_archive::open(&archive, search.archive_busy_timeout_ms) {
        Ok(conn) => conn,
        Err(error) => return Some(format!("ask record: {}: {error:#}", session_file.display())),
    };
    if let Err(error) =
        session_archive::archive_one(&conn, &session_file, host.agent_dir(), host.settings())
    {
        return Some(format!("ask record: {}: {error:#}", session_file.display()));
    }
    session_archive::record_entry(
        &conn,
        host.settings()
            .get::<frank_settings::decision::DecisionSettings>(),
        host.settings().get::<frank_settings::judge::JudgeSettings>(),
        &|| host.open_judge(),
        &session_file.to_string_lossy(),
        entry_id,
    )
}

/// The live ask of `asks` that the user message `entry_id`, just labelled, asks for again in other words.
/// `None` when the archive is off.
fn reworded_user_message(
    host: &dyn SpawnHost,
    session_file: &Path,
    entry_id: &str,
    asks: &[AskRecord],
) -> Result<Option<crate::ask::Reword>> {
    let search = host.settings().get::<SessionSearchSettings>();
    if !search.enabled {
        return Ok(None);
    }
    // The path as the archive keys it, as in `label_user_message`.
    let session_file = std::fs::canonicalize(session_file)
        .with_context(|| session_file.display().to_string())?;
    crate::ask::reworded_repeat(
        &session_archive::archive_path(host.agent_dir(), search.archive_path.as_deref())?,
        search.archive_busy_timeout_ms,
        host.settings()
            .get::<frank_settings::decision::DecisionSettings>(),
        host.settings()
            .get::<frank_settings::judge::JudgeSettings>()
            .max_state_chars,
        &|| host.open_judge(),
        &session_file.to_string_lossy(),
        entry_id,
        asks,
    )
}

pub(super) fn history_scope(setup: &Setup, session_dir: &Path) -> HistoryScope {
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    let archive = if search.enabled {
        session_archive::archive_path(&setup.agent_dir, search.archive_path.as_deref()).ok()
    } else {
        None
    };
    HistoryScope {
        session_dir: session_dir.to_path_buf(),
        default_limit: setup.loaded.settings.get::<HistorySettings>().max_results,
        archive,
        archive_busy_timeout_ms: search.archive_read_busy_timeout_ms,
    }
}

/// The `kb` scope: the knowledge base directory, resolved against the project root when relative,
/// and the sessions archive that indexes it. `None` when `kb.dir` is empty and the agent folder holds
/// no received map: a run with no knowledge base leaves the `kb` tool out.
pub(crate) fn kb_scope(setup: &Setup) -> Result<Option<KbScope>> {
    let settings = &setup.loaded.settings;
    let location = KbLocation::from_settings(settings, &setup.cwd, &setup.agent_dir)?;
    let unset = settings.get::<frank_settings::kb::KbSettings>().dir.trim().is_empty();
    if unset && !location.map.exists() {
        return Ok(None);
    }
    let search = settings.get::<SessionSearchSettings>();
    Ok(Some(KbScope {
        location,
        archive: session_archive::archive_path(&setup.agent_dir, search.archive_path.as_deref())?,
        max_results: search.max_results,
    }))
}

/// The `all_roles` scope of `history_search` for a run: the sessions it may search and the archive it reads.
/// A run with `sessionSearch.enabled` off leaves that search out.
pub fn session_scope(
    setup: &Setup,
    session_dir: &Path,
    sessions_root: &Path,
) -> Option<frank_memory::tools::history::SessionScope> {
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    if !settings.enabled {
        return None;
    }
    Some(frank_memory::tools::history::SessionScope {
        session_dir: session_dir.to_path_buf(),
        search: frank_archive::session_search::Scope {
            agent_dir: setup.agent_dir.clone(),
            archive_setting: settings.archive_path.clone(),
            busy_timeout_ms: settings.archive_read_busy_timeout_ms,
            root: sessions_root.to_path_buf(),
            backfill_bytes: settings.backfill_bytes_per_pass,
            roles: session_archive::archive_roles(&setup.loaded.settings),
        },
        default_limit: settings.max_results,
    })
}

/// The daemon socket env pair a local shell gets, so its frank verbs reach the daemon that started the chat (an earlier issue).
pub(super) fn daemon_socket_env(setup: &super::Setup) -> Vec<(String, String)> {
    let daemon = setup.global_only.settings.get::<frank_settings::daemon::DaemonSettings>();
    let Ok(paths) = frank_rpc::daemon::DaemonPaths::resolve(&daemon.dir, &setup.agent_dir) else {
        return Vec::new();
    };
    vec![(
        frank_config::app::DAEMON_SOCKET_ENV.to_owned(),
        paths.socket().to_string_lossy().into_owned(),
    )]
}

/// The bash config for one run: `shellPath` overrides `[bash] shell`, as pi passes
/// `settingsManager.getShellPath()` into `createLocalBashOperations`
/// (agent-session.ts:3648, 3883). An empty setting leaves the configured shell alone.
pub fn bash_config_for_settings(
    base: &frank_machine::host::bash_config::BashConfig,
    shell_path: Option<&str>,
    bash_settings: &frank_settings::bash::BashSettings,
    pretty: &PrettySettings,
    agent_dir_env: &str,
    daemon_env: &[(String, String)],
) -> Result<frank_machine::host::bash_config::BashConfig> {
    let minify = &bash_settings.minify;
    ensure!(
        minify.repeat_threshold >= 2,
        "bash.minify.repeatThreshold must be at least 2"
    );
    ensure!(
        bash_settings.remote.connect_timeout_ms >= 1,
        "bash.remote.connectTimeoutMs must be at least 1"
    );
    ensure!(
        bash_settings.result_head_bytes >= 1,
        "bash.resultHeadBytes must be at least 1"
    );
    ensure!(
        bash_settings.result_tail_bytes >= 1,
        "bash.resultTailBytes must be at least 1"
    );
    ensure!(
        !bash_settings.remote.binary.trim().is_empty(),
        "bash.remote.binary must name a program"
    );
    ensure!(
        bash_settings.remote.run_dir.starts_with('/'),
        "bash.remote.runDir must be an absolute guest path"
    );
    ensure!(
        bash_settings.remote.cwd.is_empty()
            || frank_machine::host::remote::RemoteSpec::parse(&bash_settings.remote.cwd).is_some(),
        "bash.remote.cwd must be empty or user@host:/absolute/path"
    );
    let mut bash = base.clone();
    if let Some(shell) = shell_path.filter(|s| !s.is_empty()) {
        bash.shell = PathBuf::from(shell);
    }
    bash.minify = frank_machine::host::bash_config::MinifyConfig {
        enabled: minify.enabled,
        repeat_threshold: minify.repeat_threshold,
    };
    bash.suppress_output = bash_settings.suppress_output;
    if bash_settings.interceptor_enabled {
        bash.interceptor_patterns = bash_settings
            .interceptor_patterns
            .iter()
            .map(|rule| {
                let (tool, pattern) = rule
                    .split_once(':')
                    .context("bash.interceptorPatterns entries must be tool:regex")?;
                ensure!(
                    crate::tool_table::lookup(tool).is_some(),
                    "unknown interceptor tool {tool}"
                );
                frank_tools::bash::config::compiled_interceptor(pattern)
                    .with_context(|| format!("invalid interceptor pattern {pattern:?}"))?;
                Ok((tool.to_owned(), pattern.to_owned()))
            })
            .collect::<Result<Vec<_>>>()?;
    } else {
        bash.interceptor_patterns.clear();
    }
    bash.read_chunk_bytes = bash_settings.read_chunk_bytes;
    bash.pretty_matches = pretty
        .commands
        .values()
        .map(|row| row.matches.clone())
        .filter(|text| !text.is_empty())
        .collect();
    bash.pretty_tool_cards = pretty.tool_cards;
    bash.live_tail_lines = bash_settings.live_tail_lines;
    bash.live_tail_bytes = bash_settings.live_tail_bytes;
    bash.live_update_ms = bash_settings.live_update_ms;
    bash.result_head_bytes = bash_settings.result_head_bytes;
    bash.result_tail_bytes = bash_settings.result_tail_bytes;
    bash.output_max_columns = bash_settings.output_max_columns;
    bash.withhold_env = bash_settings.withhold_env.clone();
    bash.build_shims = frank_fs::path_utils::expand_tilde(&bash_settings.build_shims)
        .context("bash.buildShims starts with ~ but no home directory is known")?;
    bash.agent_dir_env = agent_dir_env.to_owned();
    bash.daemon_env = daemon_env.to_vec();
    bash.pty = frank_machine::host::bash_config::PtyConfig {
        cols: bash_settings.pty.cols,
        rows: bash_settings.pty.rows,
        reap_grace_ms: bash_settings.pty.reap_grace_ms,
    };
    bash.remote = frank_machine::host::remote::RemoteConfig {
        binary: PathBuf::from(&bash_settings.remote.binary),
        connect_timeout_ms: bash_settings.remote.connect_timeout_ms,
        read_cap_slack_ms: bash_settings.remote.read_cap_slack_ms,
        run_dir: bash_settings.remote.run_dir.clone(),
        cwd: bash_settings.remote.cwd.clone(),
    };
    Ok(bash)
}

/// The row `id` names. With `provider`, a bare id is looked up as `provider/id`; an id that
/// already has a `/` is looked up as given.
pub(super) fn find_model(provider: Option<&str>, id: &str, catalog: &Catalog) -> Result<ModelRow> {
    match provider {
        Some(provider) if !id.contains('/') => catalog.find(&format!("{provider}/{id}")),
        _ => catalog.find(id),
    }
}

fn choice_of(row: ModelRow) -> ModelChoice {
    ModelChoice {
        provider: row.model.provider,
        id: row.model.id,
        name: row.model.name,
        window_tokens: row.model.context_window.map_or(0, u64::from),
        reasoning: row.model.reasoning,
        cost: row.model.cost.rates,
        input: row.model.input,
        max_tokens: row.model.max_tokens,
        accounts: row.accounts,
    }
}

/// Whether `/model` offers `row`. A row whose provider has a `[[providers]]` entry is offered as
/// it was. A row with no entry stays offered when it has a credential of its own: a
/// `credentialCommand`, a provider key (`has_own_key`), or every named account defined in the
/// accounts file (any one for a relayed row, which skips an undefined label; a relayed row with no
/// accounts goes to its key holder's socket). The shipped azure and github-copilot rows have none
/// of those on a fresh install, so choosing one would fail naming the missing account.
fn row_usable(
    row: &frank_ai::catalog::ModelRow,
    providers: &[frank_ai::catalog::ProviderRow],
    accounts: &frank_ai::accounts::AccountsFile,
) -> bool {
    if providers.iter().any(|provider| provider.id == row.model.provider)
        || !row.credential_command.is_empty()
        || frank_ai::credentials::has_own_key(&row.model.provider)
    {
        return true;
    }
    let defined = |label: &String| {
        accounts
            .accounts
            .iter()
            .any(|account| &account.label == label)
    };
    if row.accounts.is_empty() {
        return row.relay.is_some();
    }
    if row.relay.is_some() {
        row.accounts.iter().any(defined)
    } else {
        row.accounts.iter().all(defined)
    }
}

/// The rows `enabledModels` leaves in `/model`. An empty list offers every row. A pattern matches a
/// row's `provider/id` or its bare `id`, ignoring ASCII case, and `*` does not cross a `/`.
fn offered(choices: Vec<ModelChoice>, patterns: &[String]) -> Result<Vec<ModelChoice>> {
    if patterns.is_empty() {
        return Ok(choices);
    }
    let matchers = patterns
        .iter()
        .map(|pattern| {
            GlobBuilder::new(pattern)
                .case_insensitive(true)
                .literal_separator(true)
                .build()
                .map(|glob| glob.compile_matcher())
                .map_err(|error| anyhow!("enabledModels pattern '{pattern}': {error}"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(choices
        .into_iter()
        .filter(|choice| {
            let qualified = format!("{}/{}", choice.provider, choice.id);
            matchers
                .iter()
                .any(|matcher| matcher.is_match(&qualified) || matcher.is_match(&choice.id))
        })
        .collect())
}

/// The row for the settings' `defaultModel`, else the `defaultModel` of `assets/config/app.toml`,
/// looked up in the generation's catalog. An empty value counts as unset. A bare id resolves under
/// `defaultProvider` when it is set. A bad id errors naming the file that set it. Returns `None`
/// when both are unset or empty.
pub fn default_model_opt(loaded: &Loaded, app: &AppDoc, catalog: &Catalog) -> Result<Option<ModelRow>> {
    let provider = loaded.settings.default_provider.as_deref();
    match loaded
        .settings
        .default_model
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        Some(id) => find_model(provider, id, catalog)
            .with_context(|| match loaded.source("defaultModel") {
                Some(file) => format!("defaultModel in {}", file.display()),
                None => "defaultModel".to_owned(),
            })
            .map(Some),
        None if app.default_model.is_empty() => Ok(None),
        None => find_model(provider, &app.default_model, catalog)
            .context("defaultModel in assets/config/app.toml")
            .map(Some),
    }
}

/// The row a run with no `--model` starts on: [`default_model_opt`], except that the shipped default
/// (`assets/config/app.toml`) counts only while its provider is on. A fresh install has that provider
/// off until a login turns it on, so the run falls through to the first-run message
/// (`no_credential`). A `defaultModel` set in a settings layer always counts, so the route
/// names its switched-off provider.
pub fn usable_default_model(
    loaded: &Loaded,
    app: &AppDoc,
    catalog: &Catalog,
    disabled: &[String],
) -> Result<Option<ModelRow>> {
    let explicit = loaded
        .settings
        .default_model
        .as_deref()
        .is_some_and(|id| !id.is_empty());
    Ok(default_model_opt(loaded, app, catalog)?
        .filter(|row| explicit || !accounts::is_off(row, disabled)))
}

/// The model a run starts on: the settings or app default; else, on the safe floor, the first
/// login account's default model; else `no_credential`, or on the safe floor
/// [`setup::safe::NO_SAFE_MODEL`].
pub(crate) fn default_model_for_run(
    setup: &Setup,
    loaded: &Loaded,
    app: &AppDoc,
    catalog: &Catalog,
    accounts: &frank_ai::accounts::AccountsFile,
    disabled: &[String],
) -> Result<ModelRow> {
    match usable_default_model(loaded, app, catalog, disabled)? {
        Some(row) => Ok(row),
        None => match setup.login_model(accounts, catalog.rows(), disabled)? {
            Some(row) => Ok(row),
            None if frank_settings::safe::active() => {
                bail!(frank_settings::safe::NO_SAFE_MODEL)
            }
            None => match setup.credentialed_model(accounts, catalog.rows(), disabled)? {
                Some(row) => Ok(row),
                None => {
                    let wanted = default_model_opt(loaded, app, catalog)?.map(|row| row.model.provider);
                    bail!(no_credential(
                        &setup.agent_dir,
                        wanted.as_deref(),
                        &setup.person_disabled_providers,
                    )?)
                }
            },
        },
    }
}

/// Whether an automatic compaction may run. `past` is the threshold check. After a compaction,
/// the context must also have grown past that compaction's size by `margin` tokens. A row whose
/// token cap sits below the post-compaction context would otherwise compact again on the next
/// tool batch, on the same context.
pub(super) fn compact_again_allowed(
    past: bool,
    tokens: u64,
    tokens_after: Option<u64>,
    margin: u64,
) -> bool {
    if !past {
        return false;
    }
    match tokens_after {
        Some(after) => tokens > after.saturating_add(margin),
        None => true,
    }
}

/// The growth a second automatic compaction waits for: `compaction.reserveTokens`, or
/// `compaction.keepRecentTokens` when the reserve is zero. Both are settings, not a new cap.
/// The margin is cut to half the room left under `window` after `tokens_after`, so a window
/// smaller than the reserve (a 4096-token row, reserve 16384) can still compact again before
/// the provider rejects the request. No prior compaction leaves the raw setting.
pub(super) fn recompact_margin(
    settings: &CompactionSettings,
    window: u64,
    tokens_after: Option<u64>,
) -> u64 {
    let raw = if settings.reserve_tokens > 0 {
        settings.reserve_tokens
    } else {
        settings.keep_recent_tokens
    };
    let Some(after) = tokens_after else {
        return raw;
    };
    raw.min(window.saturating_sub(after) / 2)
}
