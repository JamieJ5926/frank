//! Which thread builds the document. The serve loop owns [`Source`]: it follows the sessions, drains
//! their events, walks the root chat's replies and captures a tick's inputs. The `frank-panel-writer`
//! thread owns [`PanelFeed`]: every change to it is a job on that one FIFO writer, submitted in the
//! order the loop made it, so a tick's document sees every change made before it.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, PoisonError};

use frank_fs::ordered_writer::OrderedWriter;
use frank_panel_wire::{
    AgentOrigin, DeviceInfo, LaneInfo, MachineInfo, PanelState, PoolView, ReplyLine, SessionPhase,
    SessionRowView, SubagentState,
};
use frank_types::ModelKey;
use tokio::sync::oneshot;

use super::{Identity, PanelFeed, Published, SessionFacts, Source, TickFill};
use crate::registry::{Registry, SessionEntry};

/// `None` when the writer thread could not start.
fn writer() -> Option<&'static OrderedWriter> {
    static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            OrderedWriter::start("frank-panel-writer")
                .inspect_err(|error| {
                    eprintln!("frank-daemon: cannot start the panel writer thread: {error}");
                })
                .ok()
        })
        .as_ref()
}

/// The focused session as the loop captured it: a loaded chat cannot leave the loop's thread.
enum Focus {
    None,
    Loaded {
        id: String,
        identity: Box<Identity>,
        chars_per_token: u64,
        replies: Vec<ReplyLine>,
    },
    Unloaded {
        id: String,
        /// The model the session last ran on, from its descriptor.
        model: String,
    },
}

/// The inputs of one document, all owned, so the writer thread can build it.
struct Tick {
    focus: Focus,
    /// Shared with the lane runtime's panel cache; the writer thread takes its own copy.
    lanes: Vec<Arc<LaneInfo>>,
    sessions: Vec<SessionRowView>,
    devices: Vec<DeviceInfo>,
    machine: Option<MachineInfo>,
    fill: TickFill,
}

impl Source {
    /// Queues one change of the feed on the panel writer. It never waits.
    pub(super) fn job(&self, job: impl FnOnce(&mut PanelFeed) + Send + 'static) {
        let feed = Arc::clone(&self.feed);
        // A dead writer drops the job, and with it any reply channel the job holds.
        if let Some(writer) = writer() {
            let _ = writer
                .submit(move || job(&mut feed.lock().unwrap_or_else(PoisonError::into_inner)));
        }
    }

    /// Captures one tick's inputs and queues the job that builds the document for the session the
    /// panel focuses and sends it on `feed` when it, the pool or the panel count changed. The
    /// receiver resolves after the send, or with an error when the job panicked.
    ///
    /// The focus is the most recently used session, which is what an operator running one chat
    /// and one panel expects to watch: `frank daemon ps` orders the same way. The lanes are the
    /// daemon's whole roster, so a lane a `frank lane spawn` started reaches the panel with no chat
    /// holding it, and the document outlives the chat that started a lane. No session at all takes
    /// the sessionless facts, so the lanes and the `devices` and `machine` sections still publish,
    /// and the Devices tab draws on a daemon nobody has chatted with yet.
    ///
    /// A most recent session that is unloaded keeps the session sections of the last document and
    /// moves only `devices`, `machine` and the lanes on. With no document published yet it takes
    /// the sessionless facts too.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish(
        &mut self,
        registry: &Registry,
        lanes: Vec<Arc<LaneInfo>>,
        devices: Vec<DeviceInfo>,
        machine: Option<MachineInfo>,
        mut fill: TickFill,
        pool: PoolView,
        panel_clients: usize,
        feed: Published,
    ) -> oneshot::Receiver<()> {
        let sessions =
            registry.sessions(lanes.iter().map(|lane| (lane.parent.as_deref(), lane.state)));
        let focused = registry.most_recent();
        self.catch_up_replies(registry, focused.as_deref());
        fill.asks = registry.live_root_asks();
        let tick = Tick {
            focus: focused.map_or(Focus::None, |entry| self.focus(&entry)),
            lanes,
            sessions,
            devices,
            machine,
            fill,
        };
        let (done, sent) = oneshot::channel();
        // The document starts background reads (the proxy rows, the token usage) on the ambient runtime,
        // which the writer thread enters for the job.
        let runtime = tokio::runtime::Handle::current();
        self.job(move |state| {
            let _runtime = runtime.enter();
            if let Some(document) = state.document_for(tick) {
                feed.send_replace(Some(crate::with_pool(&document, &pool, panel_clients)));
            } else {
                // The document did not change, but the pool or the panel count may have: the feed's
                // dedupe ignores `pool` and `panel_clients`, so a changed one is sent over the last
                // document handed out.
                let current = feed.borrow().clone();
                if let Some(current) = current
                    && (current.pool.as_ref() != Some(&pool)
                        || current.panel_clients != panel_clients)
                {
                    feed.send_replace(Some(crate::with_pool(&current, &pool, panel_clients)));
                }
            }
            let _ = done.send(());
        });
        sent
    }

    /// What the registry and the chat hold about the focused session.
    fn focus(&self, entry: &SessionEntry) -> Focus {
        let id = entry.id().to_owned();
        let Some(chat) = entry.chat() else {
            return Focus::Unloaded {
                id,
                model: entry.descriptor().model.clone(),
            };
        };
        let (reasoning, thinking) = chat.thinking();
        let (session_id, name) = {
            let descriptor = entry.descriptor();
            (descriptor.id.clone(), descriptor.title.clone())
        };
        Focus::Loaded {
            identity: Box::new(Identity {
                id: Some(session_id),
                name,
                turns: entry.turns(),
                queued: usize::from(entry.queued()),
                messages_queued: {
                    let (steering, follow_up) = chat.queued_texts();
                    !steering.is_empty() || !follow_up.is_empty()
                },
                running: entry.running(),
                awaiting_approval: frank_extensions::hooks::approvals_waiting(
                    &chat.approval_session(),
                ) > 0,
                waiting_on_ask: entry.asks_waiting() > 0,
                model_id: chat.model_id(),
                provider: Some(chat.provider()),
                thinking_level: reasoning.then(|| thinking.name().to_owned()),
                window_tokens: chat.context_window(),
                jobs: entry.job_summaries(),
            }),
            chars_per_token: chat.chars_per_token(),
            replies: self.replies_view(&id),
            id,
        }
    }
}

