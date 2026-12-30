//! Lane events, hub mail routing, and the report a follow or a settle returns.

use super::*;
use super::report::read_yield_data;
use super::resume::workspace_owner;
use crate::orch::MailHome;
use frank_panel_wire::{JobWait, LaneActivity};
use frank_tools::jobs::class as job_class;
use frank_tools_lanes::msg::Envelope;

/// The characters of a refused first word that the daemon log keeps.
const REFUSED_WORD_CHARS: usize = 32;

/// The word a row shows for a `hub` wait, which waits on no command.
const MESSAGE_WORD: &str = "message";

/// A wait that starts now on the job `id`, whose class reads `word`. A foreground command and a wait on no job have no id.
fn job_wait(id: Option<String>, word: Option<&str>) -> LaneActivity {
    LaneActivity::Working {
        job: Some(JobWait {
            id,
            since_ms: now_ms(),
            what: word.map(str::to_owned),
        }),
    }
}

/// A wait that starts now on `job`, classed by its command.
fn wait_on(job: &JobSummary) -> LaneActivity {
    job_wait(
        Some(job.id.clone()),
        job_class::of_job(&job.command).map(|class| class.word),
    )
}

/// Whether the lane's seat has the `hub` tool, so it reads its own inbox and is only pointed at mail.
pub(in crate::lanes::runtime) fn has_hub_tool(chat: &Chat) -> bool {
    chat.tool_names()
        .iter()
        .any(|name| name == frank_tools_lanes::tools::hub::NAME.as_str())
}

/// `Hub::unread_mail` on a blocking thread, so the inbox read does not hold the daemon loop. A join
/// failure is returned as an error, as the read's own errors are.
pub(in crate::lanes::runtime) async fn read_unread(hub: &Arc<Hub>, agent: &str) -> Result<Vec<Envelope>, String> {
    let (hub, agent) = (Arc::clone(hub), agent.to_owned());
    tokio::task::spawn_blocking(move || hub.unread_mail(&agent))
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
}

/// `Hub::unpointed` on a blocking thread. A read that fails or a failed join is no mail.
pub(in crate::lanes::runtime) async fn read_unpointed(hub: &Arc<Hub>, agent: &str) -> Vec<Envelope> {
    let (hub, agent) = (Arc::clone(hub), agent.to_owned());
    tokio::task::spawn_blocking(move || hub.unpointed(&agent).unwrap_or_default())
        .await
        .unwrap_or_default()
}

