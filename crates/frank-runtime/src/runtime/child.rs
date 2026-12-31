use std::sync::PoisonError;

use frank_agent::agent::{RequestHold, UrgentPeek};
use frank_loader::Seat;
use frank_loader::skills::RoleSkills;
use tokio::sync::watch;

use frank_extensions::command_hooks;
use frank_lanes::children::{ChildRow, ChildStatus, LaneSpawner, Phase};
use frank_tools_lanes::answers::AnswerInbox;
use frank_tools_lanes::msg::{Hub, excerpt, pointer_block};
use frank_session::session::store::user_message_text;
use frank_types::{BriefEdit, CustomMessage};

use super::*;

impl Chat {
    /// Whether this chat owes itself a wake: a task child that has not been delivered, a
    /// background job or persistent service still running, or an ask answer waiting in the inbox
    /// (`AnswerInbox::has_queued`) that the transcript does not have yet. Dropping the chat drops
    /// the registries that hold those results and the wake that would deliver them, so a session
    /// that owes itself a wake has to stay loaded until it has collected them, and a handover marks it to resume.
    /// A running session service owes none: it is killed with the chat, which is how it ends.
    /// `JobSummary::holds_chat` decides it.
    pub fn wake_owed(&self) -> bool {
        self.children_owed() || self.jobs.owes_wake() || self.answers.has_queued()
    }

    /// The plain background jobs still running and not yet delivered, as `(running, undelivered)`,
    /// and the age in seconds of the oldest running one. A yield seat waits on these before its turn
    /// ends.
    pub fn jobs_plain_work(&self) -> (usize, usize, u64) {
        self.jobs.plain_work()
    }

    /// Cancels the child sessions this chat runs. A release leaves running children running; the
    /// caller that ends the session for real calls this.
    pub fn cancel_children(&self) {
        self.children.cancel_session();
    }

    /// How many children this chat runs have not settled yet.
    pub fn running_children(&self) -> usize {
        self.children.running_count()
    }

    /// How many children's settled results this chat still owes the parent: a hold waits on
    /// these so a late settle is not dropped at the release.
    pub fn pending_completions(&self) -> usize {
        self.children.pending_completions()
    }

