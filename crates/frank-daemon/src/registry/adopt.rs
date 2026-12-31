//! Opening a session's chat: a new one a client asked for, or one a descriptor already describes.
//!
//! Opening is the only way a chat comes into the daemon, so this is the one place that decides
//! what a session's project, model and session file are. A descriptor is written once the chat
//! exists, because the chat is what chose the session id and the file it saves to; a session that
//! saves nothing gets no descriptor, so a restart forgets it rather than recovering a session with
//! no transcript.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/adopt.rs` and `registry/entry.rs` at
//! b134a9536 for the adoption path. Reshaped: adoption builds one `Chat` on the daemon's own
//! thread with `Chat::new_in`, rather than spawning a run engine, and the durable write follows
//! the chat instead of preceding it, because the id the descriptor is keyed by is the chat's.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Context;
use frank_agent::pending_approval;
use frank_agent::safety_gate::ApprovalNotice;
use frank_runtime::SocketLanes;
use frank_lanes::children::LaneSpawner;
use frank_runtime::overrides::{ChatChoices, RunOverrides};
use frank_runtime::runtime::setup::{Setup, names_session_file, refuse_held_session_id, session_dir};
use frank_runtime::runtime::{Chat, SessionFlags};
use frank_session::session::{SessionManager, store_caps::{lease_held_elsewhere, lease_holder, lease_is_live}};
/// Whether the lease on `path` outlived its chat: live here, and no held or lane chat writes the file.
/// A chat built on such a file is installed, or the leftover holder would keep it from writing.
fn orphaned_lease(registry: &Registry, path: &Path, except_id: Option<&str>) -> bool {
    lease_is_live(path) && registry.open_writer(path, except_id).is_none() && registry.lane_holding_file(path).is_none()
}
use frank_tools_lanes::tools::ask::AskRequest;
use frank_rpc::commands::open::{McpServerSpec, OpenRequest};
use frank_rpc::protocol::Target;
use frank_settings::daemon::DaemonSettings;
use frank_theme::chat_theme;
use frank_types::ApprovalMode;
use frank_types::ThinkingLevel;
use frank_types::now_ms;
use tokio::sync::mpsc::UnboundedReceiver;

use std::cell::RefCell;
use std::collections::HashMap;

use super::carry::resume_modes;
use super::entry::ApprovalOwner;
use super::restore::apply_thinking;
use super::{Registry, Resolved, SessionEntry};
use crate::descriptor::{Descriptor, VERSION};
use crate::lanes::{DaemonLanes, LaneRuntime};
use crate::run_cwd;

/// Counts, in `Registry::loading`, the adopts building each session's chat. A count, not a flag, so one
/// adopt's exit does not unprotect an overlapping adopt of the same session. Each guard gives back its
/// own count on every exit, including a future dropped mid-load.
pub(super) struct Loading<'a> {
    counts: &'a RefCell<HashMap<String, usize>>,
    id: String,
}

impl<'a> Loading<'a> {
    pub(super) fn begin(counts: &'a RefCell<HashMap<String, usize>>, id: &str) -> Self {
        *counts.borrow_mut().entry(id.to_owned()).or_insert(0) += 1;
        Self {
            counts,
            id: id.to_owned(),
        }
    }
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        let mut counts = self.counts.borrow_mut();
        if let Some(count) = counts.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.id);
            }
        }
    }
}

use super::most_recent_first;
use super::print_profile::leave_print_profile;

/// A held chat keeps the editor's MCP servers it opened with, and they cannot change on a live chat.
/// An empty list, or the list the chat has, reattaches as before; any other non-empty list is refused.
fn held_servers_match(chat: &Chat, mcp_servers: &[McpServerSpec]) -> anyhow::Result<()> {
    if mcp_servers.is_empty() || chat.editor_mcp_servers() == mcp_servers {
        return Ok(());
    }
    anyhow::bail!("ACP-provided MCP servers cannot change on a session that is already open: it keeps the servers it opened with")
}

