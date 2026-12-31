//! One session the daemon holds: its descriptor, the chat when it is loaded, and the live state
//! a client observes.
//!
//! An entry exists for every descriptor the daemon recovered and for every session a client opens.
//! Its chat is present only while the session is loaded, so "unloaded" is a `None` chat rather
//! than a second flag that could disagree with it. One thread owns every entry, so the state is a
//! `Cell`/`RefCell` rather than a lock, and the entry is shared by `Rc`.
//!
//! The id is fixed: it is the key the registry files the entry under and the name a client
//! addresses. A command that moves the chat to a different session (`/new`, `/switch`) therefore
//! makes a new entry and moves the chat into it, instead of renaming this one.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/entry.rs` and the `SessionEntry` half of
//! `registry.rs` at b134a9536. Reshaped: the run engine, host tools, hook tally, todo store and
//! attach-retention fields are gone, the chat is an `Rc<Chat>` held on the daemon's own
//! `LocalSet`, and the descriptor is the entry's one durable identity.

use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, PoisonError};
use std::sync::atomic::{AtomicU64, Ordering};

use frank_runtime::panel::{PhaseInputs, phase};
use frank_runtime::runtime::{Chat, SteerCaps};
use frank_session::session::{Revision, SessionReader};
use frank_tools_lanes::tools::ask::{AskRequest, OpenQuestion};
use frank_rpc::protocol::{
    AskRow, BtwOutcome, ChatBuild, LiveState, RpcResponse, ServerMsg, SessionSnapshot, SessionStatus,
    TranscriptWindow, questions_for_minor,
};
use frank_rpc::window::round_at_ms;
use frank_types::now_ms;
use frank_panel_wire::SessionPhase;
use frank_types::{AgentEvent, Answer, ImageContent, Message, Question};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::descriptor::Descriptor;

/// What an attached connection does with an ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Shows the ask to a person, who answers it. The default for a chat or an attach.
    Interactive,
    /// Has no picker and answers every ask with an empty answer.
    Headless,
    /// Follows the session and never answers, as the panel feed does.
    Observer,
}

/// An ask sent to clients and not yet answered.
struct PendingAsk {
    reply: oneshot::Sender<Vec<Answer>>,
    questions: Vec<Question>,
    other_label: String,
    /// The tool call id the ask answers.
    question: Option<String>,
    /// Raised again from the transcript, so its answer is delivered into the chat as a message.
    restored: bool,
}

/// The queue one attached connection reads, `daemon.subscriberQueueDepth` messages deep. A send to a
/// full queue drops the event (see `deliver`), and a subscriber whose receiver is gone is dropped by
/// the send that finds it so.
/// A depth of 0 is no limit: a channel cannot be unbounded and still share the `Sender` type, so the
/// limit is the largest one tokio allows.
pub(crate) fn subscriber_channel(depth: usize) -> (Sender<ServerMsg>, Receiver<ServerMsg>) {
    tokio::sync::mpsc::channel(if depth == 0 { Semaphore::MAX_PERMITS } else { depth })
}

struct Subscriber {
    id: u64,
    sender: Sender<ServerMsg>,
    role: Role,
    /// The build the client reported at attach. `None` when it reported none.
    build: Option<String>,
    /// The protocol minor the peer's hello named, 0 until it names one. A peer below
    /// `ASK_DETAIL_MINOR` gets questions without `detail` and `picture`, which its `Question`
    /// refuses as unknown fields.
    minor: u32,
    /// Events dropped outright since the connection that reads this queue last resynced. That
    /// connection takes and clears the count when it writes the next event, and sends the client a
    /// `Resync` with it.
    missed: Arc<AtomicU64>,
    /// The id of the session this subscription is on, shared with the connection that holds it.
    /// `move_subscribers_to` and `move_subscriber` write it.
    session: Rc<RefCell<String>>,
}

/// Queue `message` for `subscriber`. A full queue drops it and counts it in `missed`; the connection that
/// reads the queue then sends the client one `Resync` with the count, or closes if its peer cannot read
/// one. Only a closed queue reports false, which is the caller dropping that subscriber.
fn deliver(session: &str, subscriber: &Subscriber, message: ServerMsg) -> bool {
    match subscriber.sender.try_send(message) {
        Ok(()) => true,
        Err(TrySendError::Closed(_)) => false,
        Err(TrySendError::Full(_)) => {
            // Logged once per episode: the first drop since the connection last resynced.
            if subscriber.missed.fetch_add(1, Ordering::Relaxed) == 0 {
                let depth = subscriber.sender.max_capacity();
                let pending = depth - subscriber.sender.capacity();
                eprintln!(
                    "frank-daemon: session {session}: subscriber queue full at depth {depth} ({pending} events pending); the event is dropped and the client stays attached and resyncs when it reads"
                );
            }
            true
        }
    }
}

/// The `ServerMsg::Ask` one subscriber reads: its questions omit `detail` and `picture` when the
/// peer's hello names a minor below `ASK_DETAIL_MINOR`, whose `Question` refuses those fields.
fn ask_message(
    ask: u64,
    id: &str,
    questions: &[Question],
    other_label: &str,
    preview: Option<&str>,
    minor: u32,
) -> ServerMsg {
    ServerMsg::Ask {
        ask,
        id: id.to_owned(),
        questions: questions_for_minor(minor, questions),
        other_label: other_label.to_owned(),
        preview: preview.map(str::to_owned),
    }
}

/// A command's hold on the session's chat, from take to put_back. Dropped with its chat still in it
/// (a panic or a dropped task), it loses the chat and clears the flags, so the session loads again
/// from its file. A hold that began a turn (a `!` run) ends that turn too.
pub struct ChatHold<'a> {
    entry: &'a SessionEntry,
    chat: Option<Chat>,
    turn: bool,
}

impl Deref for ChatHold<'_> {
    type Target = Chat;

    fn deref(&self) -> &Chat {
        self.chat
            .as_ref()
            .expect("a hold's chat is present until put_back or drop")
    }
}

impl DerefMut for ChatHold<'_> {
    fn deref_mut(&mut self) -> &mut Chat {
        self.chat
            .as_mut()
            .expect("a hold's chat is present until put_back or drop")
    }
}

impl ChatHold<'_> {
    /// Put the chat back in the entry and end the hold.
    pub fn put_back(mut self) {
        if let Some(chat) = self.chat.take() {
            self.entry.put_chat(chat);
        }
    }

    /// Apply a staged reload under the exclusive hold and return the chat on success or failure.
    pub(crate) async fn apply_reload(mut self) {
        let outcome = self.reload().await;
        let entry = self.entry;
        self.put_back();
        if let Err(error) = outcome {
            eprintln!("frank-daemon: session {}: reload: {error:#}", entry.id());
        }
    }

    /// Take the chat out of the hold for its new owner, and end the hold without touching the
    /// entry's flags: the caller settles those.
    pub fn into_chat(mut self) -> Chat {
        self.chat
            .take()
            .expect("a hold's chat is present until put_back or drop")
    }
}

impl Drop for ChatHold<'_> {
    fn drop(&mut self) {
        if self.chat.is_some() {
            self.entry.release_lost_chat(self.turn);
        }
    }
}

/// What a snapshot reads from the chat.
#[derive(Clone)]
struct ChatFields {
    model_id: String,
    provider: String,
    chain: bool,
    reasoning: bool,
    thinking: String,
    context_window: Option<u64>,
    steers: Vec<String>,
    follow_ups: Vec<String>,
}

impl ChatFields {
    fn of(chat: &Chat) -> Self {
        let (reasoning, thinking) = chat.thinking();
        let (steers, follow_ups) = chat.queued_texts();
        Self {
            model_id: chat.model_id(),
            provider: chat.provider(),
            chain: chat.chain().is_some(),
            reasoning,
            thinking: thinking.name().to_owned(),
            context_window: chat.context_window(),
            steers,
            follow_ups,
        }
    }
}

/// What an attach reads while a `!` run holds the chat: taken with the chat in hand, read-only.
pub(crate) struct HeldView {
    reader: Arc<Mutex<SessionReader>>,
    revision: Revision,
    bash_run_cap: usize,
    mirror_max_bytes: usize,
    fields: ChatFields,
    header: Option<serde_json::Value>,
    /// The subscriptions bound during the hold, which are owed what it appends.
    late: RefCell<Vec<u64>>,
}

impl HeldView {
    fn of(chat: &Chat) -> anyhow::Result<Self> {
        let reader = chat.session_reader()?;
        Ok(Self {
            revision: reader.revision().clone(),
            reader: Arc::new(Mutex::new(reader)),
            bash_run_cap: chat.bash_run_context_bytes(),
            mirror_max_bytes: chat.mirror_max_bytes(),
            fields: ChatFields::of(chat),
            header: serde_json::to_value(chat.session_header()).ok(),
            late: RefCell::new(Vec::new()),
        })
    }