    /// Fires whenever a child settles, so a hold that waits for one can start the run that
    /// delivers its result.
    pub fn child_settled_watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.children.settled_watch()
    }

    /// The running work a session delete refuses over: each background job still running (a
    /// session service does not count, it ends with the swap), and each child still running,
    /// named by its daemon lane, else its child id. Empty when nothing runs. `/new`, `/clear`
    /// and `/resume` carry this work instead of refusing, so only the delete path calls this.
    pub fn running_work(&self) -> Vec<String> {
        let jobs = self
            .jobs
            .summaries()
            .into_iter()
            .filter(|job| job.holds_chat())
            .map(|job| job.id);
        let children = self
            .running_child_rows()
            .into_iter()
            .map(|row| row.lane.unwrap_or_else(|| row.id.to_string()));
        jobs.chain(children).collect()
    }

    /// The same work as `running_work`, with display names only for a finish plan round.
    pub fn running_plan_work(&self) -> Vec<crate::plan::PlanWork> {
        let jobs = self
            .jobs
            .summaries()
            .into_iter()
            .filter(|job| job.holds_chat())
            .map(|job| {
                let name = job.line();
                crate::plan::PlanWork { key: job.id, name, aliases: Vec::new() }
            });
        let children = self.running_child_rows().into_iter().map(|row| {
            let id = row.id.to_string();
            let key = row.lane.unwrap_or_else(|| id.clone());
            // A child read back from the ledger has no label: its id still carries the task name.
            let label = if row.label.is_empty() && id != key { &id } else { &row.label };
            let name = format!("agent {key} {label} ({})", row.seat);
            crate::plan::PlanWork {
                key,
                name: crate::ask::one_line(&name),
                aliases: vec![id, row.label],
            }
        });
        jobs.chain(children).collect()
    }

    /// The list lines the compaction note names the running work with: one line per child still
    /// running, then one per background job or service still running. A job's line is its one-line
    /// summary, cut to `compaction.toolArgsExcerptChars`.
    pub fn running_note_lines(&self) -> Vec<String> {
        let chars = self.next_turn.borrow().compaction.tool_args_excerpt_chars;
        let children = self.running_child_rows().into_iter().map(|row| {
            let who = row.lane.unwrap_or_else(|| row.id.to_string());
            format!("- agent {who} {} ({})", row.label, row.seat)
        });
        let jobs = self
            .jobs
            .summaries()
            .into_iter()
            .filter(|job| job.running)
            .map(|job| format!("- command {}", excerpt(&job.line(), chars)));
        children.chain(jobs).collect()
    }

    /// The children this chat runs that have not settled yet, spawned or running, as their rows.
    /// `running_work` and the compaction note both read them.
    fn running_child_rows(&self) -> Vec<ChildRow> {
        self.children
            .snapshot()
            .into_iter()
            .filter(|row| matches!(row.phase, Phase::Spawned | Phase::Running))
            .collect()
    }

    /// Whether a child this chat holds has not been delivered yet: still running, or settled and
    /// queued for the wake loop.
    pub fn children_owed(&self) -> bool {
        self.children
            .snapshot()
            .iter()
            .any(|row| !matches!(row.phase, frank_lanes::children::Phase::Delivered(_)))
    }

    /// Re-follows the children this chat's ledger names that it never received, for a chat a daemon
    /// handover rebuilt. Must run inside a tokio `LocalSet`.
    pub fn readopt_children(&self) -> anyhow::Result<()> {
        self.new_subagents()?.readopt()
    }

    /// Prepares child readoption for a daemon chat not yet visible to its session entry. The
    /// returned step must run without another await, on the `LocalSet` that follows the children.
    pub async fn prepare_readopt_children(&self) -> anyhow::Result<impl FnOnce() + use<>> {
        self.new_subagents()?.prepare_readopt().await
    }

    /// The lanes of ledger children whose latest run's result this chat never received. Reads
    /// local files only and asks no lane daemon.
    pub fn owed_child_lanes(&self) -> anyhow::Result<Vec<String>> {
        self.new_subagents()?.owed_lanes()
    }

    /// Re-adopts owed children from an already-read `roster`, making no lane progress calls.
    pub fn readopt_children_known(
        &self,
        roster: &std::collections::HashMap<String, frank_lanes::children::LaneProgress>,
    ) -> anyhow::Result<()> {
        self.new_subagents()?.readopt_with(Some(roster))
    }

    /// Checks the stored lane progress probe without blocking, and starts a new one on the
    /// blocking pool when none is running and the poll interval has elapsed.
    fn poll_child_probe(&self) {
        let receiver = self.child_probe.borrow_mut().take();
        if let Some(mut rx) = receiver {
            match rx.try_recv() {
                Ok(map) => {
                    if !map.is_empty()
                        && !self.agent.is_streaming()
                        && let Err(error) = self.readopt_children_known(&map)
                    {
                        eprintln!("frank: idle chat child ledger readopt failed: {error:#}");
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    *self.child_probe.borrow_mut() = Some(rx);
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    self.child_probe_at.set(None);
                }
            }
        }
        if self.child_probe.borrow().is_some() {
            return;
        }
        let settings = self.shared.generation().settings().clone();
        let poll = Duration::from_millis(
            settings
                .get::<frank_settings::lanes::LanesSettings>()
                .child_reap_poll_ms
                .max(1),
        );
        if !self.child_probe_at.get().is_none_or(|at| at.elapsed() >= poll) {
            return;
        }
        match self.owed_child_lanes() {
            Ok(lanes) if !lanes.is_empty() => {
                let agent_dir = self.agent_dir().to_path_buf();
                let (tx, rx) = tokio::sync::oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    let mut map = std::collections::HashMap::new();
                    if let Ok(spawner) = crate::lane_socket_spawner::SocketLanes::from_settings(
                        &settings, &agent_dir,
                    ) {
                        let wanted: Vec<&str> = lanes.iter().map(String::as_str).collect();
                        for (lane, progress) in lanes.iter().zip(spawner.progress_all(&wanted)) {
                            if let Some(progress) = progress {
                                map.insert(lane.clone(), progress);
                            }
                        }
                    }
                    let _ = tx.send(map);
                });
                *self.child_probe.borrow_mut() = Some(rx);
                self.child_probe_at.set(Some(std::time::Instant::now()));
            }
            Ok(_) => {
                self.child_probe_at.set(Some(std::time::Instant::now()));
            }
            Err(error) => {
                eprintln!("frank: idle chat child ledger read failed: {error:#}");
                self.child_probe_at.set(Some(std::time::Instant::now()));
            }
        }
    }

    /// Waits for a completion notice while this chat is idle. While it waits it also polls
    /// the children ledger for owed lanes the lane daemon can answer for, so an outside chat
    /// whose parent loop is not the daemon's wake loop still adopts a revived child.
    pub async fn next_completion(&self) -> Vec<Message> {
        const IN_FLIGHT_POLL_MS: u64 = 25;
        let mut wakes = self
            .wake_watch()
            .expect("every chat has a completion watch");
        let settings = self.shared.generation().settings().clone();
        let poll = Duration::from_millis(
            settings
                .get::<frank_settings::lanes::LanesSettings>()
                .child_reap_poll_ms
                .max(1),
        );
        loop {
            self.agent.wait_for_idle().await;
            let messages = wakes.take();
            if !messages.is_empty() {
                return messages;
            }
            self.poll_child_probe();
            let tick = if self.child_probe.borrow().is_some() {
                Duration::from_millis(IN_FLIGHT_POLL_MS)
            } else {
                match self.child_probe_at.get() {
                    Some(at) => poll.saturating_sub(at.elapsed()),
                    None => poll,
                }
            };
            tokio::select! {
                settled = wakes.settled() => {
                    if !settled {
                        return std::future::pending().await;
                    }
                }
                () = tokio::time::sleep(tick) => {}
            }
        }
    }

    /// Queues `text` as a steering message: the running reply picks it up before its next model
    /// call. A `/skill:` or `/playbook:` command or a prompt template is expanded first, as
    /// `send` does. Returns the text queued, which the chat mirrors in its queue rows.
    pub fn steer(&self, text: &str) -> Result<String, SteerRefused> {
        self.steer_images(text, Vec::new(), false)
    }

    /// Amends the section `heading` (a full heading line, such as `# Target`) of the first user
    /// message to `text`, and queues the edit on the agent, which applies it before its next model
    /// call. Returns the edit, which the run journals when it applies it. Refused when there is no
    /// first user message or the heading is absent or repeated. A second amend while one is queued
    /// starts from the queued edit's text, so the two apply in order.
    pub fn amend_brief(&self, heading: &str, text: &str) -> Result<BriefEdit, String> {
        let before = match self.agent.last_queued_brief_edit() {
            Some(queued) => queued.after,
            None => {
                let Some(Message::User(user)) =
                    self.first_user_message().map_err(|e| format!("{e:#}"))?
                else {
                    return Err("no first user message in this session".to_owned());
                };
                user_message_text(&user.content)
            }
        };
        let (old, after) = frank_loader::brief::replace_section(&before, heading, text)?;
        let edit = BriefEdit {
            before,
            after,
            section: heading.to_owned(),
            old,
            // The section as `replace_section` writes it: the heading, a newline, the trimmed text.
            new: format!("{heading}\n{}\n", text.trim()),
        };
        self.agent.amend_brief(edit.clone());
        Ok(edit)
    }

    pub fn steer_images(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        force: bool,
    ) -> Result<String, SteerRefused> {
        let queued = self.expanded(text).into_owned();
        let message = user_images(&queued, images);
        self.admit(&message)?;
        self.agent
            .steer_with_notes(self.take_typed_notes(), message, force);
        self.spent_wakes.set(0);
        self.record_orchestrate(text);
        Ok(queued)
    }

    /// Queues a steer the daemon admitted at send, before this chat existed, already expanded. It
    /// is not checked again: the sender was told it was delivered. The queue may then pass this
    /// chat's caps, and new steers are refused until it drains.
    pub fn queue_admitted_steer(&self, queued: &str) {
        self.agent.steer(user_images(queued, Vec::new()));
        self.spent_wakes.set(0);
    }

    /// Queues `text` as a follow-up: it starts another run once the running reply would end. A
    /// `/skill:` or `/playbook:` command or prompt template is expanded first, as `send` does.
    /// Returns the text queued.
    pub fn follow_up(&self, text: &str) -> Result<String, SteerRefused> {
        self.follow_up_images(text, Vec::new())
    }

    pub fn follow_up_images(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
    ) -> Result<String, SteerRefused> {
        let queued = self.expanded(text).into_owned();
        let message = user_images(&queued, images);
        self.admit(&message)?;
        self.record_orchestrate(text);
        self.agent
            .follow_up_with_notes(self.take_typed_notes(), message);
        self.spent_wakes.set(0);
        Ok(queued)
    }

    /// Checks `message` against the caps the queue holds now, before the agent takes it.
    fn admit(&self, message: &Message) -> Result<(), SteerRefused> {
        self.steer_caps
            .admit_message(&self.agent.queued_stats(), message)
    }

    /// How many steers and follow-ups the queue holds now, read without cloning them.
    pub fn queued_steer_count(&self) -> usize {
        let queued = self.agent.queued_stats();
        queued.steering + queued.follow_up
    }
}

