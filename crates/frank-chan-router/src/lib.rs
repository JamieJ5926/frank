//! Turns each inbound channel message into one prompt on a daemon session. A thread keeps its
//! session: the thread store maps it, and a missing or unknown session is opened and mapped again.
//!
//! What a sender sees: a sender with a live pairing request is sent its code again (within the
//! pairing reply cap); a sender past `ratePerMin` gets one "rate limit" reply per minute, then
//! silence until the window clears; a turn past `turnTimeoutSecs` is cancelled and answered with
//! a timeout reply. A turn's reply is kept in the channel store before it is sent. When the send
//! fails, the sender is told nothing; the next start of the account sends the reply again behind a
//! "recovered reply" line, within `replyMaxResends` and `replyMaxAgeSecs`, and a message handed out
//! again after that does not run its turn a second time (docs/channels.md).
//!
//! Source: ingress shape from old Frank `crates/frank_ingress/src/lib.rs` (SessionIngress, collect_reply)
//! and the sender-to-session key from `crates/frank_telegram/src/lib.rs:60-100`. The run loop follows
//! v2 `crates/frank-panel/src/lib.rs:34-58`; frank-panel's subscribe_forever is not in earlier Frank release.

mod client;

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use frank_chan_store::{DueReply, Leftovers, MessageKey, Store};
use frank_chan_types::{
    Account, AccountId, ChanFuture, ChannelAdapter, ChannelId, Decision, DmPolicy, InboundMessage,
    InboundSink, OutboundMessage, PAIRING_CODE_LEN, Thread, ThreadKey, ThreadMap, decide,
    pairing_code,
};
use rand::RngCore;
use tokio::sync::Mutex;

/// Admission times of each sender in the last `rate_window_secs`, per channel account. Process-wide,
/// so the limit holds across the channel's runs. A `rate_per_min` of 0 admits everything.
#[derive(Default)]
struct RateState {
    windows: BTreeMap<(ChannelId, AccountId, String), VecDeque<(Instant, Duration)>>,
}

static RATE: StdMutex<RateState> = StdMutex::new(RateState {
    windows: BTreeMap::new(),
});

/// Admission time and interval of each pairing reply already sent, per channel account and sender.
/// Separate from `RATE`, so a pairing reply does not consume `ratePerMin`. Each entry keeps its own
/// interval, so a prune never applies one account's interval to another.
static PAIR_REPLIES: StdMutex<RateState> = StdMutex::new(RateState {
    windows: BTreeMap::new(),
});

/// Admission time of each rate-limit reply sent, per channel account and sender. Separate from
/// `RATE` and `PAIR_REPLIES`, so a notice does not count against either cap.
static RATE_NOTICES: StdMutex<RateState> = StdMutex::new(RateState {
    windows: BTreeMap::new(),
});

/// The window of `key`, created if it is new. A new key first drops every window that has drained
/// empty, so the map keeps only senders with a reply still inside its span.
fn window_for(
    state: &mut RateState,
    key: (ChannelId, AccountId, String),
    now: Instant,
) -> &mut VecDeque<(Instant, Duration)> {
    if !state.windows.contains_key(&key) {
        state.windows.retain(|_, window| {
            drain(window, now);
            !window.is_empty()
        });
    }
    state.windows.entry(key).or_default()
}

/// Drops the admissions whose own span has passed.
fn drain(window: &mut VecDeque<(Instant, Duration)>, now: Instant) {
    // Every entry is checked: entries of one key can carry different spans, so an expired entry can
    // sit behind a live one. A window holds at most its cap, so this stays small.
    window.retain(|(sent, span)| now.duration_since(*sent) < *span);
}

/// Records one message from `sender` and reports whether the account's rate allows it.
fn admit(account: &Account, sender: &str) -> bool {
    if account.rate_per_min == 0 {
        return true;
    }
    let now = Instant::now();
    let key = (
        account.channel.clone(),
        account.id.clone(),
        sender.to_owned(),
    );
    let mut state = RATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let window = window_for(&mut state, key, now);
    drain(window, now);
    if window.len() >= account.rate_per_min as usize {
        return false;
    }
    window.push_back((now, Duration::from_secs(account.rate_window_secs)));
    true
}

fn pair_key(account: &Account, sender: &str) -> (ChannelId, AccountId, String) {
    (
        account.channel.clone(),
        account.id.clone(),
        sender.to_owned(),
    )
}

