//! The messaging hub: a durable inbox per agent, the agent registry, group channels and presence.
//! Lifted from the donor's hub backend (`crates/frank_orch/src/hub_backend.rs`, commit b134a9536).
//! Concurrency is a std `Mutex` per table plus a tokio `watch` that counts arrivals, so the `hub`
//! tool's `wait` op can sleep until mail lands without polling.

pub mod broker;
pub mod channel;
pub mod inbox;
pub mod irc;
pub mod presence;
mod excerpt;

pub use broker::{AgentRow, AgentState, Broker, Receipt, names_root};
pub use excerpt::excerpt;
pub use inbox::{Envelope, InboxStore};
pub use presence::{Activity, PresenceRow};

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::{Context, Result};
use channel::ChannelIndex;
use frank_panel_wire::{IrcChannel, IrcMessage};
use tokio::sync::watch;

const PARKED_REASON: &str = "agent has finished";

/// How many read and pointer position writes this process has queued and not finished, and the signal
/// that one ended.
static PENDING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// One position write, counted from when it is queued until it has run, or was dropped unrun.
struct PendingWrite;

impl PendingWrite {
    fn queued() -> Self {
        *lock(&PENDING.0) += 1;
        Self
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        *lock(&PENDING.0) -= 1;
        PENDING.1.notify_all();
    }
}

/// Runs `write` on the blocking pool, counted for [`flush`]. Needs a tokio runtime.
fn write_position(write: impl FnOnce() + Send + 'static) {
    let pending = PendingWrite::queued();
    drop(tokio::task::spawn_blocking(move || {
        let _pending = pending;
        write();
    }));
}

/// Waits until every queued channel membership and mail position is written. Each daemon exit and exec
/// calls it: neither waits for the blocking pool, and mail whose position is not on disk is handed out
/// again by the next process.
pub fn flush() {
    channel::flush();
    let pending = lock(&PENDING.0);
    drop(PENDING.1.wait_while(pending, |writes| *writes > 0).unwrap_or_else(PoisonError::into_inner));
}

/// The text of one `<mail-pointers>` user message and the envelopes it covers.
pub struct PointerBlock {
    pub text: String,
    pub last_seq: u64,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub dir: PathBuf,
    pub root_name: String,
    pub default_room: String,
    pub history_limit: usize,
    pub wait_timeout_ms: u64,
}

#[derive(Clone, Copy)]
struct Delivery<'a> {
    urgent: bool,
    fanout: bool,
    post: Option<&'a Post>,
}

/// One channel post. Every member's ring entry carries its id and time, so a reader can tell that they
/// are one message.
struct Post {
    id: String,
    ts_ms: u64,
    channel: IrcChannel,
}

/// How far one agent's consuming reads have reached in this process, ahead of the cursor files while
/// their writes are still on the blocking pool.
#[derive(Debug, Clone, Default)]
struct Claim {
    cursor: u64,
    filtered: BTreeMap<String, u64>,
}

pub struct Hub {
    config: HubConfig,
    inbox: InboxStore,
    broker: Mutex<Broker>,
    channels: Mutex<ChannelIndex>,
    activity: Mutex<BTreeMap<String, Activity>>,
    /// Counts mail that landed in any inbox. A `hub wait` reads, then sleeps on this, so a send
    /// between the read and the sleep cannot be missed.
    arrivals: watch::Sender<u64>,
    /// The newest hub sends, oldest first, for the IRC tab. Capped at `history_limit` by `note`.
    traffic: Mutex<VecDeque<IrcMessage>>,
    /// Its lock also serializes consuming reads, so no two take the same envelope.
    claims: Mutex<BTreeMap<String, Claim>>,
    /// The seq each agent's chat has pointed at, ahead of the file while its write is still on the
    /// blocking pool.
    pointed: Mutex<BTreeMap<String, u64>>,
}

impl Hub {
    pub fn open(config: HubConfig) -> Result<Arc<Hub>> {
        std::fs::create_dir_all(&config.dir)
            .with_context(|| format!("creating {}", config.dir.display()))?;
        let channels = Mutex::new(ChannelIndex::load(&config.dir));
        Ok(Arc::new(Hub {
            inbox: InboxStore::open(config.dir.clone()),
            config,
            broker: Mutex::new(Broker::new()),
            channels,
            activity: Mutex::new(BTreeMap::new()),
            arrivals: watch::channel(0).0,
            traffic: Mutex::new(VecDeque::new()),
            claims: Mutex::new(BTreeMap::new()),
            pointed: Mutex::new(BTreeMap::new()),
        }))
    }