/// The settings key ids the steer caps name in a refusal.
const MAX_COUNT_KEY: &str = "daemon.maxQueuedSteers";
const MAX_BYTES_KEY: &str = "daemon.maxQueuedSteerBytes";
pub const MAX_IMAGE_BYTES_KEY: &str = "daemon.maxQueuedSteerImageBytes";

/// The caps one session's steering queue is held to: how many steers and follow-ups may wait at
/// once, and how many bytes they may hold together. The chat reads them from `DaemonSettings`.
#[derive(Debug, Clone, Copy)]
pub struct SteerCaps {
    pub max_count: usize,
    pub max_bytes: usize,
    pub max_image_bytes: usize,
}

impl SteerCaps {
    /// The bytes a text-only steer whose expanded text is `text` takes in the queue: the estimate of
    /// the user message the chat queues for it, which `Chat::admit` measures through the same
    /// `Message::estimate_bytes`. The pre-chat queue measures with this.
    pub fn text_bytes(text: &str) -> u64 {
        user_text(text).estimate_bytes()
    }

    /// Admits `message` against the queue's stats: its text is measured against `max_bytes`, its
    /// images against `max_image_bytes`.
    pub fn admit_message(
        &self,
        queued: &QueuedStats,
        message: &Message,
    ) -> Result<(), SteerRefused> {
        let image = message.image_bytes();
        let text = message.estimate_bytes() - image;
        self.admit_into(
            queued.steering + queued.follow_up,
            queued.bytes,
            queued.image_bytes,
            text,
            image,
        )
    }

