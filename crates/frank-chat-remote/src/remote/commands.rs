//! One daemon command per method. A mutation refreshes the mirror through `mutate`.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use frank_rpc::client::TcpClient;
use frank_rpc::commands::entries::RpcCommand;
use frank_rpc::commands::stdio::{
    abort_bash::AbortBash, bash::Bash, branch_at::BranchAt, btw::Btw, cancel_btw::CancelBtw,
    clear_queue::ClearQueue, clone::CloneRpc, compact::Compact, cycle_model::CycleModel,
    cycle_thinking_level::CycleThinkingLevel, delete_session::DeleteSession,
    delete_session_file::DeleteSessionFile, export_html::ExportHtml, follow_up::FollowUp,
    fork::Fork, freeze::Freeze, get_goal_prompt::GetGoalPrompt, get_profile::GetProfile, get_state::GetState,
    handoff::Handoff, leaves_messages::LeavesMessages, navigate::Navigate,
    navigate_summarized::NavigateSummarized, new_session::NewSession,
    preview_session_file::PreviewSessionFile, promote_follow_up::PromoteFollowUp, prompt::Prompt,
    reload::Reload, rename_session_file::RenameSessionFile, rewind::Rewind,
    run_extension::RunExtension, search_session_files::SearchSessionFiles,
    session_files::SessionFiles, set_advisor::SetAdvisor, set_fast_mode::SetFastMode,
    set_goal::SetGoal, set_label::SetLabel, set_model::SetModel, set_plan::SetPlan,
    set_profile::SetProfile, set_session_name::SetSessionName, set_session_title::SetSessionTitle,
    set_thinking_level::SetThinkingLevel, set_vibe::SetVibe, share::Share, steer::Steer,
    subagents::Subagents, undo::Undo,
};
use frank_rpc::commands::{self, entries::Op};
use frank_rpc::host::{Broadcast, Host};
use frank_rpc::port::{
    CompactError, CompactionFailed, CycleDirection, ModelCycle, Navigated, NothingToCompact,
    ProfileReport, TreeError,
};
use frank_rpc::protocol::{MsgReceipt, QueuedTexts, RpcCompaction, RpcHandoff};
use frank_session::session::{ForkAt, RewindOutcome, SessionKind, SessionListing};
use frank_panel_wire::{SessionPhase, SessionRowView};
use frank_types::{AgentEvent, PromptSource, ThinkingLevel};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{ChatInner, ListingRow, Turns};
use super::connection::{call_rpc, connection_cut};
use super::outside;

/// Counts one outside send in `ChatInner::outside_sends` until it is dropped.
pub(super) struct OutsideSend<'a>(&'a Cell<usize>);

impl<'a> OutsideSend<'a> {
    pub(super) fn new(sends: &'a Cell<usize>) -> Self {
        sends.set(sends.get() + 1);
        Self(sends)
    }
}