    pub fn config(&self) -> &HubConfig {
        &self.config
    }

    pub fn dir(&self) -> &Path {
        &self.config.dir
    }

    /// The file `agent`'s mail is kept in.
    pub fn inbox_file(&self, agent: &str) -> PathBuf {
        self.inbox.file_of(agent)
    }

    pub fn root(&self) -> String {
        self.config.root_name.clone()
    }

    pub fn open_agent(&self, id: &str, parent: Option<&str>, name: &str) {
        lock(&self.broker).register(id, parent, name);
    }

    pub fn bind_agent(&self, id: &str, seat: &str, model: &str) {
        lock(&self.broker).bind(id, seat, model);
    }

    pub fn bind_lane(&self, id: &str, lane: &str) {
        lock(&self.broker).bind_lane(id, lane);
    }

    pub fn agent_of_lane(&self, lane: &str) -> Option<String> {
        lock(&self.broker).agent_of_lane(lane)
    }

    pub fn set_state(&self, id: &str, state: AgentState) {
        lock(&self.broker).set_state(id, state);
    }

    pub fn close_agent(&self, id: &str) {
        self.close_agents(&[id]);
    }

    pub fn close_agents(&self, ids: &[&str]) {
        if ids.is_empty() {
            return;
        }
        for id in ids {
            lock(&self.broker).set_state(id, AgentState::Parked);
        }
        let mut removed = false;
        for id in ids {
            removed |= lock(&self.channels).remove_agent(id);
        }
        if removed {
            let _ = self.save_memberships();
        }
    }

    pub fn forget_agent(&self, id: &str) {
        if !lock(&self.broker).forget(id) {
            return;
        }
        lock(&self.activity).remove(id);
        lock(&self.claims).remove(id);
        lock(&self.pointed).remove(id);
        lock(&self.channels).remove_agent(id);
        let _ = self.save_memberships();
        self.inbox.forget(id);
    }

    pub fn agent(&self, id: &str) -> Option<AgentRow> {
        lock(&self.broker).get(id).cloned()
    }

    /// Every registered agent id, finished agents included until they are forgotten.
    pub fn ids(&self) -> Vec<String> {
        lock(&self.broker).rows().into_iter().map(|row| row.id).collect()
    }

    /// Moves `agent`'s read cursor to `upto`, the newest seq its inbox held before it opened. Only for
    /// a brand-new child, so it does not read mail meant for an earlier namesake; re-registering an
    /// agent must keep its unread mail. It syncs files, so an async caller runs it off the loop and
    /// waits for it before the child can read.
    pub fn skip_backlog(&self, agent: &str, upto: u64) -> Result<(), String> {
        lock(&self.claims).remove(agent);
        self.inbox.set_cursor(agent, upto).map_err(message)
    }

    pub fn roster(&self) -> Vec<PresenceRow> {
        let rows = lock(&self.broker).rows();
        let activity = lock(&self.activity).clone();
        let unread: BTreeMap<String, u64> = rows
            .iter()
            .map(|row| (row.id.clone(), self.unread(&row.id).unwrap_or(0)))
            .collect();
        presence::rows(&rows, &activity, &unread)
    }

    pub fn resolve(&self, peer: &str) -> Result<String, String> {
        lock(&self.broker).resolve(peer, &self.config.root_name)
    }

    /// Delivers `text` to one agent. A finished target yields a receipt with `delivered: false`, not
    /// an error, so a fan-out can report who was missed. Urgent mail goes to the root, or from a lane
    /// to its own parent.
    pub fn send(
        &self,
        from: &str,
        to: &str,
        text: &str,
        reply_to: Option<&str>,
        urgent: bool,
    ) -> Result<Vec<Receipt>, String> {
        if let Err(reason) = check_live_agent(&lock(&self.broker), from) {
            self.note(from, to, text, false, Some(reason.clone()));
            return Err(reason);
        }
        self.post(from, to, text, reply_to, urgent)
    }

    /// Delivers the report of `from`'s own run. The daemon posts it for the lane, so a lane that has
    /// finished or left the hub still gets its report out: a short report waits for its second to end,
    /// and a later settle or the end of a hold may close the lane before then.
    pub fn send_report(&self, from: &str, to: &str, text: &str) -> Result<Vec<Receipt>, String> {
        self.post(from, to, text, None, false)
    }