impl Registry {
    /// The entry's chat, opened on the first touch. A loaded session needs no adoption, and a
    /// session whose project is gone reports the path instead of running somewhere else.
    pub async fn adopt(
        &self,
        entry: &Rc<SessionEntry>,
        thinking: Option<ThinkingLevel>,
        approval_mode: Option<ApprovalMode>,
        trust: Option<bool>,
        profile: Option<&str>,
        print: bool,
        mcp_servers: &[McpServerSpec],
    ) -> anyhow::Result<Rc<Chat>> {
        entry.wait_turn_reload().await;
        if let Some(chat) = entry.chat() {
            held_servers_match(&chat, mcp_servers)?;
            return Ok(chat);
        }
        // An idle compaction gives the chat up for the client that opens the session, as it does
        // for a command or a message, so the open is answered instead of refused busy. Its end
        // delivers any steers held during it, since an open carries no message of its own.
        entry.yield_idle_compaction_for_open().await;
        // A command holds the chat it took out (a `!` run, a compaction, a reload being applied):
        // loading the file again would put a second chat on it. Refuse it as busy and open nothing.
        if entry.chat_out() {
            anyhow::bail!("session is busy: a command holds its chat");
        }
        let descriptor = entry.descriptor().clone();
        let file = descriptor.session_file.clone();
        // Held until this returns. A waiter finds the first build's chat on the entry, or in the checks below.
        let _reserved = match file.as_deref() {
            Some(file) => Some(self.reserve_file(file).await),
            None => None,
        };
        if let Some(chat) = entry.chat() {
            held_servers_match(&chat, mcp_servers)?;
            return Ok(chat);
        }
        if entry.chat_out() {
            anyhow::bail!("session is busy: a command holds its chat");
        }
        // A file has one writer: another held session with a chat on this file keeps it. A client that names this
        // session joins that chat in `open_request`; any other caller is refused, not given a second chat.
        if let Some(file) = file.as_deref()
            && self.open_writer(file, Some(entry.id())).is_some()
        {
            anyhow::bail!("session is busy: its file is open in another session's chat");
        }
        // A held file with a descriptor id reopens claimed under that id, so an unwritten file keeps the id the client holds. Without an id, or without a file, the open is as before.
        let claimed = file
            .as_deref()
            .and_then(Path::to_str)
            .filter(|_| !descriptor.id.is_empty())
            .map(|path| (path, descriptor.id.as_str()));
        let session = file.as_deref().and_then(Path::to_str).filter(|_| claimed.is_none());
        let model = Some(descriptor.model.as_str()).filter(|model| !model.is_empty());
        // A recorded `--approve` gives way to a `no` stored for the project: a reload gives no right the
        // person has taken away.
        let recorded_trust = recorded_trust(self.lanes.agent_dir(), &descriptor)?;
        let install = file.as_deref().is_some_and(|file| orphaned_lease(self, file, None));
        let _loading = Loading::begin(&self.loading, entry.id());
        let (chat, warnings, asks, notices) = open_chat(
            Open {
                cwd: &descriptor.cwd,
                model,
                thinking,
                approval_mode,
                profile: profile.or(descriptor.profile.as_deref()),
                print,
                enabled_models: descriptor.choices.enabled_models.as_deref(),
                no_context_files: descriptor.choices.no_context_files,
                no_skills: descriptor.choices.no_skills,
                no_prompt_templates: descriptor.choices.no_prompt_templates,
                no_themes: false,
                no_extensions: descriptor.choices.no_extensions,
                no_mcp: descriptor.choices.no_mcp,
                offline: descriptor.offline,
                mcp_servers,
                session,
                claimed,
                no_session: file.is_none(),
                continue_recent: false,
                trust: trust.or(recorded_trust),
                session_dir: None,
                session_id: None,
                name: None,
                install,
                restored: Some(&descriptor.choices),
            },
            &self.lanes,
        )
        .await?;
        // A command can take the chat, or another chat can move onto the file without reserving
        // it (`/resume`). Check after each wait before installing the lease or publishing the chat.
        let held = || -> anyhow::Result<Option<Rc<Chat>>> {
            if let Some(held) = entry.chat() {
                held_servers_match(&held, mcp_servers)?;
                return Ok(Some(held));
            }
            if entry.chat_out() {
                anyhow::bail!("session is busy: a command holds its chat");
            }
            // This entry has no chat, so also check a writer that replaced it under the same id.
            if let Some(file) = file.as_deref()
                && self.open_writer(file, None).is_some()
            {
                anyhow::bail!("session is busy: its file is open in another session's chat");
            }
            Ok(None)
        };
        if let Some(held) = held()? {
            return Ok(held);
        }
        chat.install_session();
        // Restoring queued inputs can append to the journal. Take the snapshot after that, but
        // keep the chat private and the file reserved until the readopt can finish in one poll.
        entry.restore_queued(&chat);
        let chat = Rc::new(chat);
        let readopt = chat.prepare_readopt_children().await;
        if let Some(held) = held()? {
            return Ok(held);
        }
        if !descriptor.id.is_empty() {
            chat.adopt_jobs_journal(&self.lanes.session_journal_path(&descriptor.id));
        }
        entry.put_shared(Rc::clone(&chat));
        entry.put_attach_warnings(warnings);
        // Keep reporting a readopt error after putting the chat and its restored queues on the entry.
        readopt?();
        entry.put_asks(asks);
        watch_approvals(entry, notices);
        entry.touch(now_ms());
        self.persist_checked(entry)?;
        Ok(chat)
    }

    /// The entry a client that names `entry` attaches to. When `entry` is not loaded and another held session with a
    /// chat writes its file, that session is the one a client joins, since a file has one writer.
    pub fn joined_writer(&self, entry: Rc<SessionEntry>) -> Rc<SessionEntry> {
        if entry.loaded() || entry.chat_out() {
            return entry;
        }
        let Some(file) = entry.descriptor().session_file.clone() else {
            return entry;
        };
        match self.open_writer(&file, Some(entry.id())) {
            Some(holder) => holder,
            None => entry,
        }
    }