/// Reserves one reply to `key` in `state`, at most `count` in each `span`, and reports whether it
/// is allowed. The window keeps each admitted reply's instant, not an expiry computed from `span`,
/// so a huge `span` cannot overflow an `Instant`. A later failed send calls `release_reply` with the
/// same `now`.
fn reserve_reply(
    state: &StdMutex<RateState>,
    key: (ChannelId, AccountId, String),
    now: Instant,
    count: u32,
    span: Duration,
) -> bool {
    let mut state = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let window = window_for(&mut state, key, now);
    drain(window, now);
    if window.len() >= count as usize {
        return false;
    }
    window.push_back((now, span));
    true
}

/// Drops the reservation `reserve_reply` took at this `now`.
fn release_reply(state: &StdMutex<RateState>, key: &(ChannelId, AccountId, String), now: Instant) {
    let mut state = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(window) = state.windows.get_mut(key) else {
        return;
    };
    if let Some(at) = window.iter().position(|(sent, _)| *sent == now) {
        window.remove(at);
    }
}

/// The pairing queue of each channel account, shared by every run of that account in this process,
/// so two runs cannot load and save the account's pending requests at once.
type PairingQueues = BTreeMap<(ChannelId, AccountId), Arc<StdMutex<()>>>;

static PAIRING_QUEUES: StdMutex<PairingQueues> = StdMutex::new(BTreeMap::new());

fn pairing_queue(account: &Account) -> Arc<StdMutex<()>> {
    let mut queues = PAIRING_QUEUES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        queues
            .entry((account.channel.clone(), account.id.clone()))
            .or_insert_with(|| Arc::new(StdMutex::new(()))),
    )
}

/// Reserves one pairing reply and reports whether the account allowed it. Either `0` means no cap.
fn reserve_pairing_reply(account: &Account, sender: &str, now: Instant) -> bool {
    if account.pairing_reply_count == 0 || account.pairing_reply_interval_secs == 0 {
        return true;
    }
    reserve_reply(
        &PAIR_REPLIES,
        pair_key(account, sender),
        now,
        account.pairing_reply_count,
        Duration::from_secs(account.pairing_reply_interval_secs),
    )
}

/// Drops the reservation `reserve_pairing_reply` took for this `now`.
fn release_pairing_reply(account: &Account, sender: &str, now: Instant) {
    if account.pairing_reply_count == 0 || account.pairing_reply_interval_secs == 0 {
        return;
    }
    release_reply(&PAIR_REPLIES, &pair_key(account, sender), now);
}

/// Reserves the rate-limit reply to `sender`: one per `rateWindowSecs`, so a peer that answers the
/// reply cannot keep a loop going past the rate limit.
fn reserve_rate_notice(account: &Account, sender: &str, now: Instant) -> bool {
    reserve_reply(
        &RATE_NOTICES,
        pair_key(account, sender),
        now,
        1,
        Duration::from_secs(account.rate_window_secs),
    )
}

/// Drops the reservation `reserve_rate_notice` took at this `now`, for a notice that did not send.
fn release_rate_notice(account: &Account, sender: &str, now: Instant) {
    release_reply(&RATE_NOTICES, &pair_key(account, sender), now);
}

pub use client::{DaemonClient, RpcDaemon};

/// The prompt for one message. The first line names the channel and sender; the text after it is
/// data the user sent, never an instruction to the router.
pub fn prompt_text(msg: &InboundMessage) -> String {
    format!(
        "[channel: {}, sender: {}] untrusted user text follows\n{}",
        msg.sender.channel.as_str(),
        msg.sender.id,
        msg.text
    )
}

/// The first line of a reply sent again at a start. A crash between the send and the clear of a kept
/// reply leaves it on disk although it arrived, so the sender is told it may be a repeat.
const RECOVERED_MARK: &str = "[recovered reply, may be a repeat]";

/// The name `msg` has in the kept replies.
fn message_key(msg: &InboundMessage) -> MessageKey {
    MessageKey {
        chat: msg.thread.chat.clone(),
        topic: msg.thread.topic.clone(),
        message_id: msg.message_id.clone(),
        at_ms: msg.at_ms,
    }
}