    /// [`Hub::send`] past the check of the sender.
    fn post(
        &self,
        from: &str,
        to: &str,
        text: &str,
        reply_to: Option<&str>,
        urgent: bool,
    ) -> Result<Vec<Receipt>, String> {
        // The broker lock ends with this block: delivery appends and syncs the inbox.
        let (target, state) = {
            let broker = lock(&self.broker);
            let target = match broker.resolve(to, &self.config.root_name) {
                Ok(target) => target,
                Err(reason) => {
                    self.note(from, to, text, false, Some(reason.clone()));
                    return Err(reason);
                }
            };
            if target == from {
                let reason = format!("cannot message {to}: that is this agent");
                self.note(from, to, text, false, Some(reason.clone()));
                return Err(reason);
            }
            let parent = broker.get(from).and_then(|row| row.parent.as_deref());
            if urgent && target != self.root() && parent != Some(target.as_str()) {
                let reason = format!(
                    "urgent mail goes to the root, or from a lane to its own parent; {to} is neither"
                );
                self.note(from, to, text, false, Some(reason.clone()));
                return Err(reason);
            }
            let state = broker.get(&target).map(|row| row.state);
            (target, state)
        };
        let receipt = self
            .deliver(
                state,
                from,
                &target,
                text,
                reply_to,
                Delivery {
                    urgent,
                    fanout: false,
                    post: None,
                },
            )
            .map_err(|failure| failure.reason)?;
        Ok(vec![receipt])
    }

    pub fn send_group(
        &self,
        from: &str,
        room: Option<&str>,
        channel: &str,
        text: &str,
    ) -> Result<Vec<Receipt>, String> {
        let (id, ts_ms) = mint();
        let post = Post {
            id,
            ts_ms,
            channel: self.channel(room, channel),
        };
        let room = self.room(room);
        let members: Vec<(String, Option<AgentState>)> = {
            let broker = lock(&self.broker);
            if let Err(reason) = check_live_agent(&broker, from) {
                self.record(Some(&post), from, channel, text, false, Some(reason.clone()));
                return Err(reason);
            }
            let members = lock(&self.channels).members(&room, channel);
            if !members.iter().any(|member| member == from) {
                let reason = format!("not a member of {room}/{channel}");
                self.record(Some(&post), from, channel, text, false, Some(reason.clone()));
                return Err(reason);
            }
            members
                .into_iter()
                .filter(|member| member != from)
                .map(|member| {
                    let state = broker.get(&member).map(|row| row.state);
                    (member, state)
                })
                .collect()
        };
        Ok(members
            .iter()
            .map(|(member, state)| self.deliver_or_fail(*state, from, member, text, Some(&post)))
            .collect())
    }

    pub fn broadcast(&self, from: &str, text: &str) -> Result<Vec<Receipt>, String> {
        let targets: Vec<(String, Option<AgentState>)> = {
            let broker = lock(&self.broker);
            if let Err(reason) = check_live_agent(&broker, from) {
                self.note(from, "all", text, false, Some(reason.clone()));
                return Err(reason);
            }
            broker
                .targets(from)
                .into_iter()
                // A finished agent takes no mail, and every finished child stays registered, so a
                // broadcast would otherwise collect a failure per child the session ever ran.
                .filter_map(|target| {
                    let state = broker.get(&target)?.state;
                    state.takes_mail().then_some((target, Some(state)))
                })
                .collect()
        };
        Ok(targets
            .iter()
            .map(|(target, state)| self.deliver_or_fail(*state, from, target, text, None))
            .collect())
    }

    /// Reads an inbox. An explicit `cursor` is a raw read that consumes nothing. Without one, a
    /// read with `peek == false` takes what it returns, and a peek returns the same envelopes again
    /// on every call. An unfiltered take advances the read cursor. A `from` take advances that
    /// sender's own position instead, since moving the cursor would drop mail from every other
    /// sender, and every later cursor-less read skips what that position covers.
    ///
    /// A take counts at once and its file, which a restarted process reads, is synced on the
    /// blocking pool, so it needs a tokio runtime. Nothing awaits between the take and the return:
    /// a caller aborted earlier has consumed nothing. A process that dies before the sync hands the
    /// same mail out again.
    pub fn inbox(
        &self,
        agent: &str,
        cursor: Option<u64>,
        from: Option<&str>,
        peek: bool,
    ) -> Result<Vec<Envelope>, String> {
        self.read_up_to(agent, cursor, from, peek, self.config.history_limit)
    }