impl LaneRuntime {
    /// One event of the lane's turn: observe it, put its spend on the row, and stop the run when a
    /// spend cap lands. Both sends of the turn share it.
    pub(super) fn on_lane_event(
        self: &Rc<Self>,
        lane: &str,
        chat: &Chat,
        accum: &mut Accum,
        spent_cap: &mut Option<&'static str>,
        run_cancel: &CancellationToken,
        event: &AgentEvent,
    ) {
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.last_event_at = Some(now_ms());
        }
        self.observe(lane, chat, event);
        accum.observe(event);
        // A hand-in refused for its opener names the refused word in its details. Only that word is
        // logged, never the report. The masking happens before this event, so both the word split and
        // the cut here act on the masked value.
        if let AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            nested: false,
            ..
        } = event
            && tool_name == frank_tools_lanes::tools::yield_tool::NAME.as_str()
            && let Some(word) = result
                .details
                .as_ref()
                .and_then(|details| details.pointer("/yield/refusedWord"))
                .and_then(serde_json::Value::as_str)
        {
            let seat = self.orch.borrow().lane(lane).map(|row| row.seat.clone()).unwrap_or_default();
            let word = word.split_whitespace().next().unwrap_or_default();
            let word = word.chars().take(REFUSED_WORD_CHARS).collect::<String>();
            eprintln!("frank-daemon: lane {lane} seat={seat} yield refused: first word {word:?}");
        }
        // The loop polls the steering queue after this event, so mail queued here reaches the next
        // request. An errored or aborted reply ends the run without that poll.
        if let AgentEvent::TurnEnd { message, .. } = event
            && !matches!(message.stop_reason, frank_types::StopReason::Error | frank_types::StopReason::Aborted)
        {
            self.deliver_mail(lane, chat);
        }
        if self.step_signal(lane, event) {
            let runtime = Rc::clone(self);
            let lane = lane.to_owned();
            crate::slow_step::spawn_named("lane_step", async move {
                runtime.make_step(&lane).await;
            });
        }
        self.report_spend(lane, accum);
        if spent_cap.is_none()
            && let Some(cap) = self.capped_spend(lane)
        {
            *spent_cap = Some(cap);
            run_cancel.cancel();
        }
        // The tool-call and price caps warn at the same 90 percent as the wall timer, once per axis
        // and only after a tool call other than `yield` ends: a warning queued on a final text
        // reply or on the yield would make a finished lane send one more request.
        if spent_cap.is_none()
            && chat.budget().spent().is_none()
            && let AgentEvent::ToolExecutionEnd {
                tool_name,
                nested: false,
                ..
            } = event
            && tool_name != frank_tools_lanes::tools::yield_tool::NAME.as_str()
        {
            let price_cap = self.nearly_capped_spend(lane);
            let axes = [
                chat.budget()
                    .tool_calls_taken()
                    .filter(|&(taken, cap)| budget::nearly_spent(u64::from(taken), u64::from(cap)))
                    .map(|_| budget::SpentKind::ToolCalls.as_str()),
                price_cap.map(|_| super::spend::COST_AXIS),
            ];
            // Steer at most one warning per event: with the default one-at-a-time steering, two
            // warnings queued together leave the second in the queue when the lane's next reply is
            // a yield, and the finished lane sends one more request. An axis left unmarked is
            // warned at the end of the next tool call.
            if let Some(axis) = axes.into_iter().flatten().find(|&axis| {
                // A raised price cap is warned about again; the tool-call cap never changes.
                accum.first_warning(axis, price_cap.filter(|_| axis == super::spend::COST_AXIS))
            }) {
                if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                    counts.budget_warned.insert(axis);
                }
                if let Err(error) = chat.steer(&budget::grace_message(axis)) {
                    eprintln!("frank-daemon: lane {lane}: budget warning not queued: {error}");
                }
            }
        }
    }

    /// Steers a lane whose seat has no `hub` tool the hub mail it has not read, which nothing else
    /// would show its model. A lane with the tool reads its own inbox. It runs after each reply, and
    /// from a hold, where the queued steer is what wakes the lane. The mail is marked read only
    /// once the steer is queued, so a refused steer is tried again at the next look. One steer takes
    /// as many whole messages as `daemon.maxQueuedSteerBytes` leaves room for, and the rest follow the next
    /// reply. A message over that cap on its own is cut, with a note of its length and where it stands.
    pub(in crate::lanes::runtime) fn deliver_mail(&self, lane: &str, chat: &Chat) {
        let Some((hub, agent)) = self.mail_target(lane, chat) else {
            return;
        };
        let read = hub.unread_mail(&agent);
        self.steer_read(lane, chat, &hub, &agent, read);
    }

    /// [`Self::deliver_mail`] with the inbox read on a blocking thread.
    pub(in crate::lanes::runtime) async fn deliver_mail_off_loop(&self, lane: &str, chat: &Chat) {
        let Some((hub, agent)) = self.mail_target(lane, chat) else {
            return;
        };
        let read = read_unread(&hub, &agent).await;
        self.steer_read(lane, chat, &hub, &agent, read);
    }

    /// The hub and hub agent whose unread mail a lane without the `hub` tool is steered. `None` for a lane
    /// with the tool, or one whose hub or agent is not known.
    fn mail_target(&self, lane: &str, chat: &Chat) -> Option<(Arc<Hub>, String)> {
        if has_hub_tool(chat) {
            return None;
        }
        let row = self.orch.borrow().lane(lane).and_then(|row| Some((row.parent.clone(), row.cwd.clone()?)));
        let (parent, cwd) = row?;
        // The hub `mail_for` mounted the lane on, which for a lane in a worktree is not its directory's.
        let home = self.lane_mail_home(lane, parent.as_deref(), &cwd).0;
        let (hub, agent) = (self.hub_for(&home)?, self.lane_agent(lane)?);
        Some((hub, agent))
    }

    /// Steers `read`, the unread mail of `agent` on `hub`, into `chat`, and marks what it steers read.
    fn steer_read(&self, lane: &str, chat: &Chat, hub: &Hub, agent: &str, read: Result<Vec<Envelope>, String>) {
        let delivered = read.and_then(|mail| {
            if mail.is_empty() {
                return Ok(());
            }
            let (queued, followed) = chat.queued_inputs();
            let max = self.steer_caps.max_bytes as u64;
            let room = max.saturating_sub(queued.iter().chain(&followed).map(|(text, _)| SteerCaps::text_bytes(text)).sum());
            let overhead = SteerCaps::text_bytes("");
            let mut text = String::new();
            let mut last = None;
            for envelope in &mail {
                let mut block = format!("<hub-mail from=\"{}\">\n{}\n</hub-mail>", envelope.from, envelope.body);
                if overhead + block.len() as u64 > max {
                    if !text.is_empty() {
                        break;
                    }
                    let note = format!(
                        "\n[cut: the full message is {} bytes, seq {} in {}]\n</hub-mail>",
                        envelope.body.len(),
                        envelope.seq,
                        hub.inbox_file(agent).display(),
                    );
                    let keep = usize::try_from(max.saturating_sub(overhead + note.len() as u64)).unwrap_or(usize::MAX);
                    let end = block.floor_char_boundary(keep);
                    block.truncate(end);
                    block.push_str(&note);
                }
                let separator = usize::from(!text.is_empty());
                if !text.is_empty() && overhead + (text.len() + separator + block.len()) as u64 > room {
                    break;
                }
                if separator == 1 {
                    text.push('\n');
                }
                text.push_str(&block);
                last = Some(envelope.seq);
            }
            let Some(last) = last else {
                return Ok(());
            };
            chat.steer(&text).map_err(|refused| refused.to_string())?;
            hub.mark_read(agent, last);
            Ok(())
        });
        if let Err(error) = delivered {
            eprintln!("frank-daemon: lane {lane}: hub mail not delivered: {error}");
        }
    }

    /// The hub for the project at `cwd`: the process-wide one when it is that project's, else one
    /// this runtime opens once and keeps. `None` when `msg.enabled` is off or the hub will not open.
    pub(super) fn hub_for(&self, cwd: &Path) -> Option<Arc<Hub>> {
        if !self.settings.get::<MsgSettings>().enabled {
            return None;
        }
        let dir = hub_dir(&self.settings, &self.agent_dir, cwd);
        if let Some(hub) = self.open_hub_at(&dir) {
            return Some(hub);
        }
        match open_hub(&self.settings, &self.agent_dir, cwd) {
            Ok(Some(hub)) => {
                self.hubs.borrow_mut().insert(dir, Arc::clone(&hub));
                Some(hub)
            }
            Ok(None) => None,
            Err(error) => {
                eprintln!("frank-daemon: no hub for {}: {error:#}", cwd.display());
                None
            }
        }
    }

    /// The hub already open on `dir`: the process-wide one, else one this runtime kept.
    pub(super) fn open_hub_at(&self, dir: &Path) -> Option<Arc<Hub>> {
        msg::shared()
            .filter(|hub| hub.dir() == dir)
            .or_else(|| self.hubs.borrow().get(dir).map(Arc::clone))
    }

    /// Settles, once, where the mail of a top lane goes, at its admission, so a later spawn under it, a
    /// resume, a reattach and a daemon restart read one answer however chats have come and gone.
    /// `starter` is the lane whose shell ran the spawn, already checked to receive mail. A lane with no
    /// starter that runs outside every lane worktree needs none: its directory is always its answer. A
    /// lane with a `task` caller's directory (`hub_cwd`) needs none either: its row keeps that. The
    /// answer is kept on the lane's row. A revive takes over the answer of the lane it `replaces`, so it
    /// reports to the lane that started that one.
    pub(super) fn settle_mail_home(
        &self,
        replaces: Option<&str>,
        starter: Option<&str>,
        dir: &Path,
        hub_cwd: Option<&Path>,
    ) -> Option<MailHome> {
        if hub_cwd.is_some() {
            return None;
        }
        let taken = replaces.and_then(|old| self.orch.borrow().lane_or_archived(old).and_then(|row| row.mail_home.clone()));
        if taken.is_some() {
            return taken;
        }
        let (dir, starter) = match starter {
            Some(id) => (self.mail_home(Some(id), dir, None).0, Some(id.to_owned())),
            None if self.worktree_lane(dir).is_some() => self.mail_home(None, dir, None),
            None => return None,
        };
        Some(MailHome { dir, starter })
    }

    /// [`Self::mail_home`] for `lane` itself: the answer its row keeps first when it has no `parent`, and
    /// the `task` caller's directory its row keeps.
    pub(super) fn lane_mail_home(&self, lane: &str, parent: Option<&str>, dir: &Path) -> (PathBuf, Option<String>) {
        let (settled, hub_cwd) = self.orch.borrow().lane(lane).map_or((None, None), |row| {
            (parent.is_none().then(|| row.mail_home.clone()).flatten(), row.hub_cwd.clone())
        });
        match settled {
            Some(home) => (home.dir, home.starter),
            None => self.mail_home(parent, dir, hub_cwd.as_deref()),
        }
    }

    /// The directory whose hub holds the mail of a lane that runs in `dir` under `parent`. The topmost
    /// lane decides, this one when it has no parent lane: its `task` caller's directory (`hub_cwd`),
    /// which is that caller's hub and is taken as it is, else where it was admitted. So a root chat, a
    /// lead and every lane below them share one hub. A lane's worktree names a hub nobody reads, so it
    /// resolves to where its lane was admitted; for a lane with no `parent` that lane is returned too, as
    /// the one whose shell started it. A worktree a chat is open in keeps its own hub, which that chat
    /// reads.
    pub(super) fn mail_home(
        &self,
        parent: Option<&str>,
        dir: &Path,
        hub_cwd: Option<&Path>,
    ) -> (PathBuf, Option<String>) {
        let mut home = hub_cwd.unwrap_or(dir).to_path_buf();
        let mut called = parent.is_none() && hub_cwd.is_some();
        let mut next = parent.map(str::to_owned);
        let mut starter = None;
        let mut seen = Vec::new();
        loop {
            while let Some(id) = next.take().filter(|id| !seen.contains(id)) {
                let orch = self.orch.borrow();
                let Some(row) = orch.lane_or_archived(&id) else { break };
                if row.parent.is_none()
                    && let Some(settled) = &row.mail_home
                {
                    return (settled.dir.clone(), starter);
                }
                if let Some(cwd) = row.hub_cwd.as_ref().or(row.cwd.as_ref()) {
                    home.clone_from(cwd);
                    called = row.parent.is_none() && row.hub_cwd.is_some();
                }
                next = row.parent.clone();
                seen.push(id);
            }
            if called {
                break;
            }
            let worktree = self.worktree_lane(&home).filter(|id| !seen.contains(id) && !self.chat_in(&home));
            let Some(lane) = worktree else { break };
            if parent.is_none() {
                starter.get_or_insert_with(|| lane.clone());
            }
            next = Some(lane);
        }
        (home, starter)
    }

    /// Whether a chat of this daemon is open in `dir`: a session there with an interactive client attached.
    /// A running turn may hold the chat out of its entry, so whether it is loaded is not asked.
    fn chat_in(&self, dir: &Path) -> bool {
        let Some(registry) = self.sessions.get().and_then(std::rc::Weak::upgrade) else {
            return false;
        };
        let real = |dir: &Path| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let dir = real(dir);
        registry
            .held_unordered()
            .iter()
            .any(|entry| entry.attached_interactive() > 0 && real(&entry.descriptor().cwd) == dir)
    }

    /// The lane whose worktree (`<lanes root>/<lane id>/wt`) holds `dir`.
    fn worktree_lane(&self, dir: &Path) -> Option<String> {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let root = self.source_root(&dir);
        let root = root.canonicalize().unwrap_or(root);
        let wt = dir.ancestors().find(|wt| {
            wt.file_name().is_some_and(|name| name == "wt") && wt.parent().and_then(Path::parent) == Some(root.as_path())
        })?;
        let id = wt.parent()?.file_name()?.to_str()?;
        self.orch.borrow().lane_or_archived(id).map(|_| id.to_owned())
    }

    /// Register a lane on its project's hub, as the agent its parent knows it by. A child a `task`
    /// call spawned in this process is already registered; one spawned from another process is not,
    /// so it and its owner are added here, and the owner reads its mail from the shared inbox files.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn mail_for(
        &self,
        lane: &str,
        seat: &str,
        model: Option<&str>,
        cwd: &Path,
        agent: Option<String>,
        parent: Option<String>,
        label: &str,
    ) -> Option<LaneMail> {
        let (home, starter) = self.lane_mail_home(lane, parent.as_deref(), cwd);
        let hub = self.hub_for(&home)?;
        let root = hub.root();
        // The id the parent answers to on the hub: a `task` lane is its label there, not its lane id.
        let lead = parent.map(|parent| self.lane_agent(&parent).unwrap_or(parent));
        let owner = lead.clone().unwrap_or_else(|| {
            self.review_lead(&hub, lane, seat)
                .or_else(|| starter.filter(|id| self.owner_receives(id)).and_then(|id| self.lane_agent(&id)))
                .unwrap_or_else(|| root.clone())
        });
        // A placed lane's report goes home through its mirror, also after a restart here has dropped its
        // `task` identity; posted to this root too, it would reach the placing root twice.
        let placed = self.placed_here(lane, agent.as_deref());
        let post_report = agent.is_none() && !placed;
        let scheduled_reviewer = post_report && self.orch.borrow().lane(lane).is_some_and(|row| !row.review_head.is_empty());
        let agent = agent.unwrap_or_else(|| lane.to_owned());
        // A `task` child hangs off its lead's hub agent; else the root.
        let hub_parent = if post_report {
            owner.clone()
        } else {
            lead.unwrap_or_else(|| root.clone())
        };
        if post_report && hub.agent(&owner).is_none() {
            hub.open_agent(&owner, Some(&root), &owner);
        }
        if hub.agent(&agent).is_none() {
            let name = if label.is_empty() { &agent } else { label };
            hub.open_agent(&agent, Some(&hub_parent), name);
        }
        hub.bind_agent(&agent, seat, model.unwrap_or_default());
        hub.bind_lane(&agent, lane);
        hub.set_state(&agent, AgentState::Running);
        Some(LaneMail {
            hub,
            agent,
            owner,
            post_report,
            scheduled_reviewer,
        })
    }

    /// The hub agent id of `lane`, or `None` when no lane has that id. After a restart `task_born` may not hold
    /// it yet, so the row is read as `mail_identity` reads it: a task lane answers to its label.
    pub(super) fn lane_agent(&self, lane: &str) -> Option<String> {
        let orch = self.orch.borrow();
        let row = orch.lane_or_archived(lane)?;
        if let Some(agent) = self.task_born.borrow().get(lane) {
            return Some(agent.clone());
        }
        let task = row.session.is_some() && (row.revived_from.is_none() || row.is_task_revive());
        Some(task.then(|| row.label.clone()).flatten().unwrap_or_else(|| row.id.clone()))
    }

    /// Points a spawned lane's report at a `--report-to` session, which becomes the report's owner. A file
    /// target leaves the mail as `mail_for` made it: the settle writes the file (`orch/report_line.rs`).
    pub(super) fn report_sink(mut mail: LaneMail, target: Option<&str>) -> LaneMail {
        if let Some(session) = target.filter(|target| !frank_rpc::commands::spawn_lane::is_report_file(target)) {
            mail.owner = session.to_owned();
        }
        mail
    }

    /// The hub agent of the lead a parentless reviewer's report goes to: the top lane in the parent
    /// chain of the write lane whose recorded head is the head the reviewer was spawned to review.
    /// `None` unless `seat` is a review seat, exactly one non-review write lane's head matches the
    /// lane's `review_head`, the parent chain has no cycle, and the lead is running with a live hub
    /// agent. A `task` child's hub agent is the id its call gave it, read from `task_born`.
    fn review_lead(&self, hub: &Hub, lane: &str, seat: &str) -> Option<String> {
        if !self.is_review_seat(seat) {
            return None;
        }
        let orch = self.orch.borrow();
        let head = orch.lane(lane)?.review_head.as_str();
        if head.len() < 7 {
            return None;
        }
        let mut writers = orch.known_rows().filter(|row| {
            row.id.as_str() != lane
                && row.write
                && !self.is_review_seat(&row.seat)
                && row.head.as_deref().is_some_and(|recorded| {
                    recorded
                        .as_bytes()
                        .get(..head.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(head.as_bytes()))
                })
        });
        let writer = writers.next()?;
        if writers.next().is_some() {
            return None;
        }
        let mut lead = writer.id.clone();
        let mut seen = std::collections::BTreeSet::new();
        seen.insert(lead.clone());
        let mut parent = writer.parent.clone();
        while let Some(id) = parent {
            if !seen.insert(id.clone()) {
                return None;
            }
            lead = id.clone();
            parent = orch.lane_or_archived(&id).and_then(|row| row.parent.clone());
        }
        let row = orch.lane_or_archived(&lead)?;
        if row.state != LaneState::Running || row.settled_at.is_some() {
            return None;
        }
        let agent = self.task_born.borrow().get(&lead).cloned().unwrap_or_else(|| lead.clone());
        hub.agent(&agent)
            .is_some_and(|row| row.state.takes_mail())
            .then_some(agent)
    }

    /// The session directory a root chat in the project at `cwd` saves to, where a lane no session
    /// called saves its own session.
    pub(super) fn project_sessions(&self, cwd: &Path) -> Result<PathBuf, String> {
        let app = frank_runtime::generation::kept_app().map_err(|error| format!("{error:#}"))?;
        frank_runtime::runtime::setup::session_dir(
            None,
            &app.session_dir_env,
            std::env::var(&app.session_dir_env).ok().as_deref(),
            self.settings.session_dir.as_deref(),
            cwd,
            &self.agent_dir.join(&app.sessions_dir_name),
        )
        .map(|dirs| dirs.dir)
        .map_err(|error| format!("{error:#}"))
    }

    /// A steer sent before the chat existed waits in `pending` as its expanded text, admitted by
    /// `send` under the daemon's caps. The chat takes them all, in order, even if its own caps are
    /// lower now: a message is admitted once.
    pub(super) fn attach(&self, lane: &str, chat: Rc<Chat>) {
        if let Some(live) = self.live.borrow_mut().get_mut(lane) {
            for text in live.pending.drain(..) {
                chat.queue_admitted_steer(&text);
            }
            live.chat = Some(Rc::clone(&chat));
        }
        self.apply_set_budget(lane, &chat);
    }

    /// Count what one event means for `lane`: its turns, its tool calls, and the last value its
    /// `yield` submitted.
    pub(super) fn observe(&self, lane: &str, chat: &Chat, event: &AgentEvent) {
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.observe(event, self.settings.get::<LanesSettings>().live_bytes);
        }
        if let AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
            nested: false,
        } = event
        {
            if tool_name == frank_tools_lanes::tools::task::NAME.as_str() {
                if let Some(wait) = Self::task_wait(args, chat)
                    && let Some(counts) = self.counts.borrow_mut().get_mut(lane)
                {
                    counts.waits.insert(tool_call_id.clone(), wait);
                }
            } else if let Some(wait) = Self::call_wait(tool_name, args, chat)
                && let Some(counts) = self.counts.borrow_mut().get_mut(lane)
            {
                counts.open.insert(tool_call_id.clone(), wait);
            }
        }
        if matches!(event, AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == "bash") {
            self.record_head(lane);
        }
    }

    /// What a call other than `task` waits on, `None` for one that is no wait. Read once, at the call's start, so a
    /// row read parses no command and looks up no job.
    fn call_wait(tool: &str, args: &JsonObject, chat: &Chat) -> Option<LaneActivity> {
        use frank_tools_lanes::tools::{ask, hub, wait};
        let arg = |key: &str| args.get(key).and_then(serde_json::Value::as_str);
        if tool == ask::NAME.as_str() {
            return Some(LaneActivity::WaitingUser);
        }
        if tool == frank_tools::bash::NAME.as_str() {
            let class = job_class::of_call(arg("command")?)?;
            return Some(if class.name == job_class::LANDING {
                LaneActivity::Landing
            } else {
                job_wait(None, Some(class.word))
            });
        }
        if tool == hub::NAME.as_str() {
            return (arg("op") == Some("wait")).then(|| job_wait(None, Some(MESSAGE_WORD)));
        }
        let id = arg("jobId");
        let on_wait = tool == wait::NAME.as_str();
        if (on_wait && id.is_some())
            || (tool == frank_tools::jobs::NAME.as_str() && arg("action") == Some("wait"))
        {
            // With no id the call waits on the newest job, as the `jobs` tool's own lookup reads it.
            let jobs = chat.job_summaries();
            let job = match id {
                Some(id) => jobs.iter().find(|job| job.id == id),
                None => jobs.last(),
            };
            return Some(job.map_or_else(|| job_wait(id.map(str::to_owned), None), wait_on));
        }
        (on_wait && args.contains_key("seconds"))
            .then(|| job_wait(None, job_class::word_of(job_class::SLEEP)))
    }

    /// Records on the lane's counts what it is held for after its turn ended: its running helpers when the hold is for
    /// `helpers`, by the names its own `task` waits use, else its newest running background job. `noted` is the number
    /// of helpers and jobs that ran when it was last recorded; the hold's poll records again only when that changed.
    pub(super) fn note_hold(
        &self,
        lane: &str,
        chat: &Chat,
        helpers: bool,
        noted: &mut Option<(usize, usize)>,
    ) {
        let helpers_running = if helpers { chat.running_children() } else { 0 };
        let running = (helpers_running, chat.jobs_plain_work().0);
        if noted.replace(running) == Some(running) {
            return;
        }
        let children: Vec<String> = if helpers_running > 0 {
            self.orch
                .borrow()
                .children_of(lane)
                .iter()
                .filter(|child| child.state == LaneState::Running)
                .map(|child| child.label.as_ref().unwrap_or(&child.id).clone())
                .collect()
        } else {
            Vec::new()
        };
        let hold = if children.is_empty() {
            chat.job_summaries()
                .iter()
                .rfind(|job| job.running && job.mode.is_none())
                .map(wait_on)
        } else {
            Some(LaneActivity::WaitingChildren { children })
        };
        self.set_hold(lane, hold);
    }

    /// Sets what the lane is held for; `None` when the hold ends.
    pub(super) fn set_hold(&self, lane: &str, hold: Option<LaneActivity>) {
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.hold = hold;
        }
    }

    /// The wait a `task` call opens, when `args` name children to wait on. The tool's own parser reads the
    /// call (`wait_of`). Its mode is the call's `mode`, else `task.waitMode` as the lane's chat reads it at
    /// this call: the generation its `task` tool reads.
    pub(super) fn task_wait(args: &JsonObject, chat: &Chat) -> Option<Wait> {
        // A spawn has no `wait`, so it is not parsed here: the daemon's thread reads only the wait calls.
        if !args.contains_key("wait") {
            return None;
        }
        let (keys, mode) = frank_tools_lanes::tools::task::wait_of(args)?;
        let any = mode.unwrap_or_else(|| chat.task_wait_mode()) == WaitMode::Any;
        Some(Wait {
            keys,
            any,
            since_ms: now_ms(),
        })
    }

    /// Names a failed save of the lane's uncommitted work in its state line, after what the
    /// row already says: the wip ref every settle save targets, and the failure. The row
    /// carrying it is what the panel shows; an uncharged save would read as settled clean.
    pub(super) fn note_save_failed(&self, lane: &str, error: &str) {
        let mut orch = self.orch.borrow_mut();
        let prior = orch
            .lane(lane)
            .map(|row| row.action.clone())
            .unwrap_or_default();
        let owner = orch
            .lane(lane)
            .map_or_else(|| lane.to_owned(), |row| workspace_owner(&orch, row));
        let written = git_peer::wip_branch(&owner);
        let failed = format!("uncommitted work not saved to {written}: {error}");
        let action = if prior.is_empty() {
            failed
        } else {
            format!("{prior}; {failed}")
        };
        orch.set_action(lane, action);
    }

    /// Names a save of the lane's uncommitted work in its state line, after what the row already says.
    /// Every save wrote the wip ref, so it is the one named.
    pub(super) fn note_saved(&self, lane: &str, commit: &str, _on_wip: bool) {
        let mut orch = self.orch.borrow_mut();
        let prior = orch
            .lane(lane)
            .map(|row| row.action.clone())
            .unwrap_or_default();
        let owner = orch
            .lane(lane)
            .map_or_else(|| lane.to_owned(), |row| workspace_owner(&orch, row));
        let written = git_peer::wip_branch(&owner);
        let saved = format!("uncommitted work saved to {written} at {commit}");
        let action = if prior.is_empty() {
            saved
        } else {
            format!("{prior}; {saved}")
        };
        orch.set_action(lane, action);
    }

    /// Record the commit a write lane's branch is at, read from its worktree. A lane with no
    /// worktree, or one git cannot read, keeps the head it had.
    pub(super) fn record_head(&self, lane: &str) {
        let Some(dir) = self.worktrees.borrow().get(lane).cloned() else {
            return;
        };
        // The row head is the lane branch's tip, read from that ref -- never a pending detached
        // HEAD, which no ref names until the wip save parents it.
        let row_branch = self.orch.borrow().lane(lane).and_then(|row| row.branch.clone());
        if let Ok(head) = git_peer::branch_tip(&dir, lane, row_branch.as_deref()) {
            let branch = git_peer::workspace_branch(row_branch.as_deref(), lane);
            self.orch.borrow_mut().set_head(lane, Some(branch), head);
        }
    }

    /// Waits until a spawn `spawn_detached` admitted has finished admission: a lane still in admission has no
    /// live entry, so reading it now would fail it as running.
    pub(super) async fn admitted(&self, lane: &str) {
        let admitting = self
            .admitting
            .borrow()
            .get(lane)
            .map(|done| done.subscribe());
        if let Some(mut done) = admitting {
            let _ = done.wait_for(|done| *done).await;
        }
    }

    /// Waits until a lane running in this process settles, for a `lane_follow` call. The wait is on
    /// the report watch the settle sends (the row is written before the send). A lane not live here
    /// has no watch and returns at once; its row then reads as it stands. A move holds the lane's
    /// `admitting` entry past its report, so the wait ends once the handoff is decided.
    pub async fn wait_settled(&self, lane: &str) {
        self.admitted(lane).await;
        if let Some(mut receiver) = self.report_watch(lane) {
            let _ = receiver.wait_for(Option::is_some).await;
        }
        self.admitted(lane).await;
    }

    /// Waits until `lane` settles, and while the daemon restarted the lane that settled failed, until that
    /// restart settles too. Answers with the last lane of that chain, whose report a follow reads.
    pub async fn settled_restart(&self, lane: &str) -> String {
        let mut lane = lane.to_owned();
        loop {
            self.wait_settled(&lane).await;
            let failed = self
                .orch
                .borrow()
                .lane_or_archived(&lane)
                .is_some_and(|row| row.state == LaneState::Failed);
            match failed.then(|| self.restart_of(&lane)).flatten() {
                Some(restart) => lane = restart,
                None => return lane,
            }
        }
    }

    /// The lane's report once it ends. A lane still running in this process waits for its
    /// report; one that is not running here has none to wait for. A lane that moved answers with
    /// the report of the lane that continues it.
    pub async fn follow(&self, lane: &str) -> Result<LaneReport, String> {
        let mut lane = lane.to_owned();
        loop {
            // A lane the daemon restarted after it failed is followed to its restart.
            lane = self.settled_restart(&lane).await;
            let report = self.follow_one(&lane).await?;
            // A move holds the old id in `admitting` until the handoff is decided.
            self.admitted(&lane).await;
            let Some(named) = report
                .error
                .as_deref()
                .filter(|_| report.state == LaneState::Cancelled)
                .and_then(frank_types::moved_to)
            else {
                return Ok(report);
            };
            // A restart here is the roster's successor; an unconfirmed start leaves only the named mirror.
            let successor = self
                .orch
                .borrow()
                .successor_anywhere(&lane)
                .unwrap_or_else(|| named.to_owned());
            if successor == lane {
                return Ok(report);
            }
            lane = successor;
        }
    }

    /// The lane the daemon restarted `lane` as after it failed: its successor, when that successor is an
    /// auto revive of `lane` (`revived_from` names `lane`, `revived_by` is `Reviver::Auto`). `None` for any
    /// other successor, and for a lane with none.
    fn restart_of(&self, lane: &str) -> Option<String> {
        let orch = self.orch.borrow();
        let next = orch.successor_anywhere(lane)?;
        let restarted = orch.lane_or_archived(&next).is_some_and(|row| {
            row.revived_from.as_deref() == Some(lane) && row.revived_by == Some(Reviver::Auto)
        });
        restarted.then_some(next)
    }

    /// [`LaneRuntime::follow`] for this one lane, without following a move.
    async fn follow_one(&self, lane: &str) -> Result<LaneReport, String> {
        self.admitted(lane).await;
        match self.report_watch(lane) {
            Some(mut receiver) => {
                let report: Option<LaneReport> = receiver
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| format!("lane {lane} ended without a report"))?
                    .clone();
                report.ok_or_else(|| format!("lane {lane} ended without a report"))
            }
            None => self.ended_with_session(lane).await,
        }
    }

    /// A settled lane's report. The row holds the clip. The full text and the lane's own calls
    /// come from the session file, parsed off this thread. So does the yield payload when a restart
    /// dropped the lane's counts; counts that hold none say the lane has none.
    pub(super) async fn ended_with_session(&self, lane: &str) -> Result<LaneReport, String> {
        let mut report = self.ended_report(lane)?;
        let Some(path) = report.transcript.clone() else {
            return Ok(report);
        };
        let completed = matches!(report.state, LaneState::Completed | LaneState::Budget);
        // The report always uses the run's bounds. Only payload recovery is conditional on counts
        // being absent: a live counts entry does not make a revived transcript unbounded.
        let run_bounds = {
            let orch = self.orch.borrow();
            orch.lane_or_archived(lane)
                .map(|row| (row.started_at, row.settled_at))
        };
        let unheld_run = (!self.counts.borrow().contains_key(lane))
            .then_some(run_bounds)
            .flatten();
        // `ended_report` set the output to the row's line.
        let line = report.output.clone();
        let (start, settled_at) = run_bounds.unzip();
        let (start, settled_at) = (start.flatten(), settled_at.flatten());
        let joined = tokio::task::spawn_blocking(move || {
            let data = unheld_run
                .and_then(|(start, settled_at)| read_yield_data(&path, start, settled_at));
            (read_settled(path, completed, line, start, settled_at), data)
        })
        .await;
        let Ok(((text, calls), data)) = joined else {
            return Ok(report);
        };
        if unheld_run.is_some() {
            report.data = data;
        }
        if text.is_some() {
            report.output = text;
        }
        if report.calls.is_empty() && !calls.is_empty() {
            report.calls = calls;
        }
        Ok(report)
    }

    /// Fills the yield payload of a follow answer's settled rows whose lane has no counts, as
    /// `ended_with_session` does: a parent outside the daemon reads `data` off the row. Follow only,
    /// since each such row costs a session file read.
    pub(crate) async fn recover_yield_data(&self, rows: &mut [LaneRow]) {
        for row in rows {
            if row.settled_at.is_none() || row.data.is_some() || self.counts.borrow().contains_key(&row.lane) {
                continue;
            }
            let Some(path) = row.transcript.clone() else {
                continue;
            };
            let (start, settled_at) = (row.start, row.settled_at);
            let read = tokio::task::spawn_blocking(move || read_yield_data(&path, start, settled_at));
            if let Ok(data) = read.await {
                row.data = data;
            }
        }
    }

    pub(super) fn ended_report(&self, lane: &str) -> Result<LaneReport, String> {
        let orch = self.orch.borrow();
        // A settled lane the roster retired reads from its archived row, which keeps the settled state.
        let archived = orch
            .lane(lane)
            .is_none()
            .then(|| orch.archived(lane))
            .flatten();
        let row = orch
            .lane(lane)
            .or(archived.as_ref())
            .ok_or_else(|| self.missing_lane(lane))?;
        if row.state == LaneState::Running {
            return Err(format!("lane {lane} is still running"));
        }
        if row.state == LaneState::Unknown {
            return Err(format!(
                "lane {lane} reported a state this build does not know"
            ));
        }
        let counts = self.counts.borrow().get(lane).cloned();
        Ok(LaneReport {
            lane: row.id.clone(),
            model: row.model.clone(),
            state: row.state,
            write: row.write,
            output: row.report.clone(),
            error: row.error.clone(),
            tokens: row.tokens,
            cost_micros: row.cost_micros,
            turns: counts.as_ref().map(|counts| counts.turns),
            tools: counts.as_ref().map(|counts| counts.tools),
            last_tool: counts.as_ref().and_then(|counts| counts.last_tool.clone()),
            calls: self.collected_calls(&orch, lane),
            data: counts.and_then(|counts| counts.data),
            transcript: row.transcript.clone(),
        })
    }
}