impl Drop for OutsideSend<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl super::ChatInner {
    /// Starts a `/btw` side question and returns the `sid` the daemon minted for it. The daemon
    /// answers `started` at once and the answer follows on the broadcast, so a question runs beside
    /// a reply and Esc can end it.
    pub async fn btw_start(&self, question: &str) -> Result<String> {
        let data = self
            .rpc(RpcCommand::Btw(Btw {
                question: question.to_owned(),
            }))
            .await?;
        data.get("sid")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("the btw reply has no sid"))
    }
    /// Ends the running side question. The turn it ran beside is left alone.
    pub async fn btw_cancel(&self) -> Result<bool> {
        let data = self.rpc(RpcCommand::CancelBtw(CancelBtw {})).await?;
        Ok(data
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
    /// Whether this process is running a turn: always `false` for a daemon chat, whose turns go on
    /// without the chat. An outside chat cannot switch sessions while it is `true`.
    pub fn outside_turn_running(&self) -> bool {
        self.outside_sends.get() > 0
            || matches!(&self.turns, Turns::Outside(session) if session.try_borrow().is_ok_and(|held| held.turn_running()))
    }
    /// Whether a turn is running: the daemon's for a daemon chat, this process's for an outside
    /// one. The idle send asks before each send, so a message typed during a turn queues instead
    /// of being refused.
    pub async fn is_streaming(&self) -> Result<bool> {
        if let Turns::Outside(session) = &self.turns { return Ok(session.try_borrow().is_ok_and(|held| held.turn_running())); } // outside: turn runs in this process
        self.ensure_attached().await?;
        // A daemon replaced between the ensure and the probe cuts this call: it is refused as the link being down.
        let data = match self.rpc(RpcCommand::GetState(GetState {})).await {
            Ok(data) => data,
            Err(error) if super::connection::connection_cut(&error) => {
                return Err(anyhow!(super::redial::DAEMON_DOWN));
            }
            Err(error) => return Err(error),
        };
        Ok(data
            .get("isStreaming")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
    /// The id for one submission. The daemon echoes it to every client attached to the session, so
    /// it carries this process's id too and two clients on one session never mint the same one.
    fn mint_submission(&self) -> String {
        let mut next = self.next_submission.borrow_mut();
        let id = format!("c{}-{next}", std::process::id());
        *next += 1;
        id
    }
    /// Take the client id of the submission that landed as `text`, so the caller retires the row it
    /// drew for it by id instead of matching on the text. A user message this client did not
    /// submit answers `None`.
    pub fn take_landed(&self, text: &str) -> Option<String> {
        let mut landed = self.landed.borrow_mut();
        let at = landed.iter().position(|(_, landed)| landed == text)?;
        Some(landed.remove(at).0)
    }
    /// The round prompt template the daemon resolved from `goal.prompt`.
    pub async fn goal_prompt(&self) -> Result<String> {
        let data = self
            .rpc(RpcCommand::GetGoalPrompt(GetGoalPrompt {}))
            .await?;
        Ok(data
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
    /// Appends the goal as it stands now, so a resumed session reads it back.
    pub async fn record_goal(
        &self,
        record: &frank_session::session::entries::GoalRecord,
    ) -> Result<()> {
        self.mutate(RpcCommand::SetGoal(SetGoal {
            record: serde_json::to_value(record)?,
        }))
        .await?;
        Ok(())
    }
    /// Sets plan mode. Returns whether it applied now; a busy session saves it for the next message. An outside chat stages it in its own process, rebuilt before its next turn, so the reply is `false` while the rebuild is pending.
    pub async fn set_plan(&self, on: bool) -> Result<bool> {
        if let Turns::Outside(session) = &self.turns {
            let applied = {
                let held = outside::held(session)?;
                held.set_plan(on)?;
                !held.reload_pending()
            };
            self.refresh().await?;
            return Ok(applied);
        }
        let data = self.mutate(RpcCommand::SetPlan(SetPlan { on })).await?; Ok(applied_now(&data))
    }
    /// Reads the session's subagents state (`None`) or sets it (`Some`), returning the effective
    /// state the daemon reports (the session switch and `task.maxRecursionDepth > 0`) and whether
    /// the daemon applied the switch now; a busy daemon saves it for the next message.
    pub async fn subagents(&self, on: Option<bool>) -> Result<(bool, bool)> {
        let data = self.mutate(RpcCommand::Subagents(Subagents { on })).await?;
        let state = data
            .get("subagents")
            .and_then(Value::as_bool)
            .ok_or_else(|| anyhow!("the daemon's subagents reply has no state"))?;
        Ok((state, applied_now(&data)))
    }
    pub async fn set_advisor(&self, on: bool) -> Result<()> {
        if let Turns::Outside(session) = &self.turns { outside::held(session)?.set_advisor(on); return self.refresh().await; }
        self.mutate(RpcCommand::SetAdvisor(SetAdvisor { on })).await?;
        Ok(())
    }
    /// Shows, sets or lifts the session's edit limit, and returns the directory in force afterwards.
    pub async fn freeze(&self, op: Freeze) -> Result<Option<String>> {
        if let Turns::Outside(session) = &self.turns { return outside::held(session)?.freeze(op); }
        if !self.serves_freeze() {
            bail!("the daemon is older than this client and names no freeze capability; restart it (frank daemon restart)");
        }
        let data = self.rpc(RpcCommand::Freeze(op)).await?;
        Ok(data.get("dir").and_then(Value::as_str).map(str::to_owned))
    }
    /// Sets vibe mode. Returns whether the daemon applied it now; a busy daemon saves it for the next message.
    pub async fn set_vibe(&self, on: bool) -> Result<bool> {
        let data = self.mutate(RpcCommand::SetVibe(SetVibe { on })).await?;
        Ok(applied_now(&data))
    }
    pub async fn set_fast(&self, on: bool) -> Result<()> {
        self.mutate(RpcCommand::SetFastMode(SetFastMode { enabled: on }))
            .await?;
        Ok(())
    }
    /// `/resume`'s rows: one per session file, newest first. When a local daemon gives none, as
    /// while a `!` command holds this connection, its files are read here. An `Err` is a list that
    /// could not be read, never an empty one.
    pub async fn sessions(&self, all_projects: bool) -> Result<Vec<SessionListing>> {
        match self.asked_sessions(all_projects).await {
            Ok(rows) => Ok(rows),
            Err(error) => self.local_sessions(all_projects).await.ok_or(error),
        }
    }
    /// The rows of `sessions` read from this machine's session files with the daemon's own
    /// listing, asking the daemon nothing. `None` on a peer's chat, whose files are on its machine.
    pub async fn local_sessions(&self, all_projects: bool) -> Option<Vec<SessionListing>> {
        if self.peer_name().is_some() {
            return None;
        }
        let dir = self.session_dir()?;
        tokio::task::spawn_blocking(move || {
            // A default project directory is named `--<cwd>--` and lies under the sessions root;
            // a directory set by flag, environment or settings is its own root.
            let default = dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("--") && name.ends_with("--"));
            let root = dir.parent().filter(|_| default).unwrap_or(&dir);
            SessionListing::in_project_dirs(root, &dir, all_projects)
        })
        .await
        .ok()
    }
    /// `sessions` as the chat's daemon, or its own process for an outside chat, answers it.
    async fn asked_sessions(&self, all_projects: bool) -> Result<Vec<SessionListing>> {
        let command = RpcCommand::SessionFiles(SessionFiles { all_projects });
        let reply = match &self.turns {
            Turns::Outside(session) => match outside::held(session) {
                Ok(held) => held.read(command).await,
                Err(error) => Err(error),
            },
            Turns::Daemon => self.rpc(command).await,
        };
        let value = reply?;
        let rows: Vec<ListingRow> =
            serde_json::from_value(value.get("sessions").cloned().unwrap_or(Value::Null))?;
        Ok(rows
            .into_iter()
            .map(|row| SessionListing {
                path: row.path,
                id: row.id,
                name: row.name,
                first_message: row.first_message,
                message_count: row.message_count,
                activity_ms: row.activity_ms,
                created_ms: row.created_ms,
                project: row.project,
                kind: SessionKind::from_name(&row.kind).unwrap_or(SessionKind::Root),
                is_lane: row.is_lane,
                // The daemon drops print runs before the wire and a row has no origin, so it is interactive.
                origin: None,
            })
            .collect())
    }
    /// The daemon's session rows, one per session it holds, loaded or not. An unanswerable call reads as no rows. `None` when the daemon did not answer, so a failed read leaves the tabs as they were.
    pub async fn session_rows(&self) -> Option<Vec<SessionRowView>> {
        // Dial if needed; a failed dial leaves the tabs as they were.
        if self.caller().is_err() { self.ensure_host().await.ok()?; }
        let caller = self.caller().ok()?;
        match caller.call(Op::Sessions(commands::sessions::Sessions {})).await {
            Ok(frank_rpc::protocol::ServerMsg::Sessions { sessions, .. }) => Some(sessions),
            _ => None,
        }
    }
    /// The daemon's live state for every session it holds, by session id. A session it does not
    /// hold has no entry, and an unanswerable call reads as no states, so the picker still lists
    /// the session files.
    pub async fn live_states(&self) -> std::collections::HashMap<String, SessionPhase> {
        // An outside chat's `/resume` asks the daemon nothing, so its rows carry no live state.
        if self.is_outside() { return std::collections::HashMap::new(); }
        self.session_rows()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|session| (session.id, session.state))
            .collect()
    }
    pub async fn cancel_session(&self, session: &str) -> Result<()> {
        self.ensure_host().await?;
        match self
            .host()?
            .call(Op::Cancel(commands::cancel::Cancel {
                session: Some(session.to_owned()),
            }))
            .await?
        {
            frank_rpc::protocol::ServerMsg::Ok { .. } => Ok(()),
            other => bail!("expected an ok reply, got {other:?}"),
        }
    }
    /// `/new`. When the connection is already gone (the session's mirror was over the record cap,
    /// which closed it), the daemon cannot take the command on it, so a fresh connection opens an
    /// empty session instead.
    pub async fn new_session(&self) -> Result<()> {
        if let Turns::Outside(session) = &self.turns {
            self.abort_picker_reads().await;
            session
                .try_borrow_mut()
                .map_err(|_| anyhow!("a turn or command is running: a new session needs an idle session"))?
                .new_session()
                .await?;
            return self.refresh().await;
        }
        if self.cut() {
            return self.open_fresh().await;
        }
        match self
            .rpc(RpcCommand::NewSession(NewSession {
                parent_session: None,
            }))
            .await
        {
            Ok(_) => self.refresh().await,
            Err(error) if connection_cut(&error) => self.open_fresh().await,
            Err(error) => Err(error),
        }
    }
    /// Aborts the picker's reads of the in-process session and waits until each has dropped its
    /// borrow of it.
    async fn abort_picker_reads(&self) {
        let reads = self.picker_reads.take();
        for read in &reads {
            read.abort();
        }
        for read in &reads {
            while !read.is_finished() {
                tokio::task::yield_now().await;
            }
        }
    }
    /// Keeps `job`, a read of the in-process session, for `abort_picker_reads`.
    fn track_picker_read<T>(&self, job: &tokio::task::JoinHandle<T>) {
        let mut reads = self.picker_reads.borrow_mut();
        reads.retain(|read| !read.is_finished());
        reads.push(job.abort_handle());
    }
    /// What the clone wrote: the new session the chat switched to, a copy beside a running reply, or nothing.
    pub async fn clone_session(&self) -> Result<CloneOutcome> {
        let data = self.mutate(RpcCommand::Clone(CloneRpc {})).await?;
        let path: Option<PathBuf> =
            serde_json::from_value(data.get("sessionFile").cloned().unwrap_or(Value::Null))
                .ok()
                .flatten();
        // An idle clone replies without a `switched` key, with or without a file; a busy copy says `switched: false`.
        Ok(match (data.get("switched").and_then(Value::as_bool), path) {
            (Some(false), Some(_)) => CloneOutcome::Beside,
            (Some(false), None) => CloneOutcome::Nothing,
            _ => CloneOutcome::Switched,
        })
    }
    pub async fn fork(&self, id: &str) -> Result<Option<String>> {
        if let Turns::Outside(session) = &self.turns {
            let text = outside::idle(session)?.fork(id)?;
            self.refresh().await?;
            return Ok(text);
        }
        let data = self
            .mutate(RpcCommand::Fork(Fork {
                entry_id: id.to_owned(),
            }))
            .await?;
        Ok(
            serde_json::from_value(data.get("text").cloned().unwrap_or(Value::Null))
                .ok()
                .flatten(),
        )
    }
    pub async fn set_session_name(&self, name: &str) -> Result<String> {
        let data = self
            .mutate(RpcCommand::SetSessionName(SetSessionName {
                name: name.to_owned(),
            }))
            .await?;
        Ok(data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
    pub async fn set_session_title(&self, text: &str) -> Result<String> {
        let data = self
            .mutate(RpcCommand::SetSessionTitle(SetSessionTitle {
                text: text.to_owned(),
            }))
            .await?;
        Ok(data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
    pub async fn rewind(&self, turns: usize) -> Result<RewindOutcome> {
        if turns == 0 && !self.rewind_undo() {
            bail!("the daemon is older than this client and names no rewind_undo capability; restart it (frank daemon restart)");
        }
        let data = self.mutate(RpcCommand::Rewind(Rewind { turns })).await?;
        Ok(RewindOutcome {
            kept_seqs: seqs(&data, "keptSeqs"),
            removed_seqs: seqs(&data, "removedSeqs"),
        })
    }
    /// Puts back the files the last turn changed, or, with `redo` or after an undo, the turn's versions.
    /// Returns whether it was a redo, and one line per file.
    pub async fn undo(&self, redo: bool) -> Result<(bool, Vec<String>)> {
        #[derive(Deserialize)]
        struct Reply {
            redone: bool,
            lines: Vec<String>,
        }
        let served = self
            .capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::UNDO));
        // An outside chat is refused by `rpc` with its own reason.
        if !served && !self.is_outside() {
            bail!("the daemon is older than this client and names no undo capability; restart it (frank daemon restart)");
        }
        let data = self.rpc(RpcCommand::Undo(Undo { redo })).await?;
        let reply: Reply = serde_json::from_value(data)?;
        Ok((reply.redone, reply.lines))
    }
    pub async fn fork_at(&self, seq: usize) -> Result<ForkAt> {
        let data = self.mutate(RpcCommand::BranchAt(BranchAt { seq })).await?;
        Ok(ForkAt {
            path: serde_json::from_value(data.get("path").cloned().unwrap_or(Value::Null))
                .ok()
                .flatten(),
            seq: data
                .get("seq")
                .and_then(Value::as_u64)
                .map_or(0, |seq| seq as usize),
            parent_id: data
                .get("parentId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
    /// `/session delete`: the files the daemon removed. The daemon refuses while a turn runs.
    pub async fn delete_session(&self) -> Result<Vec<PathBuf>> {
        let data = self
            .mutate(RpcCommand::DeleteSession(DeleteSession {}))
            .await?;
        Ok(
            serde_json::from_value(data.get("removed").cloned().unwrap_or(Value::Null))
                .unwrap_or_default(),
        )
    }
    /// Starts the picker's search: the session files whose metadata or indexed text match `query`,
    /// read by the daemon, which owns the sessions. `indexed` on the reply says whether the daemon
    /// searched its message index or only the file metadata. Runs beside the loop; dials first.
    pub fn begin_session_search(self: &std::rc::Rc<Self>, query: String, all_projects: bool) -> tokio::task::JoinHandle<Result<SessionSearchReply>> {
        let chat = std::rc::Rc::clone(self);
        let job: tokio::task::JoinHandle<Result<SessionSearchReply>> = tokio::task::spawn_local(async move {
            let command = RpcCommand::SearchSessionFiles(SearchSessionFiles { query, all_projects });
            if let Turns::Outside(session) = &chat.turns {
                return Ok(serde_json::from_value(outside::held(session)?.read(command).await?)?);
            }
            // The dial runs here, beside the loop, so a slow or dead daemon cannot hold a key:
            // the caller is taken after it, because a caller taken before a host swap is stale.
            let caller = chat.ensure_host().await.and_then(|()| ChatInner::rpc_caller(&chat))?;
            let line = serde_json::to_string(&command)?;
            Ok(serde_json::from_value(
                call_rpc(&caller, "search_session_files", line).await?,
            )?)
        });
        if self.is_outside() {
            self.track_picker_read(&job);
        }
        job
    }
    /// Starts the preview of the session at `path`: its last messages, or the first message the
    /// `query` matches, as the daemon reads them. Runs beside the loop.
    pub fn begin_session_preview(
        &self,
        path: PathBuf,
        query: Option<String>,
    ) -> tokio::task::JoinHandle<Result<SessionPreviewReply>> {
        if let Turns::Outside(session) = &self.turns {
            let session = std::rc::Rc::clone(session);
            let job: tokio::task::JoinHandle<Result<SessionPreviewReply>> = tokio::task::spawn_local(async move {
                let command = RpcCommand::PreviewSessionFile(PreviewSessionFile { path: path_text(&path)?, query });
                Ok(serde_json::from_value(outside::held(&session)?.read(command).await?)?)
            });
            self.track_picker_read(&job);
            return job;
        }
        let caller = ChatInner::rpc_caller(self);
        tokio::spawn(async move {
            let caller = caller?;
            let line =
                serde_json::to_string(&RpcCommand::PreviewSessionFile(PreviewSessionFile {
                    path: path_text(&path)?,
                    query,
                }))?;
            Ok(serde_json::from_value(
                call_rpc(&caller, "preview_session_file", line).await?,
            )?)
        })
    }
    /// Starts the rename of the session file at `path`. Runs beside the loop; the reply is the name
    /// the daemon wrote.
    pub fn begin_session_rename(
        &self,
        path: PathBuf,
        name: String,
    ) -> tokio::task::JoinHandle<Result<String>> {
        let caller = self.caller();
        tokio::spawn(async move {
            let caller = caller?;
            let line = serde_json::to_string(&RpcCommand::RenameSessionFile(RenameSessionFile {
                path: path_text(&path)?,
                name,
            }))?;
            let data = call_rpc(&caller, "rename_session_file", line).await?;
            Ok(data
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned())
        })
    }
    /// Starts the delete of the session file at `path`. Runs beside the loop; the reply is the files
    /// the daemon removed.
    pub fn begin_session_delete(
        &self,
        path: PathBuf,
    ) -> tokio::task::JoinHandle<Result<Vec<PathBuf>>> {
        let caller = self.caller();
        tokio::spawn(async move {
            let caller = caller?;
            let line = serde_json::to_string(&RpcCommand::DeleteSessionFile(DeleteSessionFile {
                path: path_text(&path)?,
            }))?;
            let data = call_rpc(&caller, "delete_session_file", line).await?;
            Ok(
                serde_json::from_value(data.get("removed").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default(),
            )
        })
    }
    /// Seals this session's page, uploads it, and returns the link that opens it.
    pub async fn share(&self) -> Result<frank_session::share::ShareLink> {
        let data = self.rpc(RpcCommand::Share(Share {})).await?;
        Ok(serde_json::from_value(data)?)
    }
    pub async fn export(&self, output: Option<&Path>) -> Result<PathBuf> {
        let output_path = output
            .map(|path| {
                path.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow!("the export path is not UTF-8: {}", path.display()))
            })
            .transpose()?;
        let data = self
            .rpc(RpcCommand::ExportHtml(ExportHtml { output_path }))
            .await?;
        Ok(serde_json::from_value(
            data.get("path").cloned().unwrap_or(Value::Null),
        )?)
    }
    pub async fn navigate(&self, id: &str) -> Result<Navigated> {
        let data = self
            .mutate(RpcCommand::Navigate(Navigate {
                entry_id: id.to_owned(),
            }))
            .await?;
        Ok(self.navigated(&data))
    }
    /// `/tree` to `id` with a branch summary. A summary the user cancelled comes back as
    /// `TreeError::Cancelled`, which the scene words from the theme.
    pub async fn navigate_summarized(
        &self,
        id: &str,
        instructions: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<Navigated, TreeError> {
        let command = RpcCommand::NavigateSummarized(NavigateSummarized {
            entry_id: id.to_owned(),
            instructions: instructions.map(str::to_owned),
        });
        match self.mutate(command).await {
            Ok(data) => Ok(self.navigated(&data)),
            Err(error) => Err(match error.to_string().contains("cancelled") {
                true => TreeError::Cancelled,
                false => TreeError::Failed(format!("{error:#}")),
            }),
        }
    }
    /// A move's answer. Its warnings go to the warning sink.
    fn navigated(&self, data: &Value) -> Navigated {
        let warnings = data.get("warnings").and_then(Value::as_array);
        for warning in warnings.into_iter().flatten().filter_map(Value::as_str) {
            self.send_warning(warning.to_owned());
        }
        Navigated {
            editor_text: data
                .get("editorText")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }
    pub async fn leaves_messages(&self, id: &str) -> Result<bool> {
        let data = self
            .rpc(RpcCommand::LeavesMessages(LeavesMessages {
                entry_id: id.to_owned(),
            }))
            .await?;
        Ok(data
            .get("leavesMessages")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
    /// Appends a label for entry `id`, or clears it when `label` is blank. The mirror carries the
    /// label entry afterwards, so the tree draws it without a second read.
    pub async fn set_label(&self, id: &str, label: Option<&str>) -> Result<()> {
        self.mutate(RpcCommand::SetLabel(SetLabel {
            entry_id: id.to_owned(),
            label: label.map(str::to_owned),
        }))
        .await?;
        Ok(())
    }
    /// Switches the model. Answers the `provider/id` the daemon applied and the warning the switch raised.
    pub async fn set_model(&self, selector: &str) -> Result<(String, Option<String>)> {
        let (provider, id) = selector
            .split_once('/')
            .ok_or_else(|| anyhow!("a model is `provider/id`, not {selector}"))?;
        if let Turns::Outside(session) = &self.turns {
            let warning = outside::held(session)?.set_model(selector).await?;
            self.refresh().await?;
            return Ok((format!("{}/{}", self.provider(), self.model_id()), warning));
        }
        let data = self
            .mutate(RpcCommand::SetModel(SetModel {
                provider: provider.to_owned(),
                model_id: id.to_owned(),
            }))
            .await?;
        let applied = match (data["provider"].as_str(), data["id"].as_str()) {
            (Some(provider), Some(id)) => format!("{provider}/{id}"),
            _ => return Err(anyhow!("set_model answered without the model it applied")),
        };
        Ok((applied, data["warning"].as_str().map(str::to_owned)))
    }
    /// Sets the level. Answers the level the daemon applied, clamped to the model, and the note its clamp
    /// raised. A daemon from before the reply answers no level, so the chat's own view names it.
    pub async fn set_thinking_level(
        &self,
        level: ThinkingLevel,
    ) -> Result<(ThinkingLevel, Option<String>)> {
        if let Turns::Outside(session) = &self.turns {
            let applied = outside::held(session)?.set_thinking_level(level)?;
            self.refresh().await?;
            return Ok(applied);
        }
        let data = self
            .mutate(RpcCommand::SetThinkingLevel(SetThinkingLevel { level }))
            .await?;
        let applied = data["level"]
            .as_str()
            .and_then(ThinkingLevel::from_name)
            .unwrap_or_else(|| self.thinking().1);
        Ok((applied, data["notice"].as_str().map(str::to_owned)))
    }
    pub async fn cycle_thinking_level(&self) -> Result<Option<ThinkingLevel>> {
        let data = self
            .mutate(RpcCommand::CycleThinkingLevel(CycleThinkingLevel {}))
            .await?;
        let _ = data;
        Ok(Some(self.thinking().1))
    }
    /// Starts [`ChatInner::cycle_thinking_level`] beside the caller's loop, so the caller keeps
    /// reading keys while the daemon answers and the mirror refreshes. Resolves to the same
    /// `Result<Option<ThinkingLevel>>` the async fn returns; the whole body, mirror refresh
    /// included, runs on the task.
    pub fn begin_cycle_thinking_level(
        self: &std::rc::Rc<Self>,
    ) -> tokio::task::JoinHandle<Result<Option<ThinkingLevel>>> {
        let chat = std::rc::Rc::clone(self);
        tokio::task::spawn_local(async move { chat.cycle_thinking_level().await })
    }
    pub async fn cycle_model(&self, direction: CycleDirection) -> Result<ModelCycle> {
        let data = self
            .rpc(RpcCommand::CycleModel(CycleModel { direction }))
            .await;
        match data {
            Ok(value) => {
                self.refresh().await?;
                let warning = value
                    .get("warning")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(ModelCycle::Switched { warning })
            }
            // A cycle that changed nothing is the daemon's error text; the caller shows it.
            Err(error) => Err(error),
        }
    }
    /// Starts [`ChatInner::cycle_model`] beside the caller's loop. Resolves to the same
    /// `Result<ModelCycle>`; the whole body, mirror refresh included, runs on the task.
    pub fn begin_cycle_model(
        self: &std::rc::Rc<Self>,
        direction: CycleDirection,
    ) -> tokio::task::JoinHandle<Result<ModelCycle>> {
        let chat = std::rc::Rc::clone(self);
        tokio::task::spawn_local(async move { chat.cycle_model(direction).await })
    }
    /// Drops from the daemon's queues the messages this chat queued: the ones in `only` by text and by
    /// id. A message another attached client queued stays. Answers once the daemon has answered: a
    /// refused clear is an error, and the caller restores its mirror only once this answers `Ok`. The
    /// answer is what the daemon dropped, by text and by id; a message the loop already ran is not among them.
    pub async fn clear_queued(&self, only: QueuedTexts) -> Result<QueuedTexts> {
        if let Turns::Outside(session) = &self.turns {
            let held = outside::held(session)?;
            let (steering, follow_up) = held.clear_queued(&only.steering, &only.follow_up);
            let (steering_ids, follow_up_ids) =
                held.clear_queued_ids(&only.steering_ids, &only.follow_up_ids);
            return Ok(QueuedTexts {
                steering,
                follow_up,
                steering_ids,
                follow_up_ids,
            });
        }
        let data = self
            .rpc(RpcCommand::ClearQueue(ClearQueue {
                only: Some(only.clone()),
            }))
            .await?;
        // An older daemon answers bare lists without `dropped`; the listing asked for is then the one taken.
        if !data.get("dropped").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(only);
        }
        let texts = |key: &str| -> Vec<String> {
            data.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        Ok(QueuedTexts {
            steering: texts("steering"),
            follow_up: texts("followUp"),
            steering_ids: texts("steeringIds"),
            follow_up_ids: texts("followUpIds"),
        })
    }
    /// Starts [`ChatInner::clear_queued`] beside the caller's loop, so the caller keeps
    /// reading keys while the daemon answers. Resolves to the same `Result<QueuedTexts>` the async fn
    /// returns.
    pub fn begin_clear_queued(
        self: &std::rc::Rc<Self>,
        only: QueuedTexts,
    ) -> tokio::task::JoinHandle<Result<QueuedTexts>> {
        let chat = std::rc::Rc::clone(self);
        tokio::task::spawn_local(async move { chat.clear_queued(only).await })
    }
    /// Turns the daemon's newest queued follow-up into a steering message. `false` when the model
    /// already took it, so the caller leaves its mirror alone.
    pub async fn promote_follow_up(&self) -> Result<bool> {
        if let Turns::Outside(session) = &self.turns { return Ok(outside::held(session)?.promote_follow_up()); }
        let data = self
            .rpc(RpcCommand::PromoteFollowUp(PromoteFollowUp {}))
            .await?;
        Ok(data
            .get("promoted")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
    /// Starts [`ChatInner::promote_follow_up`] beside the caller's loop. Resolves to the same
    /// `Result<bool>` the async fn returns.
    pub fn begin_promote_follow_up(
        self: &std::rc::Rc<Self>,
    ) -> tokio::task::JoinHandle<Result<bool>> {
        let chat = std::rc::Rc::clone(self);
        tokio::task::spawn_local(async move { chat.promote_follow_up().await })
    }
    /// The profile the daemon's session resolved.
    pub async fn profile_report(&self) -> Result<ProfileReport> {
        if matches!(self.turns, Turns::Outside(_)) && self.host.get().is_none() { bail!(super::DAEMON_AWAY); }
        Ok(serde_json::from_value(self.rpc(RpcCommand::GetProfile(GetProfile {})).await?)?)
    }
    /// Switches the daemon's session to profile `name`, then refreshes the mirror so the footer
    /// shows the model the profile's root row chose. `save` also writes `activeProfile` to the
    /// global settings file; without it the switch is this session's own. Returns the raw reply
    /// value so callers can distinguish a staged busy reply from an applied switch.
    pub async fn set_profile(&self, name: &str, save: bool) -> Result<Value> {
        self.mutate(RpcCommand::SetProfile(SetProfile {
            name: name.to_owned(),
            save,
        }))
        .await
    }
    pub async fn reload<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        let data = self.mutate(RpcCommand::Reload(Reload {})).await?;
        Ok(serde_json::from_value(data)?)
    }
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<RpcCompaction, CompactError> {
        if let Turns::Outside(session) = &self.turns {
            let failed = |error: anyhow::Error| CompactError::Failed(format!("{error:#}"));
            let outcome = outside::idle(session).map_err(failed)?.compact(custom_instructions, cancel).await?;
            self.refresh().await.map_err(failed)?;
            return Ok(outcome);
        }
        let command = RpcCommand::Compact(Compact {
            custom_instructions: custom_instructions.map(str::to_owned),
        });
        self.mutate_compaction(command, cancel).await
    }
    pub async fn handoff(
        &self,
        custom_instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<RpcHandoff, CompactError> {
        let command = RpcCommand::Handoff(Handoff {
            custom_instructions: custom_instructions.map(str::to_owned),
        });
        self.mutate_compaction(command, cancel).await
    }
    /// `mutate` for a compaction or handoff. When `cancel` fires while the daemon works, the daemon
    /// is told to stop and the request is still awaited: a summary saved before the cancel arrived
    /// is a success.
    async fn mutate_compaction<T: serde::de::DeserializeOwned>(
        &self,
        command: RpcCommand,
        cancel: &CancellationToken,
    ) -> Result<T, CompactError> {
        let failed = |error: anyhow::Error| CompactError::Failed(format!("{error:#}"));
        let mut running = std::pin::pin!(self.rpc(command));
        // Biased, so the request is queued before a token that already fired sends its cancel.
        let reply = tokio::select! {
            biased;
            reply = &mut running => reply,
            () = cancel.cancelled() => {
                if let Err(error) = self.cancel_beside().await {
                    self.send_warning(format!("the daemon was not told to cancel: {error:#}"));
                }
                running.await
            }
        };
        let data = reply.map_err(|error| match cancel.is_cancelled() {
            true => CompactError::Cancelled,
            false => match NothingToCompact::from_error_text(&format!("{error:#}")) {
                Some(reason) => CompactError::Nothing(reason),
                None => failed(error),
            },
        })?;
        self.refresh().await.map_err(failed)?;
        serde_json::from_value(data).map_err(|error| failed(error.into()))
    }
    /// Cancels this chat's session on a second connection: the daemon serves a cancel of this
    /// session on the chat's own connection only after the compaction. A chat on a peer machine
    /// dials that peer's daemon.
    async fn cancel_beside(&self) -> Result<()> {
        let session = self.session_id().ok_or_else(|| anyhow!("the chat has no session id"))?;
        let peer = self
            .peer
            .borrow()
            .as_ref()
            .map(|peer| (peer.addr.clone(), peer.token.clone()));
        if let Some((addr, token)) = peer {
            let cancelled = async {
                let mut client = TcpClient::connect(&addr).await?.host_token(token);
                client.cancel(Some(&session)).await
            };
            // Bounded as the peer dial is: a silent peer must not hold the chat.
            return match tokio::time::timeout(self.local.reattach_wait, cancelled).await {
                Ok(sent) => Ok(sent?),
                Err(_) => Err(anyhow!(
                    "the peer daemon at {addr} did not answer within {:?}",
                    self.local.reattach_wait
                )),
            };
        }
        let host = Host::connect(&self.socket, self.local.subscriber_queue_depth).await?;
        match host
            .call(Op::Cancel(commands::cancel::Cancel {
                session: Some(session),
            }))
            .await?
        {
            frank_rpc::protocol::ServerMsg::Ok { .. } => Ok(()),
            other => bail!("expected an ok reply, got {other:?}"),
        }
    }
    pub async fn run_extension_command(
        &self,
        name: &str,
        args: &str,
        _cancel: &CancellationToken,
    ) -> Result<frank_ext_wire::ext::CommandReply> {
        let data = self
            .rpc(RpcCommand::RunExtension(RunExtension {
                name: name.to_owned(),
                args: args.to_owned(),
            }))
            .await?;
        Ok(serde_json::from_value(data)?)
    }
    /// Runs `command` in the session's shell and streams each chunk of output to `on_chunk`.
    pub async fn run_bash(
        &self,
        command: &str,
        exclude_from_context: bool,
        on_chunk: &mut dyn FnMut(&str),
        cancel: &CancellationToken,
    ) -> Result<frank_session::session::entries::BashRun> {
        if let Turns::Outside(session) = &self.turns {
            // The port's run drops the chunks; the returned record carries the output the chat draws.
            let data = outside::idle(session)?.run_bash(command, exclude_from_context, cancel).await?;
            self.refresh().await?;
            return Ok(serde_json::from_value(data)?);
        }
        let line = RpcCommand::Bash(Bash {
            command: command.to_owned(),
            exclude_from_context: Some(exclude_from_context),
        });
        let host = self.host()?;
        let mut running = std::pin::pin!(self.rpc(line));
        let mut aborted = false;
        loop {
            tokio::select! {
                reply = &mut running => {
                    let data = reply?;
                    return Ok(serde_json::from_value(data)?);
                }
                // A fresh wait each pass: a chunk completes it, and an `async fn` future that is
                // polled again after it returned panics.
                broadcast = host.next_broadcast() => match broadcast {
                    Some(Broadcast::Chunk(text)) => on_chunk(&text),
                    Some(Broadcast::RefreshBuild) => self.send_build_refresh(),
                    Some(Broadcast::LookChanged) => self.send_look_reload(),
                    Some(Broadcast::Warning(text)) => self.send_warning(text),
                    Some(Broadcast::Reloading { .. }) => {}
                    None => return Err(anyhow!("the daemon closed the connection")),
                    Some(other) => self.parked.borrow_mut().push_back(other),
                },
                // A stop ends the daemon's run, which answers with its record (cancelled, no exit
                // code): the reply arm returns that, so a stopped command is not a failure.
                () = cancel.cancelled(), if !aborted => {
                    aborted = true;
                    let _ = self.rpc(RpcCommand::AbortBash(AbortBash {})).await;
                }
            }
        }
    }
    /// Starts a turn on `text` and reports every event to `on_event` until the turn ends.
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

    /// `send_images` for a prompt whose `source` the hooks read.
    pub async fn send_images_from(
        &self,
        source: PromptSource,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        match &self.turns {
            Turns::Daemon => { let prompt = RpcCommand::Prompt(self.submission(text, images, source)); self.turn(Some(prompt), cancel, on_event).await }
            Turns::Outside(session) => {
                let _sending = OutsideSend::new(&self.outside_sends);
                let outcome = {
                    let held = outside::held(session)?;
                    held.apply_plan_toggle().await?;
                    held.send(source, text, images, cancel, on_event).await
                };
                self.refresh().await?;
                outcome
            }
        }
    }
    pub async fn send(
        &self,
        text: &str,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        self.send_images(text, Vec::new(), cancel, on_event).await
    }
    /// One prompt carrying a fresh submission id, which the daemon echoes on `submitted` for the
    /// user message it lands as.
    fn submission(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        source: PromptSource,
    ) -> Prompt {
        Prompt {
            message: text.to_owned(),
            images,
            streaming_behavior: None,
            client_id: Some(self.mint_submission()),
            source,
        }
    }
    /// Queues `text` onto the running turn. Returns the submission id the row is retired by, the text
    /// as sent (what the chip and the restored input show), and the id the queue holds the message under
    /// (`None` from a daemon that names no id, whose queued row is then matched by its text).
    pub async fn steer_images(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        force: bool,
    ) -> Result<(String, String, Option<String>)> {
        self.begin_steer(text, images, force).await?
    }

    /// Starts the steer RPC beside the caller's loop, so the caller keeps reading keys while the
    /// daemon answers. The submission id is minted here, on the calling thread. Resolves to the id, the
    /// text as sent and the text the daemon queued, as `steer_images` returns them.
    pub fn begin_steer(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        force: bool,
    ) -> tokio::task::JoinHandle<Result<(String, String, Option<String>)>> {
        if let Turns::Outside(session) = &self.turns {
            let client_id = self.mint_submission();
            let queued = outside::held(session)
                .and_then(|held| held.steer_images(text, images, force, Some(client_id.as_str())))
                .map(|id| (client_id, text.to_owned(), Some(id)));
            return tokio::spawn(async move { queued });
        }
        let client_id = self.mint_submission();
        let command = RpcCommand::Steer(Steer {
            message: text.to_owned(),
            images,
            client_id: Some(client_id.clone()),
            force,
        });
        let caller = self.caller();
        let original = text.to_owned();
        tokio::spawn(async move {
            let caller = caller?;
            let value = serde_json::to_value(&command)?;
            let name = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("RpcCommand has no type tag"))?;
            let data = call_rpc(&caller, name, value.to_string()).await?;
            let queued = data.get("id").and_then(Value::as_str).map(str::to_owned);
            Ok((client_id, original, queued))
        })
    }
    /// The approval tickets the attached daemon holds for this chat's session, after `call`. `List` reads them;
    /// `Resolve` answers one and returns the list it left.
    pub async fn approvals(&self, call: frank_rpc::commands::approvals::ApprovalsCall) -> Result<Vec<frank_rpc::commands::approvals::ApprovalRow>> {
        let caller = self.approvals_caller()?;
        approvals_on(&caller, call).await
    }
    pub async fn steer(&self, text: &str) -> Result<(String, String, Option<String>)> {
        self.steer_images(text, Vec::new(), false).await
    }
    /// Queues `text` as a follow-up, which starts another run once this reply would end. Returns the
    /// text as sent and the id the queue holds it under (`None` from a daemon that names no id).
    pub async fn follow_up_images(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
    ) -> Result<(String, Option<String>)> {
        if let Turns::Outside(session) = &self.turns {
            let id = outside::held(session)?.follow_up_images(text, images)?;
            return Ok((text.to_owned(), Some(id)));
        }
        let data = self
            .rpc(RpcCommand::FollowUp(FollowUp {
                message: text.to_owned(),
                images,
            }))
            .await?;
        let id = data.get("id").and_then(Value::as_str).map(str::to_owned);
        Ok((text.to_owned(), id))
    }
    /// Starts [`ChatInner::follow_up_images`] beside the caller's loop, so the caller keeps
    /// reading keys while the daemon answers. Resolves to the same `Result<(String, Option<String>)>` the
    /// async fn returns.
    pub fn begin_follow_up_images(
        self: &std::rc::Rc<Self>,
        text: &str,
        images: Vec<frank_types::ImageContent>,
    ) -> tokio::task::JoinHandle<Result<(String, Option<String>)>> {
        let chat = std::rc::Rc::clone(self);
        let text = text.to_owned();
        tokio::task::spawn_local(async move { chat.follow_up_images(&text, images).await })
    }
    pub async fn follow_up(&self, text: &str) -> Result<(String, Option<String>)> {
        self.follow_up_images(text, Vec::new()).await
    }
    /// Sends `text` to the hub agent `to` from the daemon's hub for this session's project, or to
    /// another daemon session of that name. The answer is one receipt per recipient.
    pub async fn send_mail(&self, to: &str, text: &str) -> Result<Vec<MsgReceipt>> {
        self.ensure_host().await?;
        match self
            .host()?
            .call(Op::Msg(commands::msg::Msg {
                to: to.to_owned(),
                text: text.to_owned(),
                urgent: false,
                lane: None,
                cwd: None,
            }))
            .await?
        {
            frank_rpc::protocol::ServerMsg::Receipts { receipts, .. } => Ok(receipts),
            frank_rpc::protocol::ServerMsg::Error { message, .. } => bail!("{message}"),
            _ => bail!("the hub sent an unexpected reply to the message"),
        }
    }
}

/// The approval tickets the daemon holds for the session `caller` is bound to, after `call`. `List`
/// reads them; `Resolve` answers one and returns the list it left. The caller stays on the connection
/// it came from, so a task beside the loop cannot reach a daemon the chat attached to later.
pub async fn approvals_on(
    caller: &frank_rpc::host::Caller,
    call: frank_rpc::commands::approvals::ApprovalsCall,
) -> Result<Vec<frank_rpc::commands::approvals::ApprovalRow>> {
    let op = frank_rpc::commands::entries::Op::Approvals(frank_rpc::commands::approvals::Approvals { session: None, call });
    match caller.call(op).await.map_err(|error| anyhow!("{error}"))? {
        frank_rpc::protocol::ServerMsg::Approvals { tickets, .. } => Ok(tickets),
        frank_rpc::protocol::ServerMsg::Error { message, .. } => Err(anyhow!(message)),
        _ => Err(anyhow!("the daemon answered approvals with another message")),
    }
}

/// What `/clone` wrote, as the daemon reported it.
pub enum CloneOutcome {
    /// An idle clone: the chat is on the copy, with or without a file.
    Switched,
    /// A copy made beside a running reply; the chat stays on its session.
    Beside,
    /// A busy copy with no file, so nothing was written.
    Nothing,
}

/// The picker's search answer: the session files whose metadata or indexed text matched.
#[derive(Debug, Clone, Deserialize)]
pub struct SessionSearchReply {
    pub query: String,
    pub paths: Vec<PathBuf>,
    pub indexed: bool,
    /// The index still has session files to read, so the paths may miss some.
    #[serde(rename = "catchingUp", default)]
    pub catching_up: bool,
}

/// One message line of a session preview.
#[derive(Debug, Clone, Deserialize)]
pub struct PreviewLine {
    pub role: String,
    pub text: String,
}

/// The picker's preview answer: the session's last messages, and the line the search matched.
#[derive(Debug, Clone, Deserialize)]
pub struct SessionPreviewReply {
    pub path: PathBuf,
    pub lines: Vec<PreviewLine>,
    pub hit: Option<PreviewLine>,
}

fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("the session path is not UTF-8: {}", path.display()))
}

/// Whether the daemon applied a switch now. A reply that says `applied: false` deferred it to the next message.
fn applied_now(data: &Value) -> bool {
    data.get("applied").and_then(Value::as_bool) != Some(false)
}

fn seqs(data: &Value, key: &str) -> Vec<usize> {
    data.get(key)
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|seq| seq.as_u64().map(|seq| seq as usize))
                .collect()
        })
        .unwrap_or_default()
}