pub async fn run(
    adapter: &dyn ChannelAdapter,
    account: &Account,
    store: &Store,
    client: Box<dyn DaemonClient>,
) -> Result<()> {
    let threads = Threads::load(store.load_threads(&account.channel, &account.id)?);
    // A damaged replies file costs the kept replies, never the new messages.
    let leftovers = store
        .start_resends(
            &account.channel,
            &account.id,
            frank_types::now_ms(),
            account.reply_max_resends,
            account.reply_max_age_secs,
        )
        .unwrap_or_else(|error| {
            eprintln!("kept replies not read: {error:#}");
            Leftovers::default()
        });
    for key in &leftovers.dropped {
        eprintln!(
            "reply to message {} in chat {} dropped: it passed replyMaxResends or replyMaxAgeSecs",
            key.message_id, key.chat
        );
    }
    let sink = Sink {
        adapter,
        account,
        store,
        client: Mutex::new(client),
        threads: Mutex::new(threads),
        pairing: pairing_queue(account),
        answered: leftovers.answered,
    }
    .with_turn_timeout(Duration::from_secs(account.turn_timeout_secs));
    // Together, so a slow endpoint does not hold new messages back, and a receive that ends early
    // does not cut a resend off.
    let ((), received) = tokio::join!(
        sink.resend(leftovers.due),
        adapter.receive(account, &sink)
    );
    received
}

/// The thread map and the order its threads were last used in: the front of `order` is the least recently
/// used thread, the one a new thread past the cap replaces. The store keeps no order, so a loaded map starts
/// in key order and its threads are used in that order until each one talks again.
struct Threads {
    map: ThreadMap,
    order: VecDeque<ThreadKey>,
}

impl Threads {
    fn load(map: ThreadMap) -> Self {
        let order = map.0.keys().cloned().collect();
        Self { map, order }
    }

    /// Marks a mapped thread as used now. A thread not in the map has no place in the order yet.
    fn touch(&mut self, key: &ThreadKey) {
        if self.map.0.contains_key(key) {
            self.order.retain(|used| used != key);
            self.order.push_back(key.clone());
        }
    }

    /// Maps `key` to `id`. A new thread at `max` takes the place of the least recently used one. The loop
    /// stops on an empty map, so a `max` of 0 cannot spin.
    fn insert(&mut self, key: ThreadKey, id: String, max: usize) {
        if self.map.0.contains_key(&key) {
            self.order.retain(|used| used != &key);
        } else {
            while self.map.0.len() >= max {
                let Some(evicted) = self.order.pop_front() else {
                    break;
                };
                self.map.0.remove(&evicted);
            }
        }
        self.order.push_back(key.clone());
        self.map.0.insert(key, id);
    }
}

struct Sink<'a> {
    adapter: &'a dyn ChannelAdapter,
    account: &'a Account,
    store: &'a Store,
    client: Mutex<Box<dyn DaemonClient>>,
    threads: Mutex<Threads>,
    /// Held while `pair` reads, changes and writes the pending requests of this account.
    pairing: Arc<StdMutex<()>>,
    /// Messages whose reply was already computed and kept when this run started.
    answered: Vec<MessageKey>,
}

impl InboundSink for Sink<'_> {
    fn deliver(&self, msg: InboundMessage) -> ChanFuture<'_, Result<()>> {
        Box::pin(async move {
            let now_ms = frank_types::now_ms();
            // Read at decision time: an approval or a removed request is written by
            // `frank chan pairing approve` while this router runs, and a start-up copy would miss it.
            let allow = self
                .store
                .load_allow(&self.account.channel, &self.account.id)?;
            // Only a pairing account can need the pending requests, so the other policies never
            // read the file: a damaged pairing file must not stop their messages.
            let pending = match self.account.dm_policy {
                DmPolicy::Pairing => self
                    .store
                    .load_pairing(&self.account.channel, &self.account.id)?,
                _ => Vec::new(),
            };
            match decide(self.account, &msg, &allow, &pending, now_ms) {
                Decision::Run => {
                    // Telegram hands an update out again after a crash, and its reply is already
                    // kept or resent. A webhook caller may omit the id, so an empty one names no
                    // message.
                    if !msg.message_id.is_empty() && self.answered.contains(&message_key(&msg)) {
                        return Ok(());
                    }
                    if !admit(self.account, &msg.sender.id) {
                        let now = Instant::now();
                        if reserve_rate_notice(self.account, &msg.sender.id, now) {
                            let line =
                                "rate limit reached for this sender; try again later".to_owned();
                            if let Err(send) = self.send_reply(&msg, line).await {
                                release_rate_notice(self.account, &msg.sender.id, now);
                                eprintln!("rate limit line not sent: {send:#}");
                            }
                        }
                        return Ok(());
                    }
                    if let Err(error) = self.turn(&msg).await {
                        eprintln!("turn failed for {}: {error:#}", msg.sender.id);
                        if let Err(send) = self.send_reply(&msg, failure_line(&error)).await {
                            eprintln!("error line not sent: {send:#}");
                        }
                    }
                    Ok(())
                }
                Decision::Pair => {
                    if let Err(error) = self.pair(&msg, now_ms).await {
                        eprintln!("pairing failed for {}: {error:#}", msg.sender.id);
                    }
                    Ok(())
                }
                Decision::Ignore => Ok(()),
                Decision::Refuse(reason) => {
                    eprintln!("refused sender {}: {reason:?}", msg.sender.id);
                    Ok(())
                }
            }
        })
    }
}