    /// The stored history's tail within the client's budget, with its window's `round`, read on the
    /// blocking pool.
    pub(crate) async fn history_page(
        &self,
        max_bytes: Option<usize>,
    ) -> anyhow::Result<((Vec<Message>, usize, usize, u64), bool)> {
        let cap = self.bash_run_cap;
        let budget = max_bytes.map_or(self.mirror_max_bytes, |asked| asked.min(self.mirror_max_bytes));
        let reader = Arc::clone(&self.reader);
        tokio::task::spawn_blocking(move || {
            let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
            let page = reader.context_page(Some(cap), budget)?;
            let round = reader.round_open_at(round_at_ms(&page.0))?;
            Ok((page, round))
        })
        .await?
    }

    pub(crate) fn header(&self) -> Option<serde_json::Value> {
        self.header.clone()
    }

    /// Owes `subscription` what the hold appends. Call it with no await since the `holds` check.
    pub(crate) fn follow(&self, subscription: u64) {
        self.late.borrow_mut().push(subscription);
    }
}

/// Shared by a chat's approval watcher and the entry it is on: the entry the watcher asks whether a
/// client is attached. Held weakly, so a watcher never keeps a session alive.
pub(super) type ApprovalOwner = Rc<RefCell<Weak<SessionEntry>>>;

/// Whether the chat can no longer read its history back, read here and now.
fn history_unreadable(chat: &Chat) -> bool {
    chat.session_reader()
        .and_then(|reader| reader.context_page(None, 0))
        .is_err()
}

pub struct SessionEntry {
    id: String,
    descriptor: RefCell<Descriptor>,
    /// The chat, `None` while the session is unloaded.
    chat: RefCell<Option<Rc<Chat>>>,
    /// Whether a command has taken the chat out and not put it back. The entry then has no chat
    /// and no turn, the same as an unloaded session, but loading it again would put a second chat
    /// on the file the command is writing.
    chat_out: Cell<bool>,
    /// Whether the completed reply still holds its chat to apply an explicit reload.
    turn_reloading: Cell<bool>,
    /// The view a `!` run's hold left for attaches, `None` outside one.
    held: RefCell<Option<Rc<HeldView>>>,
    /// The job registry of the chat a command holds out, so its running jobs stay listed while it is out.
    held_jobs: RefCell<Option<std::sync::Arc<frank_tools::jobs::Jobs>>>,
    /// Whether the session file is known to have been written, so a missing one was deleted.
    written: Cell<bool>,
    /// Whether a turn is running. A turn clears it when it ends, so a cancel cannot leave it set.
    running: Cell<bool>,
    /// Whether an admitted turn is waiting for a running slot.
    queued: Cell<bool>,
    /// Whether the running turn waits out a reload's drain before its next model request.
    parked: Cell<bool>,
    /// When the waiting turn was admitted, in epoch milliseconds; 0 when no turn waits.
    queued_at_ms: Cell<u64>,
    /// Whether the daemon is compacting the session with no turn in flight.
    compacting: Cell<bool>,
    /// Whether an idle compaction claimed the session, so a message or command can cancel it.
    idle_compacting: Cell<bool>,
    /// Whether a message or command cancelled the last idle compaction, so it, not the compaction's
    /// end, sends the held steers.
    idle_yielded: Cell<bool>,
    /// The `Chat::idle_compaction_marker` the last idle compaction claimed, so the same state is not compacted twice.
    idle_marker: RefCell<Option<String>>,
    /// The id of the turn running or waiting, `None` when the session has no turn.
    turn: RefCell<Option<String>>,
    /// The number the next turn's id is minted from.
    next_turn: Cell<u64>,
    /// The status last broadcast, so a change that leaves the triple as it was sends nothing.
    last_status: RefCell<Option<SessionStatus>>,
    /// The generation of the conversation a client's snapshot was built from. It is bumped when
    /// the conversation is replaced under an attached client, which is the client's signal to
    /// reattach.
    generation: Cell<u64>,
    /// The steers a client sent with an id and the daemon has not yet seen land as a user message,
    /// oldest first: the client id and the text it sent. Cleared with the turn, because a steer the
    /// turn never drained has no message to echo.
    pending_steers: RefCell<Vec<(String, String)>>,
    /// Steers sent while a compaction holds the chat, delivered as the next turn's prompt when it ends.
    held_steers: RefCell<Vec<String>>,
    /// Typed messages accepted while a turn runs, oldest first, that the model has not yet seen as a
    /// user message. A queued line withdrawn with `ClearQueue` leaves this pen without an ask, so only
    /// text that landed is recorded; cleared with the turn.
    unlanded: RefCell<Vec<String>>,
    /// `daemon send --no-wait` acks waiting for their prompt's transcript line. Woken with the turn's
    /// own user message once it is queued for the writer; dropped when a turn ends without one.
    prompt_landed: RefCell<Vec<oneshot::Sender<Message>>>,
    /// Inbox answers held while a compaction has the chat, as `(ask id, answer)`: the inbox item is
    /// settled before the held text goes out, so the ask they belong to is recorded here while the
    /// question is still open and reopened when the held turn starts.
    held_answers: RefCell<Vec<(String, String)>>,
    /// The token of the running or queued turn, or of a `/compact` or `/handoff` outside one.
    cancel: RefCell<Option<CancellationToken>>,
    /// Whether the user stopped the running or queued turn. Any other cancel of its token leaves this unset.
    user_stopped: Cell<bool>,
    /// Whether the running or queued turn is an ask round. A typed message sent meanwhile is queued
    /// on the chat and the round is cut so the message is answered first.
    ask_round: Cell<bool>,
    /// Whether the turn ran an ask round that was cut for a typed message queued on the chat: the
    /// turn answers that message before it ends, and the round resumes only after.
    continue_after_round: Cell<bool>,
    /// The newest valid hand-off block the running turn wrote, kept for a handover cut to carry.
    round_reply: RefCell<Option<String>>,
    /// One sender per attached connection, under the id `subscribe` returned.
    subscribers: RefCell<Vec<Subscriber>>,
    next_subscriber: Cell<u64>,
    /// The turns this daemon ran for the session since it loaded it.
    turns: Cell<u64>,
    /// A reply that must land after the running turn ended: the answer to an `abort` a client
    /// sent mid-turn, which would otherwise tell the client the session is idle before it is.
    /// Keyed by the asking connection's subscription and its request id, so no connection takes another's reply.
    settle_reply: RefCell<HashMap<(u64, u64), RpcResponse>>,
    /// The wait that wakes the chat when background jobs settle, `None` when none runs.
    wake: RefCell<Option<CancellationToken>>,
    /// The running `/btw` side question's cancel, `None` when none runs. A side question owns its
    /// snapshot, so it outlives a turn change and never holds the chat.
    btw: RefCell<Option<CancellationToken>>,
    /// The last terminal outcome of a side question (`Answer`, `Failed`, `Cancelled`), kept for a client
    /// whose queue dropped its broadcast: the attach snapshot carries it. Cleared when the next one starts.
    btw_last: RefCell<Option<BtwOutcome>>,
    /// Build warnings (a broken rule file among them) not yet shown to a client: the next `Attached`
    /// reply carries them once.
    attach_warnings: RefCell<Vec<String>>,
    /// Bumped on every change a wake waits on: a turn starts or ends, a client attaches or
    /// detaches, or a chat is put in place.
    gate: watch::Sender<u64>,
    /// The receiver of the asks the chat's `ask` tool raises. A turn takes it while it runs and
    /// puts it back when the turn ends.
    asks: RefCell<Option<UnboundedReceiver<AskRequest>>>,
    /// The session the approval watcher of this entry's chat asks whether a client is attached. A
    /// chat that moves to another session (`/new`, `/resume`) repoints it, so the watcher follows the chat.
    approval_owner: RefCell<Option<ApprovalOwner>>,
    /// The ask forwarder a turn left running, which the next turn awaits before it takes the receiver.
    asks_forwarder: RefCell<Option<tokio::task::JoinHandle<()>>>,
    /// The asks broadcast to clients and not yet answered, by the number they were sent under.
    pending_asks: RefCell<HashMap<u64, PendingAsk>>,
    next_ask: Cell<u64>,
    /// Whether the last unload closed an ask, whose question stays open in the transcript.
    left_asking: Cell<bool>,
    /// The restored questions answered and not yet delivered into the chat, so a read of the open
    /// questions that was under way does not raise one again.
    answering: RefCell<HashSet<String>>,
}
impl SessionEntry {
    pub fn new(descriptor: Descriptor) -> Self {
        Self {
            id: descriptor.id.clone(),
            descriptor: RefCell::new(descriptor),
            chat: RefCell::new(None),
            chat_out: Cell::new(false),
            turn_reloading: Cell::new(false),
            held: RefCell::new(None),
            held_jobs: RefCell::new(None),
            written: Cell::new(false),
            running: Cell::new(false),
            queued: Cell::new(false),
            parked: Cell::new(false),
            queued_at_ms: Cell::new(0),
            compacting: Cell::new(false),
            idle_compacting: Cell::new(false),
            idle_yielded: Cell::new(false),
            idle_marker: RefCell::new(None),
            turn: RefCell::new(None),
            next_turn: Cell::new(0),
            last_status: RefCell::new(None),
            generation: Cell::new(0),
            pending_steers: RefCell::new(Vec::new()),
            held_steers: RefCell::new(Vec::new()),
            unlanded: RefCell::new(Vec::new()),
            prompt_landed: RefCell::new(Vec::new()),
            held_answers: RefCell::new(Vec::new()),
            cancel: RefCell::new(None),
            user_stopped: Cell::new(false),
            ask_round: Cell::new(false),
            continue_after_round: Cell::new(false),
            round_reply: RefCell::new(None),
            subscribers: RefCell::new(Vec::new()),
            next_subscriber: Cell::new(0),
            turns: Cell::new(0),
            settle_reply: RefCell::new(HashMap::new()),
            wake: RefCell::new(None),
            btw: RefCell::new(None),
            btw_last: RefCell::new(None),
            attach_warnings: RefCell::new(Vec::new()),
            gate: watch::channel(0).0,
            asks: RefCell::new(None),
            approval_owner: RefCell::new(None),
            asks_forwarder: RefCell::new(None),
            pending_asks: RefCell::new(HashMap::new()),
            next_ask: Cell::new(0),
            left_asking: Cell::new(false),
            answering: RefCell::new(HashSet::new()),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn descriptor(&self) -> Ref<'_, Descriptor> {
        self.descriptor.borrow()
    }

    pub fn loaded(&self) -> bool {
        self.chat.borrow().is_some()
    }

    /// The loaded chat, cloned so a caller never holds the entry's borrow across a turn.
    pub fn chat(&self) -> Option<Rc<Chat>> {
        self.chat.borrow().clone()
    }

    /// The chat taken out of the entry, so a command that needs `&mut Chat` owns it alone. A chat
    /// another holder still references is a running turn, and taking it would leave two chats.
    pub fn take_chat(&self) -> Option<ChatHold<'_>> {
        self.take_hold(false)
    }