    /// Admits a new steer of `new_text_bytes` text and `new_image_bytes` images into a queue that
    /// holds `queued_count` steers and follow-ups together, `queued_text_bytes` of text and
    /// `queued_image_bytes` of images in all. Refuses it when the count would pass `max_count`, when
    /// the text is over `max_bytes` alone or with the queue, or when the images are over
    /// `max_image_bytes` alone or with the queue.
    pub fn admit_into(
        &self,
        queued_count: usize,
        queued_text_bytes: u64,
        queued_image_bytes: u64,
        new_text_bytes: u64,
        new_image_bytes: u64,
    ) -> Result<(), SteerRefused> {
        let max_bytes = self.max_bytes as u64;
        let max_image_bytes = self.max_image_bytes as u64;
        if queued_count + 1 > self.max_count {
            return Err(SteerRefused {
                key: MAX_COUNT_KEY,
                limit: self.max_count,
                cause: Cause::Count,
            });
        }
        if new_text_bytes > max_bytes {
            return Err(SteerRefused {
                key: MAX_BYTES_KEY,
                limit: self.max_bytes,
                cause: Cause::OneMessageBytes(new_text_bytes),
            });
        }
        if queued_text_bytes + new_text_bytes > max_bytes {
            return Err(SteerRefused {
                key: MAX_BYTES_KEY,
                limit: self.max_bytes,
                cause: Cause::TotalBytes,
            });
        }
        if new_image_bytes > max_image_bytes {
            return Err(SteerRefused {
                key: MAX_IMAGE_BYTES_KEY,
                limit: self.max_image_bytes,
                cause: Cause::OneMessageImageBytes(new_image_bytes),
            });
        }
        if queued_image_bytes + new_image_bytes > max_image_bytes {
            return Err(SteerRefused {
                key: MAX_IMAGE_BYTES_KEY,
                limit: self.max_image_bytes,
                cause: Cause::TotalImageBytes,
            });
        }
        Ok(())
    }
}

/// A steer or follow-up the queue refused. Its `Display` names the setting that holds the queue to
/// its cap, so the client shows the same text the daemon logs.
#[derive(Debug)]
pub struct SteerRefused {
    key: &'static str,
    limit: usize,
    cause: Cause,
}

#[derive(Debug)]
enum Cause {
    Count,
    OneMessageBytes(u64),
    TotalBytes,
    OneMessageImageBytes(u64),
    TotalImageBytes,
}

impl std::fmt::Display for SteerRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.cause {
            Cause::Count => write!(
                f,
                "steer refused: the session already holds {} ({}) steers",
                self.key, self.limit
            ),
            Cause::OneMessageBytes(bytes) => write!(
                f,
                "steer refused: this steer is {bytes} bytes, over {} ({} bytes)",
                self.key, self.limit
            ),
            Cause::TotalBytes => write!(
                f,
                "steer refused: the queued steers would hold more than {} ({} bytes)",
                self.key, self.limit
            ),
            Cause::OneMessageImageBytes(bytes) => write!(
                f,
                "steer refused: the images of this steer are {bytes} bytes, over {} ({} bytes)",
                self.key, self.limit
            ),
            Cause::TotalImageBytes => write!(
                f,
                "steer refused: the queued images would hold more than {} ({} bytes)",
                self.key, self.limit
            ),
        }
    }
}