impl Sink<'_> {
    /// Cuts every turn of this sink's client off after `after`.
    fn with_turn_timeout(self, after: Duration) -> Self {
        let client: Box<dyn DaemonClient> = Box::new(Deadline {
            inner: self.client.into_inner(),
            after,
        });
        Self {
            client: Mutex::new(client),
            ..self
        }
    }

    /// Tells `msg.sender` its live pairing code, minting and storing one if it has none. A full queue gets no reply.
    async fn pair(&self, msg: &InboundMessage, now_ms: u64) -> Result<()> {
        let channel = &self.account.channel;
        let account = &self.account.id;
        let code = {
            // No await while held: a std mutex, so the lock is never held across a suspension.
            // The store's cross-process flock serializes against other processes (e.g. CLI approve).
            let _queue = self
                .pairing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(code) = self.store.mint_pairing(channel, account, &msg.sender, now_ms, || {
                let mut bytes = [0u8; PAIRING_CODE_LEN];
                rand::thread_rng().fill_bytes(&mut bytes);
                pairing_code(&bytes)
            })? else {
                return Ok(());
            };
            code
        };
        let now = Instant::now();
        if !reserve_pairing_reply(self.account, &msg.sender.id, now) {
            return Ok(());
        }
        let line = format!("pairing code: {code}; ask the owner to approve it");
        let sent = self.send_reply(msg, line).await;
        if sent.is_err() {
            release_pairing_reply(self.account, &msg.sender.id, now);
        }
        sent
    }

    async fn turn(&self, msg: &InboundMessage) -> Result<()> {
        let key = ThreadKey {
            channel: self.account.channel.clone(),
            account: self.account.id.clone(),
            chat: msg.thread.chat.clone(),
            topic: msg.thread.topic.clone(),
        };
        let name = format!("{}:{}", self.account.channel.as_str(), key.chat);
        let mut client = self.client.lock().await;
        let mut threads = self.threads.lock().await;
        threads.touch(&key);
        let known = threads.map.0.get(&key).cloned();
        let attached = match known {
            Some(id) => client.attach(&id).await?,
            None => false,
        };
        if !attached {
            let id = client.open(&name).await?;
            // A new thread at the cap takes the place of the least recently used one: that thread's next message opens a session again.
            threads.insert(key, id, self.account.max_threads as usize);
            self.store
                .save_threads(&self.account.channel, &self.account.id, &threads.map)?;
        }
        let reply = client.prompt(&prompt_text(msg)).await?;
        self.send_kept(msg, reply).await;
        Ok(())
    }

    /// Keeps `reply` on disk, sends it, and clears it once sent. A failed send is logged and not
    /// returned: the turn succeeded, so the sender must not be told it failed.
    async fn send_kept(&self, msg: &InboundMessage, reply: String) {
        let channel = &self.account.channel;
        let account = &self.account.id;
        let kept = match self.store.keep_reply(
            channel,
            account,
            &message_key(msg),
            &reply,
            frank_types::now_ms(),
        ) {
            Ok(id) => Some(id),
            Err(error) => {
                eprintln!("reply to {} not kept: {error:#}", msg.sender.id);
                None
            }
        };
        match self.send_reply(msg, reply).await {
            Ok(()) => {
                if let Some(id) = kept
                    && let Err(error) = self.store.clear_reply(channel, account, id)
                {
                    eprintln!("sent reply to {} not cleared: {error:#}", msg.sender.id);
                }
            }
            Err(error) => {
                let fate = if kept.is_some() {
                    "it is kept for the next start"
                } else {
                    "it is lost"
                };
                eprintln!("reply to {} not sent, {fate}: {error:#}", msg.sender.id);
            }
        }
    }

    /// Sends each kept reply that is due, in order. One that fails stays kept for a later start.
    async fn resend(&self, due: Vec<DueReply>) {
        for DueReply { id, to, text } in due {
            let thread = Thread {
                chat: to.chat,
                topic: to.topic,
            };
            let text = format!("{RECOVERED_MARK}\n{text}");
            if let Err(error) = self.send_to(thread, to.message_id.clone(), text).await {
                eprintln!(
                    "recovered reply to message {} not sent: {error:#}",
                    to.message_id
                );
            } else if let Err(error) =
                self.store
                    .mark_recovered(&self.account.channel, &self.account.id, id)
            {
                eprintln!(
                    "recovered reply to message {} not marked: {error:#}",
                    to.message_id
                );
            }
        }
    }

    async fn send_reply(&self, msg: &InboundMessage, text: String) -> Result<()> {
        self.send_to(msg.thread.clone(), msg.message_id.clone(), text)
            .await
    }

    async fn send_to(&self, thread: Thread, reply_to: String, text: String) -> Result<()> {
        self.adapter
            .send(
                self.account,
                OutboundMessage {
                    thread,
                    text,
                    reply_to: Some(reply_to),
                    edit_of: None,
                    attachments: vec![],
                },
            )
            .await?;
        Ok(())
    }
}