    /// The session a client asked for: a new one in `request.cwd`, the most recently used one, or
    /// the one `request.target` names. The entry comes back loaded.
    pub async fn open_request(
        &self,
        request: &OpenRequest,
    ) -> Result<Rc<SessionEntry>, OpenFailed> {
        let entry = match &request.target {
            Target::Continue if !request.no_session => match self.most_recent_in(&request.cwd) {
                Some(entry) => entry,
                None => self.open_from_file(request, None).await?,
            },
            // A `--no-session` open has nothing to continue: it gets its own chat in memory.
            Target::New | Target::Continue => {
                // `--session-id` opens the file that already has that id.
                let file = match request.session_id.as_deref() {
                    Some(id) => {
                        // The settings load and header scan block, so they run off the daemon loop.
                        let (cwd, flag) = (request.cwd.clone(), request.session_dir.clone());
                        let (trust, id) = (request.trust, id.to_string());
                        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<PathBuf>> {
                            sessions_dir(&cwd, trust, flag.as_deref()).map(|dir| id_file(&dir, &id))
                        })
                        .await
                        .map_err(|error| OpenFailed::Refused(error.into()))?
                        .map_err(OpenFailed::Refused)?
                    }
                    None => None,
                };
                let _reserved = match file.as_deref() {
                    Some(file) => Some(self.reserve_file(file).await),
                    None => None,
                };
                match self.held_new(request)? {
                Some(entry) => {
                    self.join_held(&entry, request)?;
                    entry
                }
                None => {
                    if request.interactive
                        && !request.no_session
                        && let Some(entry) = self
                            .live_interactive(&request.cwd, request.trust)
                            .map_err(OpenFailed::Refused)?
                    {
                        self.join_held(&entry, request)?;
                        return Ok(entry);
                    }
                    self.refuse_lane_file(None, file.as_deref()).map_err(OpenFailed::Refused)?;
                    let (chat, warnings, asks, notices) = open_chat(
                        Open {
                            cwd: &request.cwd,
                            model: request.model.as_deref(),
                            continue_recent: false,
                            claimed: None,
                            thinking: request.thinking,
                            approval_mode: request.approval_mode,
                            profile: request.profile.as_deref(),
                            enabled_models: request.enabled_models.as_deref(),
                            no_context_files: request.no_context_files,
                            no_skills: request.no_skills,
                            no_prompt_templates: request.no_prompt_templates,
                            no_themes: request.no_themes,
                            no_extensions: request.no_extensions,
                            no_mcp: request.no_mcp,
                            offline: request.offline,
                            mcp_servers: &request.mcp_servers,
                            print: false,
                            session: None,
                            no_session: request.no_session,
                            trust: request.trust,
                            session_dir: request.session_dir.as_deref(),
                            session_id: request.session_id.as_deref(),
                            name: request.name.as_deref(),
                            install: false,
                            restored: None,
                        },
                        &self.lanes,
                    )
                    .await
                    .map_err(OpenFailed::Refused)?;
                    // A session of this id may have been held while the chat was being built: join it
                    // in scope, refuse it out of scope, rather than park a second chat under the id.
                    let held = match self.held_new(request)? {
                        Some(entry) => Some(entry),
                        None => self.held_for(&chat, false),
                    };
                    if let Some(entry) = held {
                        self.join_held(&entry, request)?;
                        entry
                    } else {
                        self.install(chat, warnings, asks, notices, &request.cwd)
                            .map_err(OpenFailed::Refused)?
                    }
                }
            }}
            Target::Id { id } => match self.resolve(id) {
                Some(Resolved::Session(entry)) => entry,
                Some(Resolved::Root(root)) => {
                    return self
                        .open_root(&root.label, request.trust)
                        .await
                        .map_err(OpenFailed::Refused);
                }
                Some(Resolved::SharedTitle(shared)) => {
                    return Err(OpenFailed::Refused(anyhow::anyhow!("{shared}")));
                }
                None => self.open_from_file(request, Some(id)).await?,
            },
            Target::Path { path } => {
                let file =
                    frank_fs::path_utils::resolve_to_cwd(&path.to_string_lossy(), &request.cwd)
                        .map_err(OpenFailed::Refused)?;
                let session = file.to_str().ok_or_else(|| {
                    OpenFailed::Refused(anyhow::anyhow!(
                        "session path {} is not UTF-8",
                        file.display()
                    ))
                })?;
                self.open_from_file(request, Some(session)).await?
            }
            Target::Carry { lines, state } => {
                Box::pin(self.open_carried(request, lines, state)).await.map_err(OpenFailed::Refused)?
            }
        };
        let entry = self.joined_writer(entry);
        self.adopt(&entry, request.thinking, request.approval_mode, request.trust, request.profile.as_deref(), false, &request.mcp_servers).await.map_err(OpenFailed::Refused)?;
        if request.interactive && request.profile.is_none() {
            leave_print_profile(&entry, &request.cwd, request.trust).map_err(OpenFailed::Refused)?;
        }
        apply_thinking(&entry, request.thinking).map_err(OpenFailed::Refused)?;
        if let Target::Carry { state, .. } = &request.target {
            Box::pin(resume_modes(&entry, state)).await.map_err(OpenFailed::Refused)?;
            self.persist(&entry);
        }
        Ok(entry)
    }

    /// Opens a session the daemon has not loaded. `session` is a session file path, or an id the
    /// request's session directory is searched for, as `--session` takes either; `None` takes the
    /// newest session file in that directory, or starts a new session when it holds none, as `-c`
    /// does. The chat opens without the name. A session the daemon already holds keeps its entry,
    /// since a second chat on its file would fork the transcript; the name goes to the held chat
    /// instead.
    pub(super) async fn open_from_file(
        &self,
        request: &OpenRequest,
        session: Option<&str>,
    ) -> Result<Rc<SessionEntry>, OpenFailed> {
        // An outside chat holding the file's lease wins over a stale daemon entry for it, so refuse before the join.
        // A lease live in this process is this daemon's, which the join below answers as before.
        if let Some(path) = session.map(Path::new).filter(|path| !lease_is_live(path) && lease_held_elsewhere(path))
            && let Some(pid) = lease_holder(path)
        {
            return Err(OpenFailed::Refused(anyhow::anyhow!(
                "session held by an outside chat (pid {pid})"
            )));
        }
        // The file `open_chat` will open, reserved until the chat on it is installed.
        let file = match session {
            Some(name) if names_session_file(name) => Some(
                frank_fs::path_utils::resolve_to_cwd(name, &request.cwd).map_err(OpenFailed::Refused)?,
            ),
            _ => {
                let dir = sessions_dir(&request.cwd, request.trust, request.session_dir.as_deref())
                    .map_err(OpenFailed::Refused)?;
                match (session, request.session_id.as_deref()) {
                    (Some(id), _) => SessionManager::find_by_id(&dir, id),
                    (None, Some(id)) => id_file(&dir, id),
                    (None, None) => SessionManager::continue_target(&dir),
                }
            }
        };
        let _reserved = match file.as_deref() {
            Some(file) => Some(self.reserve_file(file).await),
            None => None,
        };
        // A session the daemon already runs owns its transcript, so the open joins that session.
        // Building a chat over its file first would append this open's profile and model rows to a
        // live session and leave them there once the chat is discovered to be a second one.
        // A continue open still loads an unloaded entry itself, with the request's flags.
        if let Some(entry) = file
            .as_deref()
            .and_then(|file| self.held_at_file(file))
            .filter(|entry| session.is_some() || entry.loaded())
        {
            self.join_held(&entry, request)?;
            return Ok(entry);
        }
        self.refuse_lane_file(session, file.as_deref()).map_err(OpenFailed::Refused)?;
        // A lease live here (a surviving journal clone) falls through to `open_chat`'s in-process join; any other holder, unreadable included, refuses closed.
        if let Some(path) = session.map(Path::new).filter(|path| !lease_is_live(path) && lease_held_elsewhere(path)) {
            return Err(OpenFailed::Refused(match lease_holder(path) { Some(pid) => anyhow::anyhow!("session held by an outside chat (pid {pid})"), None => anyhow::anyhow!("session held by an outside chat") }));
        }
        if session.is_none() {
            self.refuse_continue_held(request)?;
        }
        // A session reopened keeps the choices its saved descriptor recorded, looked up by the full id in its transcript.
        let saved = match file.as_deref().and_then(frank_session::session::store::read_header) {
            Some(header) => self.descriptors.load(&header.id).map_err(|error| OpenFailed::Refused(error.into()))?,
            None => None,
        };
        // Saved trust follows only the project it was recorded for: a reopen from another cwd gets none of it.
        let recorded_trust = match saved.as_ref().filter(|descriptor| descriptor.cwd == request.cwd) {
            Some(descriptor) => recorded_trust(self.lanes.agent_dir(), descriptor).map_err(OpenFailed::Refused)?,
            None => None,
        };
        let install = file.as_deref().is_some_and(|file| orphaned_lease(self, file, None));
        let (chat, warnings, asks, notices) = open_chat(
            Open {
                install,
                cwd: &request.cwd,
                model: request.model.as_deref(),
                thinking: request.thinking,
                approval_mode: request.approval_mode,
                profile: request.profile.as_deref(),
                enabled_models: request.enabled_models.as_deref().or(saved.as_ref().and_then(|descriptor| descriptor.choices.enabled_models.as_deref())),
                no_context_files: request.no_context_files || saved.as_ref().is_some_and(|descriptor| descriptor.choices.no_context_files),
                no_skills: request.no_skills || saved.as_ref().is_some_and(|descriptor| descriptor.choices.no_skills),
                no_prompt_templates: request.no_prompt_templates || saved.as_ref().is_some_and(|descriptor| descriptor.choices.no_prompt_templates),
                no_themes: request.no_themes,
                no_extensions: request.no_extensions || saved.as_ref().is_some_and(|descriptor| descriptor.choices.no_extensions),
                no_mcp: request.no_mcp || saved.as_ref().is_some_and(|descriptor| descriptor.choices.no_mcp),
                offline: request.offline,
                mcp_servers: &request.mcp_servers,
                print: false,
                session,
                continue_recent: session.is_none(),
                claimed: None,
                no_session: false,
                trust: request.trust.or(recorded_trust),
                session_dir: request.session_dir.as_deref(),
                session_id: request.session_id.as_deref(),
                name: None,
                restored: saved.as_ref().map(|descriptor| &descriptor.choices),
            },
            &self.lanes,
        )
        .await
        .map_err(OpenFailed::Refused)?;
        let Some(entry) = self.held_for(&chat, true) else {
            if let Some(name) = request.name.as_deref() {
                chat.set_session_title(name).map_err(OpenFailed::Refused)?;
            }
            return self
                .install(chat, warnings, asks, notices, &request.cwd)
                .map_err(OpenFailed::Refused);
        };
        let loaded = entry.loaded();
        let chat = match entry.chat() {
            Some(held) => {
                drop(chat);
                held
            }
            None => {
                // A `!` run can take the chat during the build; the chat just built is dropped on return.
                if entry.chat_out() {
                    return Err(OpenFailed::Refused(anyhow::anyhow!(
                        "session is busy: a command holds its chat"
                    )));
                }
                entry.put_asks(asks);
                watch_approvals(&entry, notices);
                { chat.install_session(); Rc::new(chat) }
            }
        };
        let name = request.name.as_deref().filter(|_| !entry.turn_active());
        if let Some(name) = name {
            chat.set_session_title(name).map_err(OpenFailed::Refused)?;
            let mut descriptor = entry.descriptor().clone();
            descriptor.title = super::title_for(&chat, None).map_err(OpenFailed::Refused)?;
            entry.reset_descriptor(descriptor);
        }
        if !loaded {
            entry.put_shared(Rc::clone(&chat));
            entry.put_attach_warnings(warnings);
            entry.restore_queued(&chat);
            chat.readopt_children().map_err(OpenFailed::Refused)?;
            entry.touch(now_ms());
        }
        if !loaded || name.is_some() {
            self.persist_checked(&entry)
                .map_err(|error| OpenFailed::Refused(error.into()))?;
        }
        Ok(entry)
    }

    /// The held session a `--session-id` names, joined when it is in scope: the same project, and
    /// saved in the session directory the request resolves to, or with no file yet. A held session of
    /// that id outside the scope refuses the open, since the daemon holds one session per id.
    fn held_new(&self, request: &OpenRequest) -> Result<Option<Rc<SessionEntry>>, OpenFailed> {
        let Some(id) = request.session_id.as_deref() else {
            return Ok(None);
        };
        let Some(entry) = self.session(id) else {
            return Ok(None);
        };
        let descriptor = entry.descriptor().clone();
        let dir = sessions_dir(&request.cwd, request.trust, request.session_dir.as_deref())
            .map_err(OpenFailed::Refused)?;
        refuse_held_session_id(
            id,
            &descriptor.cwd,
            descriptor.session_file.as_deref(),
            &request.cwd,
            &dir,
        )
        .map_err(OpenFailed::Refused)?;
        Ok(Some(entry))
    }

    /// The live interactive root chat of `cwd`'s project, which a new interactive open attaches to: a
    /// loaded held session with an interactive client, outside print profile. Two live chats on one
    /// project would trample each other's work, so the most recently used one is the one joined and any
    /// other is ended by `end_for_attach`, which logs it.
    fn live_interactive(
        &self,
        cwd: &Path,
        trust: Option<bool>,
    ) -> anyhow::Result<Option<Rc<SessionEntry>>> {
        let setup = Setup::load_quiet_in(cwd.to_path_buf(), trust)?;
        let print_profile = setup.loaded.settings.print_profile.as_str();
        let mut live = Vec::new();
        for entry in self.held_unordered() {
            // A `--no-session` chat has no file: joining it would leave the joiner unsaved.
            if !entry.loaded() || entry.attached_interactive() == 0 || entry.descriptor().session_file.is_none() {
                continue;
            }
            if entry
                .chat()
                .is_some_and(|chat| chat.profile_override().as_deref() == Some(print_profile))
            {
                continue;
            }
            let held_cwd = entry.descriptor().cwd.clone();
            let same_project = match (std::fs::canonicalize(&held_cwd), std::fs::canonicalize(cwd)) {
                (Ok(held), Ok(wanted)) => held == wanted,
                _ => held_cwd == cwd,
            };
            if same_project {
                live.push(entry);
            }
        }
        let mut live = most_recent_first(live).into_iter();
        let Some(owner) = live.next() else {
            return Ok(None);
        };
        for other in live {
            end_for_attach(&other, owner.id());
        }
        Ok(Some(owner))
    }

    /// A running lane's chat writes its transcript and is not a registry session, so no held-session join
    /// finds it. Refuses before a chat is built over `file`, or over the session `name` names, since
    /// building one would append this open's rows to the lane's transcript.
    pub(super) fn refuse_lane_file(&self, name: Option<&str>, file: Option<&Path>) -> anyhow::Result<()> {
        let lane = file.and_then(|file| self.lane_holding_file(file)).or_else(|| {
            name.and_then(|name| {
                self.lane_holding_file(Path::new(name))
                    .or_else(|| self.lane_holding_id(name))
            })
        });
        if let Some(lane) = lane {
            anyhow::bail!("session file is held by lane {lane}; refusing a second chat");
        }
        Ok(())
    }

    /// A continue open takes the newest session file in the session directory. When a command holds
    /// that file's chat, refuse before a chat is built on it: building one appends this open's model
    /// and thinking rows to the live transcript.
    fn refuse_continue_held(&self, request: &OpenRequest) -> Result<(), OpenFailed> {
        let dir = sessions_dir(&request.cwd, request.trust, request.session_dir.as_deref())
            .map_err(OpenFailed::Refused)?;
        let Some(newest) = SessionManager::continue_target(&dir) else {
            return Ok(());
        };
        // Not a repeat of `refuse_lane_file`: the newest file may have changed while the open waited for the reservation.
        if let Some(lane) = self.lane_holding_file(&newest) {
            return Err(OpenFailed::Refused(anyhow::anyhow!(
                "session file is held by lane {lane}; refusing a second chat"
            )));
        }
        match self.held_at_file(&newest) {
            Some(entry) if entry.chat_out() => Err(OpenFailed::Refused(anyhow::anyhow!(
                "session is busy: a command holds its chat"
            ))),
            _ => Ok(()),
        }
    }

    /// Joins a session the daemon already holds: the request's name goes to the held chat, unless
    /// its turn runs. The held chat is not reopened.
    fn join_held(&self, entry: &Rc<SessionEntry>, request: &OpenRequest) -> Result<(), OpenFailed> {
        if let Some(name) = request.name.as_deref().filter(|_| !entry.turn_active())
            && let Some(chat) = entry.chat()
        {
            chat.set_session_title(name).map_err(OpenFailed::Refused)?;
            let mut descriptor = entry.descriptor().clone();
            descriptor.title = super::title_for(&chat, None).map_err(OpenFailed::Refused)?;
            entry.reset_descriptor(descriptor);
            self.persist_checked(entry)
                .map_err(|error| OpenFailed::Refused(error.into()))?;
        }
        Ok(())
    }

    /// Open the session a root names. A root with `session` set reopens that id; one without
    /// opens a new session in the root's project. The session's own descriptor records the
    /// project, so the root is only the way in.
    pub async fn open_root(
        &self,
        label: &str,
        trust: Option<bool>,
    ) -> anyhow::Result<Rc<SessionEntry>> {
        self.open_root_for(label, trust, None).await
    }

    pub(super) async fn open_root_for(
        &self,
        label: &str,
        trust: Option<bool>,
        profile: Option<&str>,
    ) -> anyhow::Result<Rc<SessionEntry>> {
        let entry = self.open_root_session(label, trust, profile).await?;
        let id = entry.id().to_owned();
        let recorded = self.roots().get(label).and_then(|spec| spec.session_id.clone());
        if recorded.as_deref() != Some(id.as_str()) {
            // `open_root_session` can join a live chat in this folder whose id differs from the
            // root's placeholder id; publish and reopen the session it actually opened.
            let roots_path = self.roots_path.clone();
            let label = label.to_owned();
            let session_id = id.clone();
            let fresh = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let _lock = frank_config::roots::lock_roots(&roots_path)?;
                let mut fresh = frank_config::roots::RootRegistry::load(&roots_path)?;
                fresh.set_session_id(&label, &session_id)?;
                fresh.save(&roots_path)?;
                Ok(fresh)
            })
            .await
            .context("root session id update task failed")??;
            *self.roots.borrow_mut() = fresh;
        }
        Ok(entry)
    }

    async fn open_root_session(
        &self,
        label: &str,
        trust: Option<bool>,
        profile: Option<&str>,
    ) -> anyhow::Result<Rc<SessionEntry>> {
        let Some(root) = self.roots().get(label).cloned() else {
            anyhow::bail!("no root named {label}");
        };
        // A held session is joined before any settings load: a broken settings file in the root's
        // project must not refuse attaching to a running session.
        if let Some(entry) = root.session_id.as_deref().and_then(|id| self.session(id)) {
            let entry = self.joined_writer(entry);
            self.adopt(&entry, None, None, trust, profile, false, &[]).await?;
            self.apply_root_profile(&entry, profile)?;
            return Ok(entry);
        }
        let file = match root.session_id.as_deref() {
            Some(id) => id_file(&sessions_dir(&root.cwd, trust, None)?, id),
            None => None,
        };
        let reserved = match file.as_deref() {
            Some(file) => Some(self.reserve_file(file).await),
            None => None,
        };
        // A second attach of the same root must join the session the daemon already holds.
        // Building another chat on that file forks the transcript and park replaces the live entry.
        let held = match root.session_id.as_deref().and_then(|id| self.session(id)) {
            Some(entry) => Some(self.joined_writer(entry)),
            None => self.live_interactive(&root.cwd, trust)?,
        };
        if let Some(entry) = held {
            drop(reserved); // `adopt` reserves the file itself
            self.adopt(&entry, None, None, trust, profile, false, &[]).await?;
            self.apply_root_profile(&entry, profile)?;
            return Ok(entry);
        }
        self.refuse_lane_file(None, file.as_deref())?;
        let open = Open {
            cwd: &root.cwd,
            model: None,
            thinking: None,
            approval_mode: None,
            profile: profile.or(Some(root.profile.as_str())),
            enabled_models: None,
            no_context_files: false,
            no_skills: false,
            no_prompt_templates: false,
            no_themes: false,
            no_extensions: false,
            no_mcp: false,
            offline: false,
            mcp_servers: &[],
            print: false,
            session: None,
            no_session: false,
            continue_recent: false,
            claimed: None,
            trust,
            session_dir: None,
            session_id: root.session_id.as_deref(),
            name: None,
            install: false,
            restored: None,
        };
        let (chat, warnings, asks, notices) = open_chat(open, &self.lanes)
            .await
            .with_context(|| format!("open root `{label}`"))?;
        if let Some(entry) = self.held_for(&chat, true) {
            return Ok(entry);
        }
        self.install(chat, warnings, asks, notices, &root.cwd)
    }

    /// Applies `profile` to a chat `adopt` returned already loaded, since `adopt` leaves a loaded
    /// chat's profile alone. Stages the switch so a running turn is not interrupted, and records the
    /// profile on the descriptor now so a restart before the reload reopens under it.
    fn apply_root_profile(&self, entry: &Rc<SessionEntry>, profile: Option<&str>) -> anyhow::Result<()> {
        let Some(profile) = profile else { return Ok(()); };
        let Some(chat) = entry.chat() else { return Ok(()); };
        if chat.profile_override().as_deref() == Some(profile) {
            return Ok(());
        }
        chat.set_profile_running(profile, false)?;
        let mut descriptor = entry.descriptor().clone();
        descriptor.profile = Some(profile.to_owned());
        entry.reset_descriptor(descriptor);
        Ok(self.persist_checked(entry)?)
    }

    /// Record a chat the daemon just built as a session of `cwd`.
    fn install(
        &self,
        chat: Chat,
        warnings: Vec<String>,
        asks: UnboundedReceiver<AskRequest>,
        notices: UnboundedReceiver<ApprovalNotice>,
        cwd: &Path,
    ) -> anyhow::Result<Rc<SessionEntry>> {
        chat.install_session(); let id = chat.session_id().unwrap_or_default();
        let entry = Rc::new(SessionEntry::new(Descriptor {
            version: VERSION,
            id: id.clone(),
            cwd: cwd.to_path_buf(),
            agent_dir: chat.agent_dir().to_path_buf(),
            model: super::model_selector(&chat),
            session_file: chat.session_file(),
            title: super::title_for(&chat, None)?,
            profile: chat.profile_override(),
            offline: chat.opened_offline(),
            choices: chat.choices(),
            updated_ms: now_ms(),
            cut_turn: false,
            cut_ask: false,
            cut_reply: None,
            children_owed: false,
            queued_steers: Vec::new(),
            queued_steer_images: Vec::new(),
            queued_follow_ups: Vec::new(),
            queued_follow_up_images: Vec::new(),
            queued_steers_at_last_user: None,
        }));
        if !id.is_empty() {
            chat.adopt_jobs_journal(&self.lanes.session_journal_path(&id));
        }
        chat.readopt_children()?;
        entry.put_chat(chat);
        entry.put_attach_warnings(warnings);
        entry.put_asks(asks);
        watch_approvals(&entry, notices);
        // Saved before it is parked: a descriptor that fails to save leaves no parked session behind
        // the refused open, which the client then undoes by removing the fork copy.
        self.persist_checked(&entry)?;
        self.park(Rc::clone(&entry));
        Ok(entry)
    }

    /// The held entry for the session `chat` opened, matched by file, and by id when `by_id`. A
    /// second chat on one file forks its transcript, so a session the daemon holds is never opened
    /// again.
    fn held_for(&self, chat: &Chat, by_id: bool) -> Option<Rc<SessionEntry>> {
        if by_id && let Some(entry) = chat.session_id().and_then(|id| self.session(&id)) {
            return Some(entry);
        }
        chat.session_file()
            .and_then(|file| self.held_at_file(&file))
    }
}