/// [`send_report`] on the blocking pool, so the inbox sync does not hold the daemon loop. Answers
/// only once the send has ended, so `true` still means the report is stored.
pub(super) async fn send_report_off_loop(
    hub: &Arc<Hub>,
    from: &str,
    owner: &str,
    text: &str,
    lane: &str,
) -> bool {
    let hub = Arc::clone(hub);
    let (from, owner, text, lane) = (from.to_owned(), owner.to_owned(), text.to_owned(), lane.to_owned());
    tokio::task::spawn_blocking(move || send_report(&hub, &from, &owner, &text, &lane))
        .await
        .unwrap_or_else(|error| {
            eprintln!("frank-daemon: report send task failed: {error}");
            false
        })
}

/// Posts one report to `owner` on `hub`. A send error or an undelivered receipt (the owner has
/// finished) sends it to the root instead. A failure is noted, not returned as an error, so the
/// settle goes on. `from` need not still be live on the hub. Returns whether the report reached an inbox.
pub(super) fn send_report(hub: &Hub, from: &str, owner: &str, text: &str, lane: &str) -> bool {
    let failure = match hub.send_report(from, owner, text) {
        // The hub already noted this failure. A second note would draw it twice.
        Err(error) => error,
        Ok(receipts) => match receipts.into_iter().find(|receipt| !receipt.delivered) {
            None => return true,
            Some(receipt) => receipt.reason.unwrap_or_else(|| "not delivered".to_owned()),
        },
    };
    let root = hub.root();
    if owner == root {
        eprintln!("frank-daemon: lane {lane} report to {owner} dropped: {failure}");
        return false;
    }
    eprintln!("frank-daemon: lane {lane} report to {owner} not delivered ({failure}), to {root}");
    match hub.send_report(from, &root, text) {
        Ok(receipts) => receipts.iter().all(|receipt| receipt.delivered),
        Err(error) => {
            eprintln!("frank-daemon: lane {lane} report to {root} dropped: {error}");
            false
        }
    }
}