impl std::error::Error for SteerRefused {}

/// The root chat's mail pointers: each hub envelope the root has not been pointed at yet, as one
/// `<mail-pointers>` block. The steering-poll drain and the idle `WakeWatch` share one of these, so
/// an envelope is pointed at once whichever reads it first. The pointed-up-to seq lives in the hub
/// (`Hub::mark_pointed`), so a restarted chat does not point at the same mail again.
pub struct MailPointers {
    hub: Arc<Hub>,
    agent: String,
    /// Behind a `RefCell` because `borrow_and_update` needs `&mut`; no borrow is held across an await.
    arrivals: RefCell<watch::Receiver<u64>>,
    excerpt_chars: usize,
    max_bytes: usize,
}

impl MailPointers {
    /// The pointers of the root agent `mount` names, sized by the `msg` settings.
    pub fn new(mount: frank_tools_lanes::msg::Mount, msg: &MsgSettings) -> Self {
        Self {
            arrivals: RefCell::new(mount.hub.arrivals()),
            hub: mount.hub,
            agent: mount.agent,
            excerpt_chars: msg.pointer_excerpt_chars,
            max_bytes: msg.pointer_max_bytes,
        }
    }

    /// The pointer block for the envelopes not yet pointed at, or `None` when there are none. Marks
    /// the arrivals seen, so one arrival wakes once.
    pub fn take(&self) -> Option<String> {
        self.arrivals.borrow_mut().borrow_and_update();
        let envelopes = self.hub.unpointed(&self.agent).ok()?;
        let block = pointer_block(&envelopes, self.excerpt_chars, self.max_bytes)?;
        self.hub.mark_pointed(&self.agent, block.last_seq);
        Some(block.text)
    }

    /// Whether urgent mail is waiting for the root. The steering poll reads it between tool calls, so
    /// it is a peek.
    pub fn urgent_waiting(&self) -> bool {
        self.agent == self.hub.root()
            && self
                .hub
                .unpointed(&self.agent)
                .is_ok_and(|envelopes| envelopes.iter().any(|envelope| envelope.urgent))
    }

    /// Waits for mail that has landed since the last `take`. A clone carries the seen version, so
    /// this returns at once when a send is waiting to be taken, and it never holds a borrow across
    /// the await.
    async fn arrived(&self) -> bool {
        let mut arrivals = self.arrivals.borrow().clone();
        arrivals.changed().await.is_ok()
    }
}

/// The pointer message for the root's new mail, if any. A `Custom` notice, not a user message, so
/// the chat draws it as a notice row (an earlier issue). The block is sent unwrapped: `<mail-pointers>`
/// must start the text, because the chat parses that block into pointer rows (`hub_view::pointers`),
/// and a `<system-notice>` wrapper would turn them into raw XML.
fn pointer_message(mail: Option<&MailPointers>) -> Option<Message> {
    mail.and_then(MailPointers::take)
        .map(|text| background_notice("background-task", text, None))
}

/// A settled job or task-child notice as a `Custom` message, which the chat draws as a notice row
/// (or, for a job's `details`, as its tool card) and the provider sends as user content.
fn background_notice(
    custom_type: &str,
    text: String,
    details: Option<serde_json::Value>,
) -> Message {
    Message::Custom(CustomMessage {
        custom_type: custom_type.to_owned(),
        content: UserMessageContent::Text(text),
        display: true,
        details,
        timestamp: now_ms(),
    })
}

/// Waits for new mail when the chat has pointers, else never.
async fn mail_arrived(mail: Option<&MailPointers>) -> bool {
    match mail {
        Some(mail) => mail.arrived().await,
        None => std::future::pending().await,
    }
}

/// What a daemon needs to wake this chat when a background job settles, kept apart from the chat:
/// the job registry, the settle receiver and the wake count. It holds no chat, so the chat can still
/// be taken for a command while the wait runs.
pub struct WakeWatch {
    jobs: Arc<frank_tools::jobs::Jobs>,
    children: Arc<frank_lanes::children::ChildRegistry>,
    answers: Arc<AnswerInbox>,
    mail: Option<Rc<MailPointers>>,
    settled: watch::Receiver<u64>,
    child_settled: watch::Receiver<u64>,
    answer_settled: watch::Receiver<u64>,
    spent: Rc<Cell<u64>>,
    max_consecutive_wakes: u64,
    jobs_enabled: bool,
    children_enabled: bool,
}