impl PanelFeed {
    /// The document for one tick, when it differs from the last one.
    fn document_for(&mut self, tick: Tick) -> Option<Arc<PanelState>> {
        let Tick {
            focus,
            lanes,
            mut sessions,
            mut devices,
            machine,
            mut fill,
        } = tick;
        let asks = std::mem::take(&mut fill.asks);
        // Copies the rows the panel cache still holds, here on the writer thread and not the loop's.
        let lanes: Vec<LaneInfo> = lanes.into_iter().map(Arc::unwrap_or_clone).collect();
        self.count_device_lanes(&mut devices, &lanes);
        self.count_device_slots(&mut devices, &fill.build_queue);
        let agents = self.agents(&lanes);
        let mut running: HashMap<&str, u32> = HashMap::new();
        for agent in &agents {
            if agent.origin == AgentOrigin::Task
                && agent.state == SubagentState::Running
                && let Some(parent) = agent.parent.as_deref()
            {
                *running.entry(parent).or_default() += 1;
            }
        }
        for session in &mut sessions {
            session.children += running.get(session.id.as_str()).copied().unwrap_or(0);
        }
        let mut facts = match focus {
            Focus::Loaded {
                id,
                identity,
                chars_per_token,
                replies,
            } => {
                let mut facts = self
                    .fold_mut(&id)
                    .facts(*identity, lanes, chars_per_token, replies);
                facts.asks = asks;
                facts
            }
            Focus::Unloaded { id, model } => {
                self.fold_mut(&id);
                if self.has_published() {
                    fill.asks = asks;
                    return self.refresh_machines(devices, machine, lanes, sessions, agents, fill);
                }
                // A most recent session that has not loaded yet still names the model its root ran on,
                // so the root row shows it after a restart, before any chat has opened the session.
                let mut facts = sessionless_facts(lanes);
                (facts.provider, facts.model_id) = descriptor_model(&model);
                facts.asks = asks;
                facts
            }
            Focus::None => {
                let mut facts = sessionless_facts(lanes);
                facts.asks = asks;
                facts
            }
        };
        facts.devices = devices;
        facts.machine = machine;
        self.next_document(&facts, &sessions, &agents, fill)
    }
}

/// A session descriptor's `model`, the model the session last ran on: `provider/id`, split into its
/// provider and id. A bare id has no provider.
fn descriptor_model(model: &str) -> (Option<String>, String) {
    match model.parse::<ModelKey>() {
        Ok(key) => (Some(key.provider), key.model),
        Err(_) => (None, model.to_owned()),
    }
}

/// The facts for a document with no loaded conversation: the session sections are empty, as for a
/// daemon that holds no session at all, and the lanes still reach the panel. The model is filled in
/// by the caller from the session's descriptor, when there is one.
/// `frank lane spawn` can start a lane before any chat, and the panel must show it then.
fn sessionless_facts(lanes: Vec<LaneInfo>) -> SessionFacts {
    SessionFacts {
        id: None,
        name: None,
        turn: 0,
        queued: 0,
        phase: SessionPhase::Idle,
        started_at_ms: None,
        last_event_ms: None,
        live: None,
        model_id: String::new(),
        provider: None,
        thinking_level: None,
        window_tokens: None,
        last_reply: None,
        retry: None,
        compaction: None,
        todos: Vec::new(),
        asks: Vec::new(),
        jobs: Vec::new(),
        subagents: Vec::new(),
        lanes,
        chars_per_token: 4,
        devices: Vec::new(),
        machine: None,
        replies: Vec::new(),
    }
}