/// The session directory an open in `cwd` resolves to.
pub(super) fn sessions_dir(cwd: &Path, trust: Option<bool>, flag: Option<&Path>) -> anyhow::Result<PathBuf> {
    let setup = Setup::load_quiet_in(cwd.to_path_buf(), trust)?;
    let dirs = session_dir(
        flag,
        &setup.app.session_dir_env,
        std::env::var(&setup.app.session_dir_env).ok().as_deref(),
        setup.loaded.settings.session_dir.as_deref(),
        &setup.cwd,
        &setup.agent_dir.join(&setup.app.sessions_dir_name),
    )?;
    Ok(dirs.dir)
}

/// The trust a saved chat keeps. A recorded `--approve` gives way to a `no` stored for the project: a
/// reload gives no right the person has taken away.
fn recorded_trust(agent_dir: &Path, descriptor: &Descriptor) -> anyhow::Result<Option<bool>> {
    Ok(match descriptor.choices.trust {
        Some(true) if frank_runtime::trust::stored_decision(agent_dir, &descriptor.cwd)? == Some(false) => None,
        recorded => recorded,
    })
}

/// The file in `dir` a `--session-id` open reuses.
pub(super) fn id_file(dir: &Path, id: &str) -> Option<PathBuf> {
    SessionManager::headers(dir)
        .into_iter()
        .find(|(_, header)| header.id == id)
        .map(|(path, _)| path)
}