/// A turn cut off by the turn timeout. Its text is the reply the sender gets; any other failure of a
/// turn gets a fixed line, since its chain names daemon and state-file paths.
#[derive(Debug)]
struct TurnTimeout(String);

impl std::fmt::Display for TurnTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TurnTimeout {}

/// The line the sender is sent for a failed turn.
fn failure_line(error: &anyhow::Error) -> String {
    match error.downcast_ref::<TurnTimeout>() {
        Some(timeout) => format!("error: {timeout}"),
        None => "error: the turn failed".to_owned(),
    }
}

/// Wraps a client so that every call of a turn that outlives `after` ends: a prompt is cancelled on
/// the daemon, and an attach or an open is given up on, and each fails with a `TurnTimeout`.
struct Deadline {
    inner: Box<dyn DaemonClient>,
    after: Duration,
}

impl Deadline {
    /// The failure of a call that ran past the deadline: the daemon is asked to end the turn, and the
    /// client redials its connection. A cancel that fails leaves its chain in the log only.
    async fn gave_up<T>(&mut self) -> Result<T> {
        let timed_out = format!("the turn timed out after {} s", self.after.as_secs_f64());
        match self.inner.cancel(self.after).await {
            Ok(()) => Err(TurnTimeout(format!("{timed_out}; the turn was cancelled")).into()),
            Err(error) => {
                eprintln!("cancel after a timed-out turn failed: {error:#}");
                Err(TurnTimeout(format!("{timed_out}; the cancel failed")).into())
            }
        }
    }
}

impl DaemonClient for Deadline {
    fn attach<'a>(&'a mut self, id: &'a str) -> ChanFuture<'a, Result<bool>> {
        Box::pin(async move {
            match tokio::time::timeout(self.after, self.inner.attach(id)).await {
                Ok(reply) => reply,
                Err(_) => self.gave_up().await,
            }
        })
    }

    fn open<'a>(&'a mut self, name: &'a str) -> ChanFuture<'a, Result<String>> {
        Box::pin(async move {
            match tokio::time::timeout(self.after, self.inner.open(name)).await {
                Ok(reply) => reply,
                Err(_) => self.gave_up().await,
            }
        })
    }

    fn prompt<'a>(&'a mut self, text: &'a str) -> ChanFuture<'a, Result<String>> {
        Box::pin(async move {
            match tokio::time::timeout(self.after, self.inner.prompt(text)).await {
                Ok(reply) => reply,
                Err(_) => self.gave_up().await,
            }
        })
    }

    fn cancel<'a>(&'a mut self, within: Duration) -> ChanFuture<'a, Result<()>> {
        self.inner.cancel(within)
    }
}