impl Chat {
    /// The completion watch, independent of the lifetime of a turn.
    pub fn wake_watch(&self) -> Option<WakeWatch> {
        Some(WakeWatch {
            jobs: Arc::clone(&self.jobs),
            children: Arc::clone(&self.children),
            answers: Arc::clone(&self.answers),
            mail: self.mail.clone(),
            settled: self.jobs.settled_watch(),
            child_settled: self.children.settled_watch(),
            answer_settled: self.answers.settled_watch(),
            spent: Rc::clone(&self.spent_wakes),
            max_consecutive_wakes: self.next_turn.borrow().max_consecutive_wakes,
            jobs_enabled: self.next_turn.borrow().wake_on_completion,
            children_enabled: self.next_turn.borrow().wake_on_child,
        })
    }
}

impl WakeWatch {
    /// Whether the consecutive wake count is at its cap, so no wake runs until the user speaks.
    pub fn capped(&self) -> bool {
        self.max_consecutive_wakes > 0 && self.spent.get() >= self.max_consecutive_wakes
    }

    /// Waits for the next settle of this session's jobs or children, or for a result already settled
    /// when this watch starts (a resume's). A settle of another session wakes nothing. False when the
    /// job registry is gone.
    pub async fn settled(&mut self) -> bool {
        if self.delivery_due() {
            return true;
        }
        loop {
            tokio::select! {
                changed = self.settled.changed(), if self.jobs_enabled && !self.capped() => {
                    if changed.is_err() {
                        return false;
                    }
                    if self.jobs.undelivered_here() {
                        return true;
                    }
                }
                changed = self.answer_settled.changed(), if !self.capped() => return changed.is_ok(),
                arrived = mail_arrived(self.mail.as_deref()), if self.mail.is_some() && !self.capped() => return arrived,
                changed = self.child_settled.changed(), if self.children_enabled => {
                    if changed.is_err() {
                        return false;
                    }
                    if self.children.root_pending_here() {
                        return true;
                    }
                }
                else => return std::future::pending().await,
            }
        }
    }

    /// Whether a job or child of this session has settled and is due a delivery now.
    fn delivery_due(&self) -> bool {
        (self.jobs_enabled && !self.capped() && self.jobs.undelivered_here())
            || (self.children_enabled && self.children.root_pending_here())
    }