/// Why an `Open` was not answered with a session.
pub enum OpenFailed {
    /// The target is in the wire but not in this build.
    Unsupported(String),
    /// The target names a session, a root or a project the daemon cannot open.
    Refused(anyhow::Error),
}

/// What one chat opens: the session it names, or a new one, and the flags that go with it.
struct Open<'a> {
    cwd: &'a Path,
    model: Option<&'a str>,
    thinking: Option<ThinkingLevel>,
    approval_mode: Option<ApprovalMode>,
    profile: Option<&'a str>,
    enabled_models: Option<&'a [String]>,
    no_context_files: bool,
    no_skills: bool,
    no_prompt_templates: bool,
    no_themes: bool,
    no_extensions: bool,
    no_mcp: bool,
    offline: bool,
    mcp_servers: &'a [frank_rpc::commands::open::McpServerSpec],
    print: bool,
    session: Option<&'a str>,
    claimed: Option<(&'a str, &'a str)>,
    no_session: bool,
    continue_recent: bool,
    trust: Option<bool>,
    session_dir: Option<&'a Path>,
    session_id: Option<&'a str>,
    name: Option<&'a str>,
    /// See `Chat::new_in_installing`.
    install: bool,
    /// The recorded choices of the session being loaded again: the modes a new open does not take.
    restored: Option<&'a ChatChoices>,
}