    /// The drain of `inbox` that takes only the oldest `limit` messages, never more than the
    /// history limit. The rest stay unread.
    pub fn drain(
        &self,
        agent: &str,
        from: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Envelope>, String> {
        let limit = limit.min(self.config.history_limit);
        self.read_up_to(agent, None, from, false, limit)
    }

    /// `inbox` as a peek, on the blocking pool. It consumes nothing, so an aborted caller takes no
    /// mail. A caller that consumes takes what this returns on its own side, after the await. A
    /// failed join is an error. Needs a tokio runtime.
    pub async fn peek_inbox(
        self: &Arc<Self>,
        agent: &str,
        cursor: Option<u64>,
        from: Option<&str>,
    ) -> Result<Vec<Envelope>, String> {
        let hub = Arc::clone(self);
        let (agent, from) = (agent.to_owned(), from.map(str::to_owned));
        tokio::task::spawn_blocking(move || hub.inbox(&agent, cursor, from.as_deref(), true))
            .await
            .map_err(|error| format!("hub read did not finish: {error}"))?
    }

    /// `drain` on the blocking pool: the take and its position write both happen there, and the
    /// caller gets the envelopes after the await. Two takes of one agent never return the same
    /// envelope, since `read_up_to` holds the claims lock across its read and moves the claim before
    /// it returns. A caller dropped during the await loses what this returns, though the take still
    /// happened. A failed join is an error, and the take may have happened too. Needs a tokio runtime.
    pub async fn drain_inbox(
        self: &Arc<Self>,
        agent: &str,
        from: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Envelope>, String> {
        let hub = Arc::clone(self);
        let (agent, from) = (agent.to_owned(), from.map(str::to_owned));
        tokio::task::spawn_blocking(move || hub.drain(&agent, from.as_deref(), limit))
            .await
            .map_err(|error| format!("hub take did not finish: {error}"))?
    }

    fn read_up_to(
        &self,
        agent: &str,
        cursor: Option<u64>,
        from: Option<&str>,
        peek: bool,
        limit: usize,
    ) -> Result<Vec<Envelope>, String> {
        if lock(&self.broker).get(agent).is_none() {
            return Err(format!("unknown agent: {agent}"));
        }
        if let Some(seq) = cursor {
            let mut envelopes = self.inbox.read(agent, seq).map_err(message)?;
            envelopes.retain(|envelope| from.is_none_or(|sender| envelope.from == sender));
            envelopes.truncate(self.config.history_limit);
            return Ok(envelopes);
        }
        let mut claims = lock(&self.claims);
        let claim = claims.entry(agent.to_owned()).or_default();
        let after = self.inbox.cursor(agent).map_err(message)?.max(claim.cursor);
        let mut envelopes = self.untaken(agent, claim, after)?;
        envelopes.retain(|envelope| from.is_none_or(|sender| envelope.from == sender));
        envelopes.truncate(limit);
        if let Some(last) = envelopes.last().filter(|_| !peek) {
            let seq = last.seq;
            match from {
                Some(sender) => {
                    claim.filtered.insert(sender.to_owned(), seq);
                }
                None => claim.cursor = seq,
            }
            self.save_position(agent, from, seq);
        }
        Ok(envelopes)
    }

    /// Writes a consuming read's position on the blocking pool.
    fn save_position(&self, agent: &str, from: Option<&str>, seq: u64) {
        let store = self.inbox.clone();
        let (agent, from) = (agent.to_owned(), from.map(str::to_owned));
        write_position(move || {
            let saved = match &from {
                Some(sender) => store.set_filtered(&agent, sender, seq),
                None => store.set_cursor(&agent, seq),
            };
            if let Err(error) = saved {
                eprintln!("frank: the read position of {agent} was not saved: {error:#}");
            }
        });
    }

    /// Envelopes for `agent` with seq greater than the later of the seq its chat has pointed at and
    /// the agent's stored read cursor. Peeks: the stored cursor does not move, so the root's own `hub
    /// inbox` still lists them.
    pub fn unpointed(&self, agent: &str) -> Result<Vec<Envelope>, String> {
        if lock(&self.broker).get(agent).is_none() {
            return Err(format!("unknown agent: {agent}"));
        }
        let held = lock(&self.pointed).get(agent).copied().unwrap_or(0);
        let pointed = self.inbox.pointed(agent).map_err(message)?.max(held);
        let claim = self.claim(agent);
        let cursor = self.inbox.cursor(agent).map_err(message)?.max(claim.cursor);
        let mut envelopes = self.untaken(agent, &claim, pointed.max(cursor))?;
        envelopes.truncate(self.config.history_limit);
        Ok(envelopes)
    }

    /// The unpointed envelopes addressed to `agent` which a wait ends for. For the root, every
    /// non-fan-out envelope counts: its lanes are its own addressed senders, and it has no parent
    /// to hear from instead. For any other agent, mail from its parent or from the root counts, and
    /// so does urgent mail from one of its children. A fan-out (a broadcast or a group send) is
    /// always left out, so a message to every agent does not end a wait that names one job.
    pub fn addressed_unpointed(&self, agent: &str) -> Result<Vec<Envelope>, String> {
        let parent = lock(&self.broker).get(agent).and_then(|row| row.parent.clone());
        let root = self.root();
        let from_root = agent == root;
        Ok(self
            .unpointed(agent)?
            .into_iter()
            .filter(|envelope| {
                !envelope.fanout
                    && (from_root
                        || envelope.from == root
                        || parent.as_deref() == Some(envelope.from.as_str())
                        || (envelope.urgent
                            && lock(&self.broker)
                                .get(&envelope.from)
                                .and_then(|row| row.parent.as_deref())
                                == Some(agent)))
            })
            .collect())
    }

    /// Records that `agent`'s chat has pointed at mail up to `seq`. The position counts at once; its
    /// file, which a restarted chat reads, is synced on the blocking pool. Needs a tokio runtime.
    pub fn mark_pointed(self: &Arc<Self>, agent: &str, seq: u64) {
        {
            let mut pointed = lock(&self.pointed);
            let held = pointed.entry(agent.to_owned()).or_default();
            *held = (*held).max(seq);
        }
        let hub = Arc::clone(self);
        let agent = agent.to_owned();
        write_position(move || {
            if let Err(error) = hub.inbox.set_pointed(&agent, seq) {
                eprintln!("frank: the mail pointer position of {agent} was not saved: {error:#}");
            }
        });
    }

    pub fn arrivals(&self) -> watch::Receiver<u64> {
        self.arrivals.subscribe()
    }

    pub fn subscribe(&self, agent: &str, room: Option<&str>, channel: &str) -> Result<(), String> {
        let room = self.room(room);
        check_live_agent(&lock(&self.broker), agent)?;
        lock(&self.channels).subscribe(agent, &room, channel);
        self.save_memberships_now().map_err(message)
    }

    pub fn unsubscribe(&self, agent: &str, room: Option<&str>, channel: &str) {
        let room = self.room(room);
        lock(&self.channels).unsubscribe(agent, &room, channel);
        let _ = self.save_memberships();
    }

    pub fn save_memberships(&self) -> Result<()> {
        lock(&self.channels).persist(&self.config.dir)
    }

    fn save_memberships_now(&self) -> Result<()> {
        lock(&self.channels).persist_and_wait(&self.config.dir)
    }

    pub fn members(&self, room: Option<&str>, channel: &str) -> Vec<String> {
        let room = self.room(room);
        lock(&self.channels).members(&room, channel)
    }

    pub fn list_channels(&self, room: Option<&str>) -> Vec<(String, usize)> {
        let room = self.room(room);
        lock(&self.channels).list_channels(&room)
    }

    pub fn set_activity(&self, agent: &str, doing: &str) {
        lock(&self.activity).insert(
            agent.to_owned(),
            Activity {
                doing: doing.to_owned(),
            },
        );
    }

    pub fn unread(&self, agent: &str) -> Result<u64, String> {
        Ok(self.unread_mail(agent)?.len() as u64)
    }

    /// How many envelopes a read of `agent` with this `cursor` and `from` covers, however many:
    /// `inbox` returns at most the history limit of them. Consumes nothing.
    pub fn pending(
        &self,
        agent: &str,
        cursor: Option<u64>,
        from: Option<&str>,
    ) -> Result<usize, String> {
        let envelopes = match cursor {
            Some(seq) => self.inbox.read(agent, seq).map_err(message)?,
            None => self.unread_mail(agent)?,
        };
        Ok(envelopes
            .iter()
            .filter(|envelope| from.is_none_or(|sender| envelope.from == sender))
            .count())
    }

    /// Every envelope no read has taken yet, however many. Consumes nothing.
    pub fn unread_mail(&self, agent: &str) -> Result<Vec<Envelope>, String> {
        let claim = self.claim(agent);
        let cursor = self.inbox.cursor(agent).map_err(message)?.max(claim.cursor);
        self.untaken(agent, &claim, cursor)
    }

    /// Takes `agent`'s mail up to `seq`, so no later read returns it. The position counts at once;
    /// its file is synced on the blocking pool, so this needs a tokio runtime.
    pub fn mark_read(&self, agent: &str, seq: u64) {
        let mut claims = lock(&self.claims);
        let claim = claims.entry(agent.to_owned()).or_default();
        claim.cursor = claim.cursor.max(seq);
        self.save_position(agent, None, seq);
    }

    pub fn newest(&self, agent: &str) -> Result<u64, String> {
        self.inbox.last_seq(agent).map_err(message)
    }

    /// Records one direct hub send for the IRC tab and returns its id. The relay journal writes that
    /// same id, so the tab's merge keeps one row. The ring keeps the newest `history_limit` sends; it
    /// is not a store, and nothing is written to disk.
    pub fn note(
        &self,
        from: &str,
        to: &str,
        body: &str,
        delivered: bool,
        reason: Option<String>,
    ) -> String {
        self.record(None, from, to, body, delivered, reason)
    }

    /// `note`, for a direct send or for one member's delivery of a channel `post`.
    fn record(
        &self,
        post: Option<&Post>,
        from: &str,
        to: &str,
        body: &str,
        delivered: bool,
        reason: Option<String>,
    ) -> String {
        let (id, ts_ms) = post.map_or_else(mint, |post| (post.id.clone(), post.ts_ms));
        let mut ring = lock(&self.traffic);
        ring.push_back(IrcMessage {
            id: id.clone(),
            from: from.to_owned(),
            to: to.to_owned(),
            body: body.to_owned(),
            ts_ms,
            delivered,
            reason,
            channel: post.map(|post| post.channel.clone()),
        });
        let cap = self.config.history_limit.max(1);
        while ring.len() > cap {
            ring.pop_front();
        }
        id
    }

    pub fn recent(&self) -> Vec<IrcMessage> {
        lock(&self.traffic).iter().cloned().collect()
    }

    fn claim(&self, agent: &str) -> Claim {
        lock(&self.claims).get(agent).cloned().unwrap_or_default()
    }

    /// The channel as the IRC feed carries it: the default room is left out.
    pub fn channel(&self, room: Option<&str>, name: &str) -> IrcChannel {
        IrcChannel {
            room: room
                .filter(|room| *room != self.config.default_room)
                .map(str::to_owned),
            name: name.to_owned(),
        }
    }

    fn room(&self, room: Option<&str>) -> String {
        room.unwrap_or(&self.config.default_room).to_owned()
    }

    /// The mark of the placed lane that `from` is, or is under. A parent may be registered on
    /// another hub than its child.
    pub fn placed_owner_of(&self, from: &str) -> Option<PathBuf> {
        let msg_dir = self.dir().parent()?;
        let root = self.root();
        let mut id = from.to_owned();
        while id != root {
            if let Some(owner) = inbox::placed_owner(msg_dir, &id) {
                return Some(owner);
            }
            let row = self.agent(&id).or_else(|| {
                let open: Vec<Arc<Hub>> = hubs().values().cloned().collect();
                open.iter().find_map(|hub| hub.agent(&id))
            });
            id = row?.parent?;
        }
        None
    }

    /// Copies mail a placed lane sent to `root` to its outbox, which the placing machine reads.
    /// `Err` says why that machine will not get it.
    fn carry_to_placer(&self, from: &str, envelope: &Envelope) -> Result<(), String> {
        let Some(owner) = self.placed_owner_of(from) else {
            return Ok(());
        };
        let kept = "the message is only in this machine's root mailbox";
        inbox::append_placed(&owner, envelope)
            .map_err(|error| format!("not sent to the machine that placed this lane, {kept}: {error:#}"))?;
        // Looked at after the append: the end is written before the last read, so a message that
        // read missed finds it here.
        if owner.with_extension("ended").exists() {
            return Err(format!(
                "the machine that placed this lane no longer follows it, so {kept}"
            ));
        }
        Ok(())
    }

    /// The envelopes past `after` that no filtered read has taken.
    fn untaken(&self, agent: &str, claim: &Claim, after: u64) -> Result<Vec<Envelope>, String> {
        let filtered = self.inbox.filtered(agent).map_err(message)?;
        let mut envelopes = self.inbox.read(agent, after).map_err(message)?;
        envelopes.retain(|envelope| {
            filtered
                .get(&envelope.from)
                .max(claim.filtered.get(&envelope.from))
                .is_none_or(|taken| envelope.seq > *taken)
        });
        Ok(envelopes)
    }

    fn deliver(
        &self,
        state: Option<AgentState>,
        from: &str,
        target: &str,
        text: &str,
        reply_to: Option<&str>,
        delivery: Delivery<'_>,
    ) -> Result<Receipt, NotedFailure> {
        let Some(state) = state else {
            let reason = format!("unknown agent: {target}");
            let id = self.record(delivery.post, from, target, text, false, Some(reason.clone()));
            return Err(NotedFailure { id, reason });
        };
        if !state.takes_mail() {
            let reason = Some(PARKED_REASON.to_owned());
            let id = self.record(delivery.post, from, target, text, false, reason);
            return Ok(Receipt {
                id,
                to: target.to_owned(),
                delivered: false,
                reason: Some(PARKED_REASON.to_owned()),
            });
        }
        let appended = self.inbox.append(
            target,
            from,
            text,
            reply_to.map(str::to_owned),
            delivery.urgent,
            delivery.fanout,
        );
        let envelope = match appended {
            Ok(envelope) => envelope,
            Err(error) => {
                let reason = message(error);
                let id = self.record(delivery.post, from, target, text, false, Some(reason.clone()));
                return Err(NotedFailure { id, reason });
            }
        };
        self.arrivals.send_modify(|count| *count += 1);
        if target == self.root()
            && let Err(reason) = self.carry_to_placer(from, &envelope)
        {
            let id = self.record(delivery.post, from, target, text, false, Some(reason.clone()));
            return Ok(Receipt {
                id,
                to: target.to_owned(),
                delivered: false,
                reason: Some(reason),
            });
        }
        let id = self.record(delivery.post, from, target, text, true, None);
        Ok(Receipt {
            id,
            to: target.to_owned(),
            delivered: true,
            reason: None,
        })
    }

    fn deliver_or_fail(
        &self,
        state: Option<AgentState>,
        from: &str,
        target: &str,
        text: &str,
        post: Option<&Post>,
    ) -> Receipt {
        let delivery = Delivery {
            urgent: false,
            fanout: true,
            post,
        };
        self.deliver(state, from, target, text, None, delivery)
            .unwrap_or_else(|failure| Receipt {
                id: failure.id,
                to: target.to_owned(),
                delivered: false,
                reason: Some(failure.reason),
            })
    }
}

/// The daemon's steer of a hub row that mirrors a lane another machine runs.
pub trait PlacedSteer {
    /// Whether `lane` mirrors a lane another machine runs.
    fn placed_remotely(&self, lane: &str) -> bool;
    /// Deliver `text` to `lane` through the daemon's steer route, returning the daemon's refusal.
    fn steer(&self, lane: &str, text: &str) -> Result<(), String>;
}

/// The lane `to` names when `to` resolves to a hub row that mirrors a remotely placed lane.
pub fn placed_mirror_lane<S: PlacedSteer>(hub: &Hub, steer: &S, to: &str) -> Option<String> {
    let id = hub.resolve(to).ok()?;
    let lane = hub.agent(&id)?.lane?;
    steer.placed_remotely(&lane).then_some(lane)
}

/// One send for both the `hub` tool and `frank msg`: a root's plain send to a locally resolved
/// mirror of a remotely placed lane is steered on the machine that runs it; a refusal for a lane
/// that has ended (or has not yet started) is a `failed` receipt, not an error. Every other send
/// takes the local hub's mail off the loop.
pub async fn send_or_steer<S: PlacedSteer>(
    hub: Arc<Hub>,
    steer: &S,
    from: &str,
    to: &str,
    text: &str,
    reply_to: Option<&str>,
    urgent: bool,
) -> Result<Vec<Receipt>, String> {
    if from == hub.root()
        && !urgent
        && let Some(lane) = placed_mirror_lane(&hub, steer, to)
    {
        let (delivered, reason) = match steer.steer(&lane, text) {
            Ok(()) => (true, None),
            Err(reason) => (false, Some(reason)),
        };
        let id = hub.note(from, &lane, text, delivered, reason.clone());
        return Ok(vec![Receipt {
            id,
            to: lane,
            delivered,
            reason,
        }]);
    }
    let (from, to, text, reply_to) = (
        from.to_owned(),
        to.to_owned(),
        text.to_owned(),
        reply_to.map(str::to_owned),
    );
    tokio::task::spawn_blocking(move || hub.send(&from, &to, &text, reply_to.as_deref(), urgent))
        .await
        .map_err(|error| format!("hub send did not finish: {error}"))?
}

struct NotedFailure {
    id: String,
    reason: String,
}

/// A new send's id and time. The sequence is process-wide: two hubs in this process cannot mint the
/// same id.
fn mint() -> (String, u64) {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let ts_ms = frank_types::now_ms();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    (format!("irc-{ts_ms}-n{seq}"), ts_ms)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn message(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// The `<mail-pointers>` block for `envelopes`, in seq order. Rows that do not fit in `max_bytes`
/// are counted in one `<mail-pointer-more>` row; the first row is always rendered. `last_seq` is the
/// last envelope, so a caller never points at the same mail twice.
pub fn pointer_block(
    envelopes: &[Envelope],
    excerpt_chars: usize,
    max_bytes: usize,
) -> Option<PointerBlock> {
    let last = envelopes.last()?;
    let mut rows: Vec<String> = Vec::new();
    let mut row_bytes = 0usize;
    for (index, envelope) in envelopes.iter().enumerate() {
        let row = pointer_row(envelope, excerpt_chars, max_bytes);
        let next_bytes = row_bytes + row.len();
        let more = envelopes.len() - (index + 1);
        if index > 0 && rendered_len(next_bytes, index + 1, more) > max_bytes {
            break;
        }
        row_bytes = next_bytes;
        rows.push(row);
    }
    let more = envelopes.len() - rows.len();
    Some(PointerBlock {
        text: render_block(&rows, more),
        last_seq: last.seq,
        count: envelopes.len(),
    })
}

/// One `<mail-pointer>` row. A body no longer than `whole_max_bytes` is shown whole, so a short
/// message needs no `hub inbox` turn; a longer one is cut to `excerpt_chars` and stays a pointer.
fn pointer_row(envelope: &Envelope, excerpt_chars: usize, whole_max_bytes: usize) -> String {
    let read = if envelope.from.starts_with("lane-") {
        format!("frank lane show {} --report", envelope.from)
    } else {
        "hub inbox".to_owned()
    };
    let shown = if envelope.body.len() <= whole_max_bytes {
        usize::MAX
    } else {
        excerpt_chars
    };
    format!(
        "<mail-pointer from=\"{}\" seq=\"{}\" bytes=\"{}\" read=\"{read}\">{}</mail-pointer>",
        envelope.from,
        envelope.seq,
        envelope.body.len(),
        excerpt(&envelope.body, shown),
    )
}

/// Byte length of `render_block` for `nrows` rows whose contents sum to `row_bytes`, plus a
/// more-row when `more` is non-zero. Kept in step with `render_block` so the fit check does not
/// rebuild the block once per row.
fn rendered_len(row_bytes: usize, nrows: usize, more: usize) -> usize {
    let mut inner = row_bytes;
    if nrows > 0 {
        inner += nrows - 1;
    }
    if more > 0 {
        if nrows > 0 {
            inner += 1;
        }
        inner += format!("<mail-pointer-more count=\"{more}\" read=\"hub inbox\"/>").len();
    }
    "<mail-pointers>\n".len() + inner + "\n</mail-pointers>".len()
}

fn render_block(rows: &[String], more: usize) -> String {
    let mut lines = rows.to_vec();
    if more > 0 {
        lines.push(format!(
            "<mail-pointer-more count=\"{more}\" read=\"hub inbox\"/>"
        ));
    }
    format!("<mail-pointers>\n{}\n</mail-pointers>", lines.join("\n"))
}

fn check_live_agent(broker: &Broker, id: &str) -> Result<(), String> {
    match broker.get(id) {
        None => Err(format!("unknown agent: {id}")),
        Some(row) if row.state == AgentState::Parked => Err(format!("agent has finished: {id}")),
        Some(_) => Ok(()),
    }
}

static SHARED: OnceLock<Arc<Hub>> = OnceLock::new();

/// Every open hub in this process, keyed by its directory. One directory is one `Hub`, so every
/// opener of it reads and writes the same inboxes and presence.
static HUBS: OnceLock<Mutex<HashMap<PathBuf, Arc<Hub>>>> = OnceLock::new();

fn hubs() -> MutexGuard<'static, HashMap<PathBuf, Arc<Hub>>> {
    lock(HUBS.get_or_init(|| Mutex::new(HashMap::new())))
}

/// The hub for `config.dir`: the one already open there, else a new one registered for it.
pub fn hub_for_dir(config: HubConfig) -> Result<Arc<Hub>> {
    let mut hubs = hubs();
    if let Some(hub) = hubs.get(&config.dir) {
        return Ok(Arc::clone(hub));
    }
    let hub = Hub::open(config)?;
    hubs.insert(hub.dir().to_path_buf(), Arc::clone(&hub));
    Ok(hub)
}

/// Installs the process-wide hub. The first install wins; later calls are ignored.
pub fn install_shared(hub: Arc<Hub>) {
    if SHARED.set(Arc::clone(&hub)).is_ok() {
        hubs().insert(hub.dir().to_path_buf(), hub);
    }
}

pub fn shared() -> Option<Arc<Hub>> {
    SHARED.get().cloned()
}

/// The hub as one agent's tools see it: the shared hub and the id the agent answers to. A build
/// with no shared hub mounts nothing, so the `hub` tool is never offered.
#[derive(Clone)]
pub struct Mount {
    pub hub: Arc<Hub>,
    pub agent: String,
}