    /// Waits, while `burst_open`, for the next thing that settles or arrives. Unlike `settled`, mail
    /// already waiting does not end it: only a send after this call does. False when a source is gone.
    pub async fn next_in_burst(&mut self) -> bool {
        let mail = self.mail.as_deref().map(|mail| {
            let mut arrivals = mail.arrivals.borrow().clone();
            arrivals.borrow_and_update();
            arrivals
        });
        let new_mail = async move {
            match mail {
                Some(mut arrivals) => arrivals.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = self.child_settled.changed() => changed.is_ok(),
            changed = self.settled.changed(), if self.jobs_enabled => changed.is_ok(),
            changed = self.answer_settled.changed() => changed.is_ok(),
            arrived = new_mail => arrived,
        }
    }

    /// Whether this chat's finished children can wait for the rest of their burst: one of its
    /// results is undelivered, another of its children still runs, and nothing waits that is due at
    /// once (a failed or BLOCKED result, urgent mail, an ask answer). It claims nothing.
    pub fn burst_open(&self) -> bool {
        if !self.children_enabled
            || self.answers.has_queued()
            || self
                .mail
                .as_deref()
                .is_some_and(MailPointers::urgent_waiting)
        {
            return false;
        }
        let (mut pending, mut running) = (false, false);
        for row in self.children.snapshot_here() {
            if row.parent.is_some() {
                continue;
            }
            match &row.phase {
                Phase::Spawned | Phase::Running => running = true,
                Phase::Settled(result) => {
                    if result.status != ChildStatus::Completed
                        || result.output.split_whitespace().next() == Some("BLOCKED")
                    {
                        return false;
                    }
                    pending = true;
                }
                Phase::Delivered(_) => {}
            }
        }
        pending && running
    }

    /// The messages of the jobs and answers settled since the last take. A take that finds any counts
    /// one wake, as `Chat::next_completion` does.
    pub fn take(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        if !self.capped() {
            if self.jobs_enabled {
                messages = settled_messages(&self.jobs);
            }
            messages.extend(self.answers.drain());
            messages.extend(pointer_message(self.mail.as_deref()));
        }
        let woke = !messages.is_empty();
        if self.children_enabled
            && let Some(message) = claim_children(&self.children)
        {
            messages.push(message);
        }
        if woke {
            self.spent.set(self.spent.get() + 1);
        }
        messages
    }
}

/// Every job settled since the last call, as one `Custom` notice message for the whole batch: its
/// text is each job's completion text, a blank line between them, and its details are the batch's
/// `notice_details`. It is not a user message, so the chat draws it as a card (an earlier issue). An
/// empty batch makes no message.
fn settled_messages(jobs: &frank_tools::jobs::Jobs) -> Vec<Message> {
    let batch = jobs.drain_for_notice();
    if batch.is_empty() {
        return Vec::new();
    }
    let text = batch
        .iter()
        .map(|(summary, outcome)| frank_tools::jobs::completion_text(summary, outcome))
        .collect::<Vec<_>>()
        .join("\n\n");
    vec![background_notice(
        "background-job",
        frank_tools_lanes::tools::task::card::notice_text(&text),
        Some(frank_tools::jobs::notice_details(&batch)),
    )]
}

fn completion_messages(
    jobs: &frank_tools::jobs::Jobs,
    children: &frank_lanes::children::ChildRegistry,
    answers: &AnswerInbox,
    mail: Option<&MailPointers>,
) -> Vec<Message> {
    let mut messages = settled_messages(jobs);
    messages.extend(answers.drain());
    messages.extend(pointer_message(mail));
    if let Some(message) = claim_children(children) {
        messages.push(message);
    }
    messages
}

/// `settled_children_message` for the results the root has not received.
fn claim_children(children: &frank_lanes::children::ChildRegistry) -> Option<Message> {
    let settled = children.drain_for(None);
    settled_children_message(settled)
}

/// One `Custom` notice for every child that settled since the last take, not a user message, so the
/// chat draws a notice row (an earlier issue). Its text is shaped by the reference's `prompts/tools/async-result.md`:
/// a `<system-notice>` naming the count, then one `── Job <id> ──` block per child in completion
/// order. One turn reads the whole batch, where a message per child costs a turn per child.
/// `frank_tools_lanes::tools::task::card` owns that format's two halves.
fn settled_children_message(
    settled: Vec<(
        frank_lanes::children::ChildId,
        frank_lanes::children::ChildResult,
    )>,
) -> Option<Message> {
    if settled.is_empty() {
        return None;
    }
    Some(background_notice(
        "background-task",
        frank_tools_lanes::tools::task::card::delivery_text(&settled),
        None,
    ))
}

/// The source of background job messages for one agent: every job it settled since the last
/// poll, each delivered once as a custom notice (`background-job`, an earlier issue), never a user message. `wake` also hands over the receiver that wakes the
/// agent when a job settles.
pub(super) fn background_jobs(
    jobs: Arc<frank_tools::jobs::Jobs>,
    children: Arc<frank_lanes::children::ChildRegistry>,
    answers: Arc<AnswerInbox>,
    mail: Option<Rc<MailPointers>>,
    wake: bool,
) -> BackgroundJobs {
    let settled = wake.then(|| jobs.settled_watch());
    let child_settled = wake.then(|| children.settled_watch());
    let urgent = mail
        .clone()
        .map(|mail| Rc::new(move || mail.urgent_waiting()) as UrgentPeek);
    let landed: RequestHold = {
        let jobs = Arc::clone(&jobs);
        Rc::new(move || -> BoxFuture<'static, ()> {
            let jobs = Arc::clone(&jobs);
            Box::pin(async move { jobs.reads_landed().await })
        })
    };
    BackgroundJobs {
        landed,
        messages: Rc::new(move || completion_messages(&jobs, &children, &answers, mail.as_deref())),
        settled,
        child_settled,
        urgent,
    }
}

/// The role block a child's system prompt ends with: the role's prompt fragments, else its body,
/// with its `{{#if factory}}` and `{{#if plain}}` blocks kept for `factory`.
pub(super) fn role_block(seat: &Seat, factory: bool) -> String {
    let body = if seat.spec.prompt_fragments.is_empty() {
        seat.body.clone()
    } else {
        seat.spec.prompt_fragments.join("\n\n")
    };
    let body = frank_loader::template::render_factory(&body, factory);
    format!("§ Role\n{body}")
}

/// Takes the warnings the role's command hooks have raised so far.
pub(super) fn drain(warnings: &command_hooks::Warnings) -> Vec<String> {
    warnings
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain(..)
        .collect()
}