async fn open_chat(
    open: Open<'_>,
    lanes: &Rc<LaneRuntime>,
) -> anyhow::Result<(Chat, Vec<String>, UnboundedReceiver<AskRequest>, UnboundedReceiver<ApprovalNotice>)> {
    let (chat, warnings, asks, notices) = new_chat(open).await?;
    chat.set_lane_spawner(task_spawner(lanes)?);
    Ok((chat, warnings, asks, notices))
}

/// The spawner a daemon-hosted chat runs its `task` children through. With `daemon.lanesDir` set, the
/// socket of that lane daemon, the spawner a headless run builds; empty, this daemon's own lanes in process.
fn task_spawner(lanes: &Rc<LaneRuntime>) -> anyhow::Result<Rc<dyn LaneSpawner>> {
    if !lanes.settings().get::<DaemonSettings>().lanes_elsewhere() {
        return Ok(Rc::new(DaemonLanes(Rc::clone(lanes))));
    }
    let socket = SocketLanes::from_settings(lanes.settings(), lanes.agent_dir())
        .map_err(anyhow::Error::msg)?;
    Ok(Rc::new(socket))
}

/// Answers the approval notices of a chat with no client attached. The safety gate holds a call until
/// its ticket gets a verdict, and with nobody attached nothing gives one, so the held call would never
/// get a result. The notice is released here with `pending_approval::resolve_unattended`: the call gets a
/// result saying no client answered, and no denial is written to the ticket. A client attached from the
/// shell (`frank daemon send`, a headless attach) counts as attached, so its held call waits for
/// `frank approvals resolve`. The watcher asks the entry the chat is on now (`follow_approvals`), and
/// holds it through a `Weak`, so it never keeps a session alive. It ends when the chat drops its sender.
fn watch_approvals(entry: &Rc<SessionEntry>, mut notices: UnboundedReceiver<ApprovalNotice>) {
    let owner: ApprovalOwner = Rc::new(RefCell::new(Rc::downgrade(entry)));
    entry.put_approval_owner(Rc::clone(&owner));
    crate::slow_step::spawn_named("adopt_watch_approvals", async move {
        while let Some(notice) = notices.recv().await {
            let attended = owner
                .borrow()
                .upgrade()
                .is_some_and(|entry| entry.attached() > 0);
            if !attended {
                pending_approval::resolve_unattended(&notice.tool_call_id);
            }
        }
    });
}