    /// Take the chat after a reply, while the turn is still marked running. Requests that might
    /// start another reply wait for this hold rather than treating it as a running model or tool.
    pub(super) fn take_turn_reload(&self) -> Option<ChatHold<'_>> {
        let hold = self.take_chat()?;
        self.turn_reloading.set(true);
        Some(hold)
    }

    /// Wait only for an explicit reload at turn completion, not a shell run or an idle command.
    pub(crate) async fn wait_turn_reload(&self) {
        let mut gate = self.gate();
        while self.turn_reloading.get() {
            if gate.changed().await.is_err() {
                break;
            }
        }
    }

    /// `take_chat` for a `!` run: the hold also begins the turn, waiting under `token`, and ends it
    /// when the hold ends.
    pub fn take_turn_chat(&self, token: CancellationToken) -> Option<ChatHold<'_>> {
        let hold = self.take_hold(true)?;
        match HeldView::of(&hold) {
            Ok(view) => *self.held.borrow_mut() = Some(Rc::new(view)),
            // With no view an attach waits for the run to end.
            Err(error) => eprintln!("frank-daemon: session {} history view: {error:#}", self.id),
        }
        self.begin_queueing(token);
        Some(hold)
    }

    fn take_hold(&self, turn: bool) -> Option<ChatHold<'_>> {
        let chat = self.chat.borrow_mut().take()?;
        match Rc::try_unwrap(chat) {
            Ok(chat) => {
                self.chat_out.set(true);
                *self.held_jobs.borrow_mut() = Some(std::sync::Arc::clone(chat.jobs()));
                Some(ChatHold {
                    entry: self,
                    chat: Some(chat),
                    turn,
                })
            }
            Err(chat) => {
                *self.chat.borrow_mut() = Some(chat);
                None
            }
        }
    }

    /// Clears what a hold dropped with its chat left set: the chat is gone, so the flags go with it.
    /// A dropped `!` run ends its turn here, as `end_turn` would.
    pub(crate) fn release_lost_chat(&self, turn: bool) {
        self.turn_reloading.set(false);
        self.chat_out.set(false);
        *self.held_jobs.borrow_mut() = None;
        let held = self.held.borrow_mut().take();
        if let Some(held) = held {
            self.end_held(&held, Vec::new(), Some("the turn ended before it finished".to_owned()));
        }
        if turn {
            self.end_turn();
        }
        self.end_compacting();
        self.changed();
    }

    /// Whether a command holds this session's chat, so a client that loads the session now would
    /// open a second chat on its file.
    pub fn chat_out(&self) -> bool {
        self.chat_out.get()
    }

    /// Waits while a command holds the chat: until its holder puts it back or drops it. The gate is
    /// subscribed before the check, so a put-back between the two is not missed.
    pub(crate) async fn chat_returned(&self) {
        let mut gate = self.gate();
        while self.chat_out() {
            if gate.changed().await.is_err() {
                break;
            }
        }
    }

    /// Records that the session file was written.
    pub(super) fn set_written(&self) {
        self.written.set(true);
    }

    /// The session file the descriptor names, when it is neither plain nor compressed on disk.
    fn file_missing(&self) -> bool {
        let descriptor = self.descriptor.borrow();
        descriptor
            .session_file
            .as_deref()
            .is_some_and(|path| frank_session::session::store_caps::resolve_transcript(path).is_none())
    }

    /// Whether the session's file was deleted. A new session not yet written is not gone.
    pub fn transcript_gone(&self) -> bool {
        if self.chat_out() || !self.file_missing() {
            return false;
        }
        // A written chat reads bodies back from the file; an unwritten one holds them all.
        match self.chat() {
            Some(chat) => history_unreadable(&chat),
            None => self.written.get(),
        }
    }

    /// Queues build warnings for this session's next `Attached` reply.
    pub fn put_attach_warnings(&self, warnings: Vec<String>) {
        if !warnings.is_empty() {
            self.attach_warnings.borrow_mut().extend(warnings);
        }
    }

    /// Takes the warnings queued for this session's next `Attached` reply.
    pub fn take_attach_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.attach_warnings.borrow_mut())
    }

    pub fn put_chat(&self, chat: Chat) {
        let held = self.held.borrow_mut().take();
        if let Some(held) = held {
            self.deliver_held(&held, &chat);
        }
        *self.chat.borrow_mut() = Some(Rc::new(chat));
        self.turn_reloading.set(false);
        self.chat_out.set(false);
        *self.held_jobs.borrow_mut() = None;
        self.changed();
    }

    pub(crate) fn held_view(&self) -> Option<Rc<HeldView>> {
        self.held.borrow().clone()
    }

    /// Whether `view`'s hold is still the one on the chat.
    pub(crate) fn holds(&self, view: &Rc<HeldView>) -> bool {
        self.held.borrow().as_ref().is_some_and(|held| Rc::ptr_eq(held, view))
    }

    /// Sends the late subscribers the messages the session gained during the hold.
    fn deliver_held(&self, held: &HeldView, chat: &Chat) {
        if held.late.borrow().is_empty() {
            return;
        }
        // Extending an empty, unbounded page gives exactly the appended messages.
        let appended = chat.catch_up_history_page(&held.revision, (Vec::new(), 0, 0, 0), usize::MAX);
        let (messages, error) = match appended {
            Ok(Some((messages, ..))) => (messages, None),
            Ok(None) => (Vec::new(), Some("history was rewritten; attach again".to_owned())),
            Err(error) => (Vec::new(), Some(format!("history not read: {error:#}"))),
        };
        self.end_held(held, messages, error);
    }

    /// Ends the hold for its late subscribers: `messages`, then the turn's end, which a client
    /// following a running turn waits for.
    fn end_held(&self, held: &HeldView, messages: Vec<Message>, error: Option<String>) {
        let late = held.late.borrow();
        let turn = self.turn.borrow().clone().unwrap_or_default();
        self.subscribers.borrow_mut().retain(|subscriber| {
            !late.contains(&subscriber.id)
                || (messages.iter().all(|message| {
                    let event = AgentEvent::MessageEnd {
                        message: message.clone(),
                    };
                    deliver(&self.id, subscriber, ServerMsg::Event { event })
                }) && deliver(
                    &self.id,
                    subscriber,
                    ServerMsg::TurnEnded {
                        turn: turn.clone(),
                        error: error.clone(),
                    },
                ))
        });
    }

    /// Records the steers and follow-ups the chat holds in the descriptor, which is saved by
    /// `Registry::persist_queue`, with `at_last_user`: the chat's newest user entry id at the
    /// same moment, so the saved queues and the mark are one snapshot. The caller reads it from
    /// the same chat borrow that read the queues.
    pub fn record_queued(
        &self,
        steers: Vec<(String, Vec<ImageContent>)>,
        follow_ups: Vec<(String, Vec<ImageContent>)>,
        at_last_user: Option<String>,
    ) {
        let (steer_texts, steer_images) = split_inputs(steers);
        let (follow_up_texts, follow_up_images) = split_inputs(follow_ups);
        let mut descriptor = self.descriptor.borrow_mut();
        descriptor.queued_steers = steer_texts;
        descriptor.queued_steer_images = steer_images;
        descriptor.queued_follow_ups = follow_up_texts;
        descriptor.queued_follow_up_images = follow_up_images;
        descriptor.queued_steers_at_last_user = at_last_user;
    }

    /// Store a chat the entry does not own alone.
    pub fn put_shared(&self, chat: Rc<Chat>) {
        *self.chat.borrow_mut() = Some(chat);
        self.chat_out.set(false);
        *self.held_jobs.borrow_mut() = None;
        self.changed();
    }

    /// Holds the receiver of the chat's asks between turns.
    pub fn put_asks(&self, asks: UnboundedReceiver<AskRequest>) {
        *self.asks.borrow_mut() = Some(asks);
    }

    pub(super) fn put_approval_owner(&self, owner: ApprovalOwner) {
        *self.approval_owner.borrow_mut() = Some(owner);
    }

    pub(super) fn take_approval_owner(&self) -> Option<ApprovalOwner> {
        self.approval_owner.borrow_mut().take()
    }

    /// Puts back the receiver a forwarder hands over when it stops. A receiver an install put in the
    /// slot meanwhile belongs to the chat that replaced this one, so the forwarder's is dropped.
    pub fn return_asks(&self, asks: UnboundedReceiver<AskRequest>) {
        let mut slot = self.asks.borrow_mut();
        if slot.is_none() {
            *slot = Some(asks);
        }
    }

    /// Takes the receiver of the chat's asks for a turn. `None` while a turn holds it.
    pub fn take_asks(&self) -> Option<UnboundedReceiver<AskRequest>> {
        self.asks.borrow_mut().take()
    }

    /// Holds the handle of the ask forwarder a turn started, until the next turn awaits it.
    pub fn set_forwarder(&self, forwarder: tokio::task::JoinHandle<()>) {
        *self.asks_forwarder.borrow_mut() = Some(forwarder);
    }

    /// Takes the handle of the ask forwarder a previous turn left, if one is held.
    pub fn take_forwarder(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.asks_forwarder.borrow_mut().take()
    }

    /// Sends an ask to the clients that can answer it and keeps its reply until one of them does.
    /// An interactive client is a person's picker, so while one is attached it alone is asked and
    /// a headless client never answers the ask first. With none attached, the headless clients are
    /// asked. An observer is never asked. With no client that can answer, the reply is dropped:
    /// the question stays open in the inbox and the chat waits for its answer there.
    pub fn open_ask(&self, request: AskRequest) {
        let AskRequest {
            id,
            questions,
            reply,
            other_label,
            preview,
        } = request;
        let askable = if self.attached_as(Role::Interactive) > 0 {
            Role::Interactive
        } else if self.attached_as(Role::Headless) > 0 {
            Role::Headless
        } else {
            drop(reply);
            return;
        };
        let ask = self.next_ask.get();
        self.next_ask.set(ask + 1);
        let preview_note = preview
            .as_deref()
            .map(|name| format!(" preview {name}"))
            .unwrap_or_default();
        let mut sent = 0;
        self.subscribers.borrow_mut().retain(|subscriber| {
            if subscriber.role != askable {
                return true;
            }
            let message = ask_message(
                ask,
                &id,
                &questions,
                &other_label,
                preview.as_deref(),
                subscriber.minor,
            );
            let delivered = deliver(&self.id, subscriber, message);
            sent += usize::from(delivered);
            delivered
        });
        self.pending_asks.borrow_mut().insert(
            ask,
            PendingAsk {
                reply,
                questions,
                other_label,
                question: Some(id.clone()),
                restored: false,
            },
        );
        let role = match askable {
            Role::Headless => "headless",
            _ => "interactive",
        };
        let _ = crate::log::write_line(&format!(
            "ask {ask} raised to {sent} {role} client(s) for question {id}{preview_note}"
        ));
    }

    /// Hands `answers` to the ask waiting under `ask`. `false` when no such ask is waiting.
    pub fn answer_ask(&self, ask: u64, answers: Vec<Answer>) -> bool {
        let Some(pending) = self.pending_asks.borrow_mut().remove(&ask) else {
            return false;
        };
        if pending.reply.send(answers).is_ok()
            && pending.restored
            && let Some(question) = pending.question
        {
            self.answering.borrow_mut().insert(question);
        }
        let _ = crate::log::write_line(&format!("ask {ask} closed: answered"));
        self.broadcast(ServerMsg::AskClosed { ask });
        true
    }

    /// The asks waiting for an answer, oldest first, with each question as a peer whose hello
    /// names `minor` reads it.
    pub fn waiting_asks(&self, minor: u32) -> Vec<AskRow> {
        let mut rows: Vec<AskRow> = self
            .pending_asks
            .borrow()
            .iter()
            .map(|(ask, pending)| AskRow {
                session: self.id.clone(),
                ask: *ask,
                questions: questions_for_minor(minor, &pending.questions),
                other_label: pending.other_label.clone(),
            })
            .collect();
        rows.sort_by_key(|row| row.ask);
        rows
    }

    /// Whether the ask numbered `ask` is waiting.
    pub fn ask_waiting(&self, ask: u64) -> bool {
        self.pending_asks.borrow().contains_key(&ask)
    }

    /// The number of the ask waiting for the tool call `call_id`, if one is.
    pub fn ask_for_question(&self, call_id: &str) -> Option<u64> {
        self.pending_asks
            .borrow()
            .iter()
            .find(|(_, pending)| pending.question.as_deref() == Some(call_id))
            .map(|(ask, _)| *ask)
    }

    /// The number of questions of the ask waiting for the tool call `call_id`, if one is.
    pub fn question_count(&self, call_id: &str) -> Option<usize> {
        self.pending_asks
            .borrow()
            .values()
            .find(|pending| pending.question.as_deref() == Some(call_id))
            .map(|pending| pending.questions.len())
    }

    /// Sends each ask still waiting to the attaching interactive client, under the same ask
    /// number, so a reattach during a running turn shows the picker again. An ask already
    /// answered or declined is gone from `pending_asks` and is not sent. The live waiter stays,
    /// so the answer still reaches the tool. A headless or observer attach is sent nothing.
    pub fn reraise_pending_asks(&self, subscription: u64) {
        let mut asks: Vec<_> = self
            .pending_asks
            .borrow()
            .iter()
            .filter_map(|(ask, pending)| {
                let id = pending.question.clone()?;
                Some((*ask, id, pending.questions.clone(), pending.other_label.clone()))
            })
            .collect();
        asks.sort_by_key(|(ask, _, _, _)| *ask);
        let closed = {
            let mut subscribers = self.subscribers.borrow_mut();
            let Some(subscriber) = subscribers
                .iter_mut()
                .find(|subscriber| subscriber.id == subscription && subscriber.role == Role::Interactive)
            else {
                return;
            };
            let minor = subscriber.minor;
            asks.into_iter().any(|(ask, id, questions, other_label)| {
                let message = ask_message(ask, &id, &questions, &other_label, None, minor);
                !deliver(&self.id, subscriber, message)
            })
        };
        if closed {
            self.unsubscribe(subscription);
        }
    }

    /// The tool call id the ask numbered `ask` answers, while it waits.
    pub fn pending_question(&self, ask: u64) -> Option<String> {
        self.pending_asks
            .borrow()
            .get(&ask)
            .and_then(|pending| pending.question.clone())
    }

    /// The asks the chat's transcript shows still open, read off the loop, with the chat they were
    /// checked against. What was appended under the read is added to it; only a rewritten history
    /// is read again. With `wait`, a chat a command holds is waited for and the read is kept.
    /// `None` when the session has no chat or its branch cannot be read.
    async fn read_open_questions(&self, wait: bool) -> Option<(Rc<Chat>, Vec<OpenQuestion>)> {
        loop {
            while wait && self.chat_out() {
                self.chat_returned().await;
            }
            let chat = self.chat()?;
            let read = chat.open_questions();
            // No hold across the read: a command must be free to take the chat.
            drop(chat);
            let (revision, asks) = read.await.ok()?;
            while wait && self.chat_out() {
                self.chat_returned().await;
            }
            let chat = self.chat()?;
            if let Some(asks) = chat.catch_up_open_questions(&revision, asks).ok()? {
                let asks = chat.still_open(asks);
                return Some((chat, asks));
            }
        }
    }

    /// Raises again each ask the chat's transcript shows still open, to every interactive subscriber,
    /// so a handover or a reattach shows the question and its answer still reaches the chat. It runs
    /// only when the attaching subscriber is interactive: a headless or observer attach is sent nothing.
    /// The answer is delivered into the chat as a user message. A pending ask survives turn end, and
    /// an ask the session left the daemon with is raised again at the next attach.
    pub async fn restore_open_questions(self: &Rc<Self>, subscription: u64) {
        if !self
            .subscribers
            .borrow()
            .iter()
            .any(|subscriber| subscriber.id == subscription && subscriber.role == Role::Interactive)
        {
            return;
        }
        let Some((_, mut open_questions)) = self.read_open_questions(false).await else {
            return;
        };
        // A turn another client started during the read may be blocked on an ask of its own,
        // which the transcript shows open too; retiring or doubling that one would strand it.
        if self.turn_active() {
            return;
        }
        open_questions.retain(|open| !self.answering.borrow().contains(&open.id));
        if !open_questions.is_empty() {
            let _ = crate::log::write_line(&format!(
                "restore: {} open question(s) re-raised on attach to session {}",
                open_questions.len(),
                self.id
            ));
        }
        for open in open_questions {
            // An earlier attach's waiter for this question would answer it a second time, so it is
            // retired first. Its picker closes for every client, and the one raised below replaces it.
            let stale: Vec<u64> = self
                .pending_asks
                .borrow()
                .iter()
                .filter(|(_, pending)| pending.question.as_deref() == Some(open.id.as_str()))
                .map(|(ask, _)| *ask)
                .collect();
            for ask in stale {
                self.pending_asks.borrow_mut().remove(&ask);
                let _ = crate::log::write_line(&format!(
                    "ask {ask} closed: retired, question {} is re-raised",
                    open.id
                ));
                self.broadcast(ServerMsg::AskClosed { ask });
            }
            let (reply, answered) = oneshot::channel();
            let ask = self.next_ask.get();
            self.next_ask.set(ask + 1);
            let (raised, closed) = {
                let mut subscribers = self.subscribers.borrow_mut();
                let mut raised = 0;
                let mut closed = Vec::new();
                for subscriber in subscribers
                    .iter_mut()
                    .filter(|subscriber| subscriber.role == Role::Interactive)
                {
                    let message = ask_message(
                        ask,
                        &open.id,
                        &open.questions,
                        &open.other_label,
                        None,
                        subscriber.minor,
                    );
                    let delivered = deliver(&self.id, subscriber, message);
                    if delivered {
                        raised += 1;
                    } else {
                        closed.push(subscriber.id);
                    }
                }
                (raised, closed)
            };
            for id in closed {
                self.unsubscribe(id);
            }
            self.pending_asks.borrow_mut().insert(
                ask,
                PendingAsk {
                    reply,
                    questions: open.questions.clone(),
                    other_label: open.other_label.clone(),
                    question: Some(open.id.clone()),
                    restored: true,
                },
            );
            let _ = crate::log::write_line(&format!(
                "ask {ask} raised to {raised} interactive client(s) for question {}",
                open.id
            ));
            // The waiter holds the entry weakly: a pending ask must not own the chat, or a command
            // that needs it idle is refused until the picker is answered.
            let target = Rc::downgrade(self);
            crate::slow_step::spawn_named("entry_ask_answers", async move {
                let Ok(answers) = answered.await else {
                    return;
                };
                let Some(entry) = target.upgrade() else {
                    return;
                };
                // The client was already told the answer was taken, so a command that took the
                // chat is waited out. An unloaded session has nothing to deliver into.
                let read = entry.read_open_questions(true).await;
                entry.answering.borrow_mut().remove(&open.id);
                if let Some((chat, asks)) = read
                    && asks.iter().any(|question| question.id == open.id)
                {
                    chat.deliver_answer(&open.id, &open.questions, answers);
                }
            });
        }
    }

    /// How many asks wait for a client's answer.
    pub fn asks_waiting(&self) -> usize {
        self.pending_asks.borrow().len()
    }

    /// Whether a question of this session waits for an answer: a loaded session holds it in
    /// `pending_asks`, an unloaded one left it open in the transcript. A chat a command holds
    /// is still loaded.
    pub fn asking(&self) -> bool {
        self.asks_waiting() > 0 || (!self.loaded() && !self.chat_out() && self.left_asking.get())
    }

    /// Drop the chat, leaving the descriptor and the session file. A session with a running turn
    /// cannot be dropped: the turn holds the chat.
    pub fn unload(&self) -> bool {
        if self.running.get() || self.queued.get() || self.compacting.get() || self.chat_out() {
            return false;
        }
        self.stop_wake();
        // Dropping a pending ask drops its reply, so its tool's waiter ends; the transcript raises
        // the question again at the next attach.
        let closed: Vec<u64> = self
            .pending_asks
            .borrow_mut()
            .drain()
            .map(|(ask, _)| ask)
            .collect();
        for &ask in &closed {
            let _ = crate::log::write_line(&format!(
                "ask {ask} closed: cancelled, the session left the daemon"
            ));
            self.broadcast(ServerMsg::AskClosed { ask });
        }
        // Only the chat can still tell a deleted file from one never written.
        if let Some(chat) = self.chat()
            && (!self.file_missing() || history_unreadable(&chat))
        {
            self.set_written();
        }
        let held = self.take_chat().is_some();
        if held {
            self.left_asking.set(!closed.is_empty());
        }
        held
    }

    pub fn running(&self) -> bool {
        self.running.get()
    }

    pub fn parked(&self) -> bool {
        self.parked.get()
    }

    pub(super) fn set_parked(&self, parked: bool) {
        self.parked.set(parked);
    }

    /// Whether the daemon is compacting the session with no turn in flight.
    pub fn compacting(&self) -> bool {
        self.compacting.get()
    }

    /// Whether a turn is running or waiting to run, including the resume hold that is queued
    /// before it runs. A session that answers as busy must test this, not `running()`.
    pub fn turn_active(&self) -> bool {
        self.running.get() || self.queued.get()
    }

    /// Whether a side question runs. One runs at a time: a second `/btw` is refused rather than
    /// queued, so Esc always names the question it ends.
    pub fn btw_running(&self) -> bool {
        self.btw.borrow().is_some()
    }

    /// Mark a side question running, with the token that ends it.
    pub fn begin_btw(&self, token: CancellationToken) {
        *self.btw.borrow_mut() = Some(token);
        self.btw_last.borrow_mut().take();
    }

    /// Clear the side question's slot and keep the outcome that ended it. The task that ends it calls this
    /// before it broadcasts the outcome.
    pub fn end_btw(&self, outcome: BtwOutcome) {
        self.btw.borrow_mut().take();
        *self.btw_last.borrow_mut() = Some(outcome);
    }

    /// Cancel the running side question. `false` when none runs.
    pub fn cancel_btw(&self) -> bool {
        match self.btw.borrow().as_ref() {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn queued(&self) -> bool {
        self.queued.get()
    }

    /// When the turn waiting for a running slot was admitted, `None` unless a turn waits.
    pub fn queued_at_ms(&self) -> Option<u64> {
        let since = self.queued_at_ms.get();
        (self.queued.get() && since != 0).then_some(since)
    }

    /// The non-running phases are the `frank_runtime::panel` phase rule over the transcript's last reply end.
    pub fn state(&self) -> SessionPhase {
        if !self.running.get() {
            if !self.loaded() && !self.queued.get() {
                return SessionPhase::Unloaded;
            }
            let last_end = self.chat().and_then(|chat| match chat.last_reply_end() {
                Ok(end) => end,
                Err(error) => {
                    eprintln!("frank-daemon: session {} reply end: {error:#}", self.id());
                    None
                }
            });
            return phase(PhaseInputs {
                active: false,
                awaiting_approval: false,
                waiting_on_ask: false,
                reply_open: false,
                queued: self.queued.get(),
                last_end,
            });
        }
        let approval_waiting = self
            .chat()
            .is_some_and(|chat| frank_extensions::hooks::approvals_waiting(&chat.approval_session()) > 0);
        if approval_waiting {
            SessionPhase::AwaitingApproval
        } else if self.asks_waiting() > 0 {
            SessionPhase::WaitingOnAsk
        } else {
            SessionPhase::Running
        }
    }

    /// Remember a steer a client sent with an id, so the user message it lands as is echoed back
    /// under that id. Callers record it only after the chat accepted the steer, so a refused steer
    /// is never recorded. `chat_count` is the steers and follow-ups the chat queue holds after the
    /// accept; the oldest ids beyond it are dropped, since the chat has taken or cleared those
    /// messages and no later turn will echo them. A steer the turn never drains is cleared with the
    /// turn.
    pub fn queue_steer(&self, client_id: Option<&str>, text: &str, chat_count: usize) {
        if let Some(client_id) = client_id {
            let mut pending = self.pending_steers.borrow_mut();
            pending.push((client_id.to_owned(), text.to_owned()));
            let excess = pending.len().saturating_sub(chat_count);
            pending.drain(..excess);
        }
    }

    /// The client id of the oldest queued steer whose text is `text`, taken off the queue. The
    /// daemon matches the message the loop actually put in the transcript, so a steer the turn
    /// never drained is never echoed.
    pub fn take_steer(&self, text: &str) -> Option<String> {
        let mut pending = self.pending_steers.borrow_mut();
        let at = pending.iter().position(|(_, sent)| sent == text)?;
        Some(pending.remove(at).0)
    }

    /// Hold a steer that arrived while a compaction holds the chat, until the compaction ends.
    pub fn hold_steer(&self, text: &str) {
        self.held_steers.borrow_mut().push(text.to_owned());
    }

    /// Record an inbox answer held across a compaction for its ask `ask_id`, to reopen when the held
    /// text goes out as the next turn's prompt.
    pub fn hold_answer(&self, ask_id: &str, answer: &str) {
        self.held_answers
            .borrow_mut()
            .push((ask_id.to_owned(), answer.to_owned()));
    }

    /// Takes the held inbox answers, oldest first, for the held turn that just started.
    pub fn take_held_answers(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.held_answers.borrow_mut())
    }

    /// Note a typed message of the user that a running turn has taken into its queue and not yet
    /// delivered as a user message.
    pub fn note_unlanded(&self, text: &str) {
        self.unlanded.borrow_mut().push(text.to_owned());
    }

    /// Takes the unlanded messages the user message `landed` delivers: the message itself, or the
    /// queued ones in order joined with newlines, as a compaction end sends its held texts. Returns
    /// them in order; an unlanded message that is not part of `landed` stays in the pen.
    pub fn take_unlanded(&self, landed: &str) -> Vec<String> {
        let mut pen = self.unlanded.borrow_mut();
        if let Some(at) = pen.iter().position(|text| text == landed) {
            return vec![pen.remove(at)];
        }
        let mut joined = String::new();
        for (index, text) in pen.iter().enumerate() {
            if index > 0 {
                joined.push('\n');
            }
            joined.push_str(text);
            if joined == landed {
                return pen.drain(..=index).collect();
            }
            if landed.len() < joined.len() {
                break;
            }
        }
        Vec::new()
    }

    /// Takes the unlanded messages that lead the message `landed` a compaction end sent: its held
    /// steers, joined with newlines, ahead of the prompt's own text. An unlanded message that is not
    /// a leading part of `landed` stays in the pen.
    pub fn take_unlanded_prefix(&self, landed: &str) -> Vec<String> {
        let mut pen = self.unlanded.borrow_mut();
        let mut joined = String::new();
        let mut count = 0;
        for (index, text) in pen.iter().enumerate() {
            if index > 0 {
                joined.push('\n');
            }
            joined.push_str(text);
            if !landed.starts_with(joined.as_str()) {
                break;
            }
            count = index + 1;
            if landed.len() == joined.len() {
                break;
            }
        }
        pen.drain(..count).collect()
    }

    /// Drops one unlanded message withdrawn from the queue before the model saw it. Returns whether
    /// the pen held it.
    pub fn withdraw_unlanded(&self, text: &str) -> bool {
        let mut pen = self.unlanded.borrow_mut();
        let Some(at) = pen.iter().position(|held| held == text) else {
            return false;
        };
        pen.remove(at);
        true
    }

    /// Keeps only the unlanded messages still queued on the chat (`steers` and `follow_ups`), so a
    /// message withdrawn, landed or retyped by a template's expansion is never read as the next
    /// turn's own.
    pub fn retain_unlanded(&self, steers: &[String], follow_ups: &[String]) {
        self.unlanded
            .borrow_mut()
            .retain(|text| steers.contains(text) || follow_ups.contains(text));
    }

    /// Whether any steer is held for the next compaction end.
    pub fn held_steers_empty(&self) -> bool {
        self.held_steers.borrow().is_empty()
    }

    /// How many steers are held, and the bytes they take in a queue, as the steer caps measure them.
    pub fn held_steers_stats(&self) -> (usize, u64) {
        let held = self.held_steers.borrow();
        (
            held.len(),
            held.iter().map(|text| SteerCaps::text_bytes(text)).sum(),
        )
    }

    /// The held steers joined with newlines, oldest first. They stay held until `drop_held_steers`.
    pub fn held_steers_text(&self) -> String {
        self.held_steers.borrow().join("\n")
    }

    /// Removes the first `n` held steers, the ones a turn sent as its message.
    pub fn drop_held_steers(&self, n: usize) {
        self.held_steers.borrow_mut().drain(..n);
    }

    pub fn turns(&self) -> u64 {
        self.turns.get()
    }

    /// What this session is doing, for the attach snapshot and for a `status` broadcast.
    pub fn status(&self) -> SessionStatus {
        SessionStatus {
            state: if self.compacting.get() {
                LiveState::Compacting
            } else if self.running.get() || self.queued.get() {
                LiveState::Streaming
            } else {
                LiveState::Idle
            },
            turn: self.turn.borrow().clone(),
            generation: self.generation.get(),
        }
    }

    /// Tell every attached client what the session is doing now, unless the triple still reads as
    /// the last one sent: a turn waiting for a running slot and then running are both `streaming`
    /// under the same turn id, and a client has nothing to do with the second.
    fn status_changed(&self) {
        let status = self.status();
        if self.last_status.borrow().as_ref() == Some(&status) {
            return;
        }
        *self.last_status.borrow_mut() = Some(status.clone());
        self.broadcast(ServerMsg::Status {
            session: self.id.clone(),
            status,
        });
        self.changed();
    }

    pub(crate) fn count_turn(&self) {
        self.turns.set(self.turns.get() + 1);
    }

    /// What a client shows when it attaches to this session: the chat's model, level, window and
    /// messages, plus what the session is doing right now.
    ///
    /// `page` is the tail of the transcript that fits the client's budget, read from `chat` at its
    /// present revision. Building the whole context here stalled the daemon's one thread for every
    /// other session (F-40). A client pages further back with `get_messages`.
    pub fn snapshot(
        &self,
        chat: &Chat,
        page: (Vec<Message>, usize, usize, u64),
    ) -> anyhow::Result<SessionSnapshot> {
        let round = chat.round_open_at(round_at_ms(&page.0))?;
        Ok(self.snapshot_from(ChatFields::of(chat), page, round))
    }

    /// `snapshot` while a `!` run holds the chat, from the view its hold left.
    pub(crate) fn held_snapshot(
        &self,
        view: &HeldView,
        (page, round): ((Vec<Message>, usize, usize, u64), bool),
    ) -> SessionSnapshot {
        self.snapshot_from(view.fields.clone(), page, round)
    }

    fn snapshot_from(
        &self,
        fields: ChatFields,
        page: (Vec<Message>, usize, usize, u64),
        round: bool,
    ) -> SessionSnapshot {
        let status = self.status();
        let (messages, first_index, total, older_bytes) = page;
        let window = TranscriptWindow {
            first_index,
            total,
            older_bytes,
            round,
        };
        let ChatFields {
            model_id,
            provider,
            chain,
            reasoning,
            thinking,
            context_window,
            steers,
            follow_ups,
        } = fields;
        SessionSnapshot {
            id: self.id.clone(),
            model_id,
            provider,
            chain,
            reasoning,
            thinking,
            context_window,
            status,
            messages,
            window,
            partial: None,
            steers,
            follow_ups,
            btw_last: self.btw_last.borrow().clone(),
        }
    }

    /// The background jobs the session's tools started, empty while the session is unloaded. While a command holds
    /// the chat out, its job registry is read through the handle the hold kept, so a job still running stays listed.
    pub fn job_summaries(&self) -> Vec<frank_tools::jobs::JobSummary> {
        if self.chat_out.get() {
            return self.held_jobs.borrow().as_ref().map(|jobs| jobs.summaries()).unwrap_or_default();
        }
        self.chat().map(|chat| chat.job_summaries()).unwrap_or_default()
    }

    /// Seconds since a client last used the session.
    pub fn idle_secs(&self) -> u64 {
        now_ms().saturating_sub(self.descriptor.borrow().updated_ms) / 1000
    }

    /// Mark a turn waiting for a running slot, with the token that ends the wait, and mint the id
    /// the status carries while the turn runs.
    pub fn begin_queueing(&self, token: CancellationToken) {
        let turn = format!("{}-{}", self.id, self.next_turn.get());
        self.next_turn.set(self.next_turn.get() + 1);
        *self.turn.borrow_mut() = Some(turn);
        self.queued.set(true);
        self.queued_at_ms.set(now_ms());
        *self.cancel.borrow_mut() = Some(token);
        self.user_stopped.set(false);
        self.status_changed();
    }

    /// Mark the turn running once its slot is granted.
    pub fn begin_running(&self) {
        self.queued.set(false);
        self.queued_at_ms.set(0);
        self.running.set(true);
        self.status_changed();
    }

    /// Record whether the turn being queued or run is an ask round.
    pub fn set_ask_round(&self, ask: bool) {
        self.ask_round.set(ask);
    }

    /// Whether the current turn is an ask round.
    pub fn is_ask_round(&self) -> bool {
        self.ask_round.get()
    }

    /// Ask the turn to answer the typed messages the chat's queue holds before it ends: a typed
    /// message sent during an ask round goes first, before the round resumes.
    pub fn set_continue_after_round(&self) {
        self.continue_after_round.set(true);
    }

    /// Whether the turn was told to answer the chat's queued messages before ending.
    pub fn continue_after_round(&self) -> bool {
        self.continue_after_round.get()
    }

    /// Take the flag that says to answer the chat's queued messages before ending.
    pub fn take_continue_after_round(&self) -> bool {
        self.continue_after_round.replace(false)
    }

    /// Store `token` as the cancel token of the turn still running, for the run that answers the
    /// typed messages the chat queued while its round ran.
    pub fn renew_cancel(&self, token: CancellationToken) {
        *self.cancel.borrow_mut() = Some(token);
    }

    /// Mark the session compacting with no turn in flight, so a client shows `compacting` for a
    /// compaction that runs outside a turn.
    pub fn begin_compacting(&self) {
        self.compacting.set(true);
        self.status_changed();
    }

    /// Mark the compaction done, whatever its outcome.
    pub fn end_compacting(&self) {
        self.compacting.set(false);
        self.status_changed();
    }

    /// The next turn's own user message, once it is queued for the transcript writer. An error is a
    /// turn that ended without one (a hook block, a cancelled or refused admission).
    pub fn prompt_landed(&self) -> oneshot::Receiver<Message> {
        let (tx, rx) = oneshot::channel();
        self.prompt_landed.borrow_mut().push(tx);
        rx
    }

    /// Wakes the acks waiting for this turn's own user message.
    pub fn note_prompt_landed(&self, message: &Message) {
        for tx in std::mem::take(&mut *self.prompt_landed.borrow_mut()) {
            let _ = tx.send(message.clone());
        }
    }

    /// Clear the turn's flags and token. The chat stays loaded.
    pub fn end_turn(&self) {
        self.prompt_landed.borrow_mut().clear();
        self.running.set(false);
        self.queued.set(false);
        self.queued_at_ms.set(0);
        self.ask_round.set(false);
        self.continue_after_round.set(false);
        *self.round_reply.borrow_mut() = None;
        *self.cancel.borrow_mut() = None;
        *self.turn.borrow_mut() = None;
        self.pending_steers.borrow_mut().clear();
        self.status_changed();
    }

    /// Let a cancel reach a command that holds the chat with no turn, without marking a turn.
    pub fn hold_cancel(&self, token: CancellationToken) {
        *self.cancel.borrow_mut() = Some(token);
    }

    /// Drop the token `hold_cancel` stored, once its command has returned.
    pub fn release_cancel(&self) {
        *self.cancel.borrow_mut() = None;
    }

    /// Claim the session for an idle compaction: it reads as compacting from now, so eviction and the
    /// idle exit leave it, and `marker` records the state the compaction runs on.
    pub fn claim_idle_compaction(&self, marker: String) {
        self.idle_compacting.set(true);
        self.idle_yielded.set(false);
        *self.idle_marker.borrow_mut() = Some(marker);
        self.begin_compacting();
    }

    /// End an idle compaction's claim, whatever its outcome.
    pub fn release_idle_compaction(&self) {
        self.idle_compacting.set(false);
        self.end_compacting();
    }

    /// Whether `marker` is the state the last idle compaction claimed, so it is not repeated.
    pub fn idle_compacted_at(&self, marker: &str) -> bool {
        self.idle_marker.borrow().as_deref() == Some(marker)
    }

    /// Wait out an idle compaction for a message or command: its token is cancelled, and the call
    /// returns once the chat is back. Any other compaction is left alone, and its caller is refused as before.
    pub async fn yield_idle_compaction(&self) {
        self.cancel_idle_compaction(true).await;
    }

    /// Wait out an idle compaction for an open or attach, which sends no message of its own: the
    /// compaction's end delivers the steers held during it, as it does when nobody waits.
    pub async fn yield_idle_compaction_for_open(&self) {
        self.cancel_idle_compaction(false).await;
    }

    async fn cancel_idle_compaction(&self, waiter_sends_held: bool) {
        if !self.idle_compacting.get() {
            return;
        }
        if waiter_sends_held {
            self.idle_yielded.set(true);
        }
        if let Some(token) = self.cancel_token() {
            token.cancel();
        }
        let mut gate = self.gate();
        while self.chat_out() {
            if gate.changed().await.is_err() {
                return;
            }
        }
    }

    /// Whether a waiter cancelled the last idle compaction and has not yet taken over its held steers.
    pub fn idle_yielded(&self) -> bool {
        self.idle_yielded.get()
    }

    /// `idle_yielded`, cleared: the caller now sends the held steers.
    pub fn take_idle_yield(&self) -> bool {
        self.idle_yielded.replace(false)
    }

    /// The token a cancel fires: the turn's, or the one `hold_cancel` stored.
    pub fn cancel_token(&self) -> Option<CancellationToken> {
        self.cancel.borrow().clone()
    }

    /// Fire that token because the user asked for the stop, and mark the turn as stopped by the user.
    /// A cancel for any other reason fires the token alone, so the turn's asks stay open.
    pub fn user_stop(&self) {
        if let Some(token) = self.cancel_token() {
            self.user_stopped.set(true);
            token.cancel();
        }
    }

    /// Whether the user stopped the turn. It reads the same after the turn ends, until the next one is queued.
    pub fn user_stopped(&self) -> bool {
        self.user_stopped.get()
    }

    /// A sender for one attached connection, answering the id `unsubscribe` takes and the cell that
    /// names the session the connection is on, which follows a move. A send that finds the
    /// receiver gone drops that sender then, rather than keeping it as a tombstone. A full queue keeps
    /// it and drops the event into `missed`, which the connection that reads the queue turns into a
    /// `Resync` for the client.
    pub fn subscribe(
        &self,
        sender: Sender<ServerMsg>,
        role: Role,
        build: Option<String>,
        missed: Arc<AtomicU64>,
    ) -> (u64, Rc<RefCell<String>>) {
        let id = self.next_subscriber.get();
        self.next_subscriber.set(id + 1);
        let session = Rc::new(RefCell::new(self.id().to_owned()));
        self.subscribers.borrow_mut().push(Subscriber {
            id,
            sender,
            role,
            build,
            minor: 0,
            missed,
            session: Rc::clone(&session),
        });
        self.changed();
        (id, session)
    }

    /// Records the hello minor a connection reported after it had already subscribed, so a later
    /// ask reaches its peer in the shape that peer reads.
    pub fn set_subscriber_minor(&self, id: u64, minor: u32) {
        if let Some(subscriber) = self
            .subscribers
            .borrow_mut()
            .iter_mut()
            .find(|subscriber| subscriber.id == id)
        {
            subscriber.minor = minor;
        }
    }

    pub fn unsubscribe(&self, id: u64) {
        self.subscribers
            .borrow_mut()
            .retain(|subscriber| subscriber.id != id);
        // A reply deferred for this connection has no reader once its subscription is gone.
        self.settle_reply
            .borrow_mut()
            .retain(|(subscription, _), _| *subscription != id);
        self.changed();
    }

    /// Send one message to every attached connection.
    pub fn broadcast(&self, message: ServerMsg) {
        let mut subscribers = self.subscribers.borrow_mut();
        // Every subscriber but the last gets a copy; the last takes the message itself.
        let mut left = subscribers.len();
        let mut message = Some(message);
        subscribers.retain(|subscriber| {
            left -= 1;
            let copy = if left == 0 {
                message.take()
            } else {
                message.clone()
            };
            copy.is_some_and(|copy| deliver(&self.id, subscriber, copy))
        });
    }

    /// Tells every attached interactive chat to restart onto the installed build, unless `check`,
    /// and answers the build each of those chats reported at attach. A failed send is the connection
    /// ending, so that subscriber is dropped as `broadcast` drops it.
    pub fn refresh(&self, check: bool) -> Vec<ChatBuild> {
        let mut subscribers = self.subscribers.borrow_mut();
        subscribers.retain(|subscriber| {
            subscriber.role != Role::Interactive
                || check
                || deliver(&self.id, subscriber, ServerMsg::RefreshBuild)
        });
        subscribers
            .iter()
            .filter(|subscriber| subscriber.role == Role::Interactive)
            .map(|subscriber| ChatBuild {
                session: self.id.clone(),
                build: subscriber.build.clone(),
            })
            .collect()
    }

    /// Tells every attached interactive chat to re-read its look now, after a studio write to a
    /// theme or fx file. Only `Interactive` chats read the look; a panel or other observer has
    /// nothing to re-read, so a failed send there drops it as `broadcast` drops it.
    pub fn reload_look(&self) {
        self.subscribers.borrow_mut().retain(|subscriber| {
            subscriber.role != Role::Interactive || deliver(&self.id, subscriber, ServerMsg::LookChanged)
        });
    }

    /// Send the chat's queues to every attached connection except `origin`, the subscription whose
    /// command changed them. With no loaded chat nothing is sent.
    pub fn announce_queue(&self, origin: Option<u64>) {
        let Some(chat) = self.chat() else {
            return;
        };
        let (steers, follow_ups) = chat.queued_texts();
        let message = ServerMsg::Queue { steers, follow_ups };
        self.subscribers.borrow_mut().retain(|subscriber| {
            Some(subscriber.id) == origin || deliver(&self.id, subscriber, message.clone())
        });
    }

    /// How many clients are attached. A feed observer is not one: it follows the session for the
    /// panel and watches no conversation, so it neither answers an ask nor keeps the session loaded.
    pub fn attached(&self) -> usize {
        self.subscribers
            .borrow()
            .iter()
            .filter(|subscriber| subscriber.role != Role::Observer)
            .count()
    }

    /// How many interactive clients are attached. A headless attach answers no ask with a person, so it
    /// does not make the session a live interactive chat.
    pub fn attached_interactive(&self) -> usize {
        self.attached_as(Role::Interactive)
    }

    /// Whether this entry is the live interactive root chat of its project, with `print_profile`
    /// the profile name print-profile runs use: loaded, with an interactive client attached.
    /// Attachment is the root signal, as in `live_interactive` (adopt): a chat opened by a print
    /// run that a person has since attached to interactively is the live root chat, so running
    /// under the print profile does not exclude an attached interactive chat. The predicate
    /// behind the `owning_session` stamp (agent_tree), so a print-mode probe opened in the
    /// project directory, with no interactive client attached, is never stamped as the session a
    /// parentless lane reports into.
    pub fn live_root_chat(&self) -> bool {
        self.loaded() && self.attached_interactive() > 0
    }

    fn attached_as(&self, role: Role) -> usize {
        self.subscribers
            .borrow()
            .iter()
            .filter(|subscriber| subscriber.role == role)
            .count()
    }

    /// Hand this entry's attached connections to the entry that took over its chat. The target's
    /// generation is the source's plus one, which is what tells each moved client that the
    /// conversation under it was replaced and its copy is stale.
    pub(crate) fn move_subscribers_to(&self, target: &SessionEntry) {
        let moved = std::mem::take(&mut *self.subscribers.borrow_mut());
        for subscriber in &moved {
            target.id().clone_into(&mut subscriber.session.borrow_mut());
        }
        target.subscribers.borrow_mut().extend(moved);
        target.next_subscriber.set(self.next_subscriber.get());
        target.generation.set(self.generation.get() + 1);
        target.status_changed();
        if let Some(asks) = self.take_asks() {
            target.put_asks(asks);
        }
    }

    /// Move the one subscription `id` to `target`, as an unsubscribe here and a subscribe there
    /// that keeps the connection's queue. Answers its id on `target`.
    pub(crate) fn move_subscriber(&self, id: u64, target: &SessionEntry) -> u64 {
        let moved = {
            let mut subscribers = self.subscribers.borrow_mut();
            subscribers
                .iter()
                .position(|subscriber| subscriber.id == id)
                .map(|at| subscribers.remove(at))
        };
        let fresh = target.next_subscriber.get();
        target.next_subscriber.set(fresh + 1);
        if let Some(mut subscriber) = moved {
            subscriber.id = fresh;
            target.id().clone_into(&mut subscriber.session.borrow_mut());
            target.subscribers.borrow_mut().push(subscriber);
        }
        self.settle_reply
            .borrow_mut()
            .retain(|(subscription, _), _| *subscription != id);
        self.changed();
        target.changed();
        fresh
    }

    /// Hold `response` until the running turn ends, so the client is not told the session is idle
    /// before it is. The connection that deferred it takes it with `settled_reply`, under the same key.
    pub fn defer_reply(&self, subscription: u64, id: u64, response: RpcResponse) {
        self.settle_reply
            .borrow_mut()
            .insert((subscription, id), response);
    }

    /// Waits until no turn runs or waits, then takes the reply `defer_reply` held for this connection's request.
    /// The connection that asked writes it itself, so the reply never rides the subscriber queue, where a full queue would drop it.
    pub async fn settled_reply(&self, subscription: u64, id: u64) -> Option<RpcResponse> {
        let mut gate = self.gate();
        while self.turn_active() {
            if gate.changed().await.is_err() {
                break;
            }
        }
        self.take_settle_reply(subscription, id)
    }

    pub fn take_settle_reply(&self, subscription: u64, id: u64) -> Option<RpcResponse> {
        self.settle_reply.borrow_mut().remove(&(subscription, id))
    }

    /// Records the loaded chat's choices in the descriptor. An unloaded session keeps what it recorded.
    pub(super) fn record_choices(&self) {
        if let Some(chat) = self.chat() {
            self.descriptor.borrow_mut().choices = chat.choices();
        }
    }

    /// Replace the descriptor wholesale, when the chat behind it changed what the session is.
    pub(crate) fn reset_descriptor(&self, descriptor: Descriptor) {
        *self.descriptor.borrow_mut() = descriptor;
    }

    /// Mark or clear the handover's cut-turn flag in the descriptor. The caller persists it.
    pub(crate) fn mark_cut_turn(&self, cut: bool) {
        let mut d = self.descriptor.borrow_mut();
        d.cut_turn = cut;
        if !cut {
            d.cut_ask = false;
            d.cut_reply = None;
        }
    }

    /// Record whether the cut turn was an ask round's own turn.
    pub(crate) fn mark_cut_ask(&self, ask: bool) {
        self.descriptor.borrow_mut().cut_ask = ask;
    }

    /// Keep the newest valid hand-off block the cut round wrote before the handover.
    pub(crate) fn mark_cut_reply(&self, reply: Option<String>) {
        self.descriptor.borrow_mut().cut_reply = reply;
    }

    /// Take the hand-off block a resumed round kept across the handover.
    pub fn take_cut_reply(&self) -> Option<String> {
        self.descriptor.borrow_mut().cut_reply.take()
    }

    /// Note the newest valid hand-off block the running turn wrote, for a handover cut to keep.
    pub fn set_round_reply(&self, reply: &str) {
        *self.round_reply.borrow_mut() = Some(reply.to_owned());
    }

    /// The newest valid hand-off block the running turn wrote.
    pub fn round_reply(&self) -> Option<String> {
        self.round_reply.borrow().clone()
    }

    /// Mark or clear the handover's children-owed flag in the descriptor. The caller persists it.
    pub(crate) fn mark_children_owed(&self, owed: bool) {
        self.descriptor.borrow_mut().children_owed = owed;
    }

    /// Record that a client used the session, without a chat to read fields from.
    pub fn touch(&self, now_ms: u64) {
        self.descriptor.borrow_mut().updated_ms = now_ms;
    }

    /// Notify the wake gate: a turn started or ended, a client attached or detached, or a chat
    /// was put in place.
    fn changed(&self) {
        self.gate
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// A receiver on the wake gate; it fires on every `changed`.
    pub(crate) fn gate(&self) -> watch::Receiver<u64> {
        self.gate.subscribe()
    }

    /// Start the wait that wakes this session, cancelling the one already running. The token
    /// ends the new wait.
    pub(crate) fn start_wake(&self) -> CancellationToken {
        let token = CancellationToken::new();
        if let Some(previous) = self.wake.borrow_mut().replace(token.clone()) {
            previous.cancel();
        }
        token
    }

    /// End the wait that wakes this session, if one runs.
    pub(crate) fn stop_wake(&self) {
        if let Some(token) = self.wake.borrow_mut().take() {
            token.cancel();
        }
    }
}

/// Splits queued inputs into the texts and the images a descriptor saves. The images are empty when no
/// input holds one, and otherwise index-aligned with the texts.
pub(super) fn split_inputs(inputs: Vec<(String, Vec<ImageContent>)>) -> (Vec<String>, Vec<Vec<ImageContent>>) {
    if inputs.iter().all(|(_, images)| images.is_empty()) {
        return (inputs.into_iter().map(|(text, _)| text).collect(), Vec::new());
    }
    inputs.into_iter().unzip()
}