/// The models and thinking level one launch of `seat` resolves, by the one precedence rule in
/// `frank_loader::models`: `launch` (the chat's explicit model choice), the seat's playbook, the
/// profile's rows, then the seat's own models. A playbook that fails to load is a diagnostic.
///
/// The daemon reads it too, to send a placed lane the route it would walk here.
pub fn launch_models(
    seat: &Seat,
    launch: Option<&str>,
    generation: &Generation,
) -> models::Resolved {
    let selected = generation.setup.selected_profile();
    let mut diagnostics = Vec::new();
    let playbook = seat
        .spec
        .playbook
        .as_deref()
        .and_then(|name| selected.playbook(name, &mut diagnostics));
    let mut resolved = models::resolve(&models::Request {
        role: &seat.name,
        launch,
        launch_thinking: None,
        playbook: playbook.as_ref(),
        profile: Some(&selected.profile),
        role_models: &seat.models,
        role_thinking: generation
            .settings()
            .thinking_levels_by_role
            .get(&seat.name)
            .and_then(|level| ThinkingLevel::from_name(level))
            .or(seat.thinking_level),
        model_roles: &generation.settings().model_roles,
    });
    diagnostics.append(&mut resolved.diagnostics);
    resolved.diagnostics = diagnostics;
    resolved
}

/// The thinking level a launch starts at when neither the run nor a saved session names one: the level
/// `launch` resolved, else the root role's, else `defaultThinkingLevel`.
///
/// The daemon reads it too, to send a placed lane the level it would start at here.
pub fn launch_level(
    launch: Option<&models::Resolved>,
    settings: &frank_settings::Settings,
) -> ThinkingLevel {
    launch.and_then(|launch| launch.thinking).unwrap_or_else(|| {
        settings
            .thinking_levels_by_role
            .get(ROOT_ROLE)
            .and_then(|level| ThinkingLevel::from_name(level))
            .unwrap_or(settings.default_thinking_level)
    })
}

/// What a role's `skills.toml`, `role.toml` `rules` and `context` select for the children launched
/// from it. A role that selects no skills gets none, and one that selects no rules gets the
/// always-apply rules only, so a leaf loads only what its seat names, and it takes the settings'
/// context files.
pub(crate) struct RoleKit {
    pub(crate) skills: RoleSkills,
    pub(crate) rules: Vec<rules::RuleFile>,
    pub(crate) context_files: Vec<context::ContextFile>,
}

impl RoleKit {
    pub(crate) fn of(
        seat: &Seat,
        generation: &Generation,
        loaded: &super::setup_providers::LoadedRules,
        warnings: &mut Vec<String>,
    ) -> Self {
        let skills = skills::for_role(
            &generation.skills,
            seat.spec.skills_autoload.as_deref(),
            seat.skills_catalog.as_deref(),
            warnings,
        );
        Self {
            skills,
            rules: crate::prompt::seat_rules(
                loaded.rules.clone(),
                seat.rules.as_deref(),
                seat.persona_mode,
                seat.always_rules,
                warnings,
            ),
            context_files: loaded.context.clone(),
        }
    }
}

/// The lane's role text: the role block, then each autoloaded skill's body with its path, then the
/// shared `§ Context` section apart, which `prompt::insert_role` puts in its own block. A
/// replace-mode seat's prompt is the role text as it stands, so there the section follows the skills.
pub(crate) fn role_text(
    seat: &Seat,
    context: Option<&str>,
    kit: &RoleKit,
    warnings: &mut Vec<String>,
    factory: bool,
) -> crate::prompt::RoleText<'static> {
    let mut text = role_block(seat, factory);
    for name in seat.spec.skills_autoload.as_deref().unwrap_or(&[]) {
        let name = skills::entry_name(name);
        if let Some(skill) = kit.skills.catalog.iter().find(|skill| skill.name == name) {
            match std::fs::read_to_string(&skill.file_path) {
                Ok(content) => match frank_loader::frontmatter::parse(&content) {
                    Ok(front) => text.push_str(&format!(
                        "\n\n{}\n\n---\n\nSkill: {}",
                        front.body,
                        skill.location()
                    )),
                    Err(error) => warnings.push(format!("warning: skill {name}: {error}")),
                },
                Err(error) => warnings.push(format!("warning: skill {name}: {error}")),
            }
        }
    }
    let mut task_context = context
        .map(str::trim)
        .filter(|context| !context.is_empty())
        .map(|context| format!("§ Context\n{context}"));
    if matches!(seat.persona_mode, frank_loader::PersonaMode::Replace)
        && let Some(context) = task_context.take()
    {
        text.push_str("\n\n");
        text.push_str(&context);
    }
    crate::prompt::RoleText {
        role: text.into(),
        context: task_context,
    }
}