/// The chat of `from` moved to `to` (`/new`, `/resume`): the approval watcher asks `to` from now on.
/// The watcher itself keeps running, since it holds the chat's notice channel.
pub(super) fn follow_approvals(from: &SessionEntry, to: &Rc<SessionEntry>) {
    if let Some(owner) = from.take_approval_owner() {
        *owner.borrow_mut() = Rc::downgrade(to);
        to.put_approval_owner(owner);
    }
}

/// A chat of `request`'s project on `model`, or on its usual model with `None`, built to learn what this
/// machine can run. It saves nothing and starts no extension or MCP server. The caller releases it.
pub(super) async fn probe_chat(request: &OpenRequest, model: Option<&str>) -> anyhow::Result<Chat> {
    let (chat, _, _, _) = new_chat(Open {
        cwd: &request.cwd,
        model,
        thinking: None,
        approval_mode: None,
        profile: request.profile.as_deref(),
        enabled_models: None,
        no_context_files: true,
        no_skills: true,
        no_prompt_templates: true,
        no_themes: true,
        no_extensions: true,
        no_mcp: true,
        offline: true,
        mcp_servers: &[],
        print: false,
        session: None,
        claimed: None,
        no_session: true,
        continue_recent: false,
        trust: request.trust,
        session_dir: None,
        session_id: None,
        name: None,
        install: false,
        restored: None,
    })
    .await?;
    Ok(chat)
}

/// The model a new chat of `request`'s project runs on here when nothing names one.
pub(super) async fn usual_model(request: &OpenRequest) -> anyhow::Result<String> {
    let chat = probe_chat(request, None).await?;
    let model = super::model_selector(&chat);
    chat.release().await;
    Ok(model)
}

/// A chat with the ask channel the daemon forwards to the attached client. It needs no lane
/// runtime.
async fn new_chat(open: Open<'_>) -> anyhow::Result<(Chat, Vec<String>, UnboundedReceiver<AskRequest>, UnboundedReceiver<ApprovalNotice>)> {
    let Open {
        cwd,
        model,
        thinking,
        approval_mode,
        profile,
        enabled_models,
        no_context_files,
        no_skills,
        no_prompt_templates,
        no_themes,
        no_extensions,
        no_mcp,
        offline,
        mcp_servers,
        print,
        session,
        claimed,
        no_session,
        continue_recent,
        trust,
        session_dir,
        session_id,
        name,
        install,
        restored,
    } = open;
    run_cwd::require_existing_cwd(cwd)?;
    // A mode the request names stands; a recorded one comes with what the settings said then.
    let (approval_mode, approval_baseline) = match (approval_mode, restored) {
        (None, Some(choices)) => (choices.approval_mode, choices.approval_baseline),
        (named, _) => (named, None),
    };
    let (tx, asks) = tokio::sync::mpsc::unbounded_channel::<AskRequest>();
    let overrides = RunOverrides {
        thinking,
        approval_mode,
        approval_baseline,
        profile: profile.map(str::to_owned),
        enabled_models: enabled_models.map(<[String]>::to_vec),
        no_context_files,
        no_skills,
        no_prompt_templates,
        no_themes,
        no_extensions,
        no_mcp,
        offline,
        mcp_servers: mcp_servers.to_vec(),
        print,
        plan: restored.is_some_and(|choices| choices.plan),
        vibe: restored.is_some_and(|choices| choices.vibe),
        no_subagents: restored.is_some_and(|choices| choices.no_subagents),
        ..RunOverrides::default()
    };
    let flags = SessionFlags {
        no_session,
        continue_session: continue_recent,
        session,
        claimed,
        fork: None,
        session_id, name, session_dir, overrides: &overrides, lease_session: true,
    };
    // A daemon session has no screen of its own: an attached chat shows a held call from the
    // approvals journal and records its verdict there. The safety gate holds a call only when it
    // has someone to send the notice to, so this sender keeps the gate holding; the caller's
    // `watch_approvals` answers the notices.
    let (approvals, notices) = tokio::sync::mpsc::unbounded_channel();
    let (chat, warnings) = Chat::new_in_installing(
        Some(cwd),
        model,
        None,
        trust,
        &flags,
        Some(tx),
        Some(approvals),
        chat_theme::default_task_look()?,
        install,
    )
    .await?;
    if restored.is_some_and(|choices| choices.fast) {
        chat.restore_fast();
    }
    Ok((chat, warnings, asks, notices))
}

/// Ends the turn of a second interactive root chat on `entry`'s project, which a new interactive attach
/// joined `owner` instead of. The turn is cancelled, and the session is unloaded once the turn has ended.
/// One daemon.log line names the ended session and the session that caused it.
fn end_for_attach(entry: &Rc<SessionEntry>, owner: &str) {
    let _ = crate::log::write_line(&format!(
        "session {} ended: a second interactive root chat on its project attached to session {owner}",
        entry.id()
    ));
    if let Some(token) = entry.cancel_token() {
        token.cancel();
    }
    let entry = Rc::clone(entry);
    crate::slow_step::spawn_named("adopt_end_for_attach", async move {
        while entry.turn_active() {
            tokio::time::sleep(super::stop_observe::POLL).await;
        }
        entry.unload();
    });
}
