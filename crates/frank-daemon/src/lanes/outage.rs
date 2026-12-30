//! A provider outage: a provider whose credit ran out pauses its lanes until a probe sees the
//! credit return, instead of letting auto-revive spawn each one into the same dead provider.
//! A provider the host cannot reach is an outage too: a lane whose model call ran out of retries
//! on a dropped network keeps running and waits in it (`LaneWait`) for the same probe, so the call
//! goes on when the network is back instead of failing the lane.
//! The state is in memory on purpose: a daemon restart settles its running lanes itself, and
//! a paused row stays revivable by hand across the restart.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use frank_agent::stream::OutageWait;
use frank_types::ThinkingLevel;
use frank_tools_lanes::msg::Hub;
use tokio::sync::oneshot;

/// The provider a model selector runs on: its `provider/` prefix, else the whole selector when
/// it names no provider part.
pub fn provider_of_model(model: &str) -> &str {
    model
        .split_once('/')
        .map_or(model, |(provider, _)| provider)
}

/// One lane a provider outage paused: its id and the task text a row with no transcript
/// revives from.
pub struct Pause {
    pub lane: String,
    pub task: Option<String>,
    /// The model the revive runs on, when a fallback or a move chose one; else the lane's own row model.
    pub model: Option<String>,
    /// The checkout base a pinned spawn froze at admission; the revive respawns pinned to it.
    pub pin: Option<String>,
    /// The thinking level the spawn requested, preserved for a lane parked at admission before
    /// it ran; `None` for a running lane's pause, whose row carries its own level. The string
    /// `thinking` here is the `ThinkingLevel` the revive's `LaneSpawn` carries.
    pub thinking: Option<ThinkingLevel>,
    /// Whether `task` is already a rendered brief. A lane parked at admission stores its raw
    /// goal with `verbatim: false`, so the revive's spawn renders it through `render_brief`
    /// exactly once; a running lane's pause is already rendered and stores `verbatim: true`,
    /// so the revive never re-renders it.
    pub verbatim: bool,
    /// The session file a parked admission's spawn would have resumed, captured at admission;
    /// `None` for a running lane's pause, whose row carries its transcript.
    pub transcript: Option<PathBuf>,
}

/// Who the outage's chat notice goes to: the hub, agent and owner of the first lane that
/// paused under it.
pub struct Notice {
    pub hub: Arc<Hub>,
    pub agent: String,
    pub owner: String,
}

/// One provider outage: the lanes it paused and the probe that watches for credit's return.
pub struct Outage {
    /// The model selector one probe request runs on: the first paused lane's row model.
    pub model: String,
    /// The paused lanes, in the order they paused.
    pub paused: Vec<Pause>,
    /// When the first lane paused under this outage: the clock a capacity hold runs against.
    pub since: Instant,
    /// Every lane under it failed on a capacity error, so
    /// `lanes.providerHoldSecs` ends the hold. A credit failure clears it: a credit outage is never capped.
    pub capacity: bool,
    /// When the next probe request may run.
    pub next_probe: Instant,
    /// A probe request is in flight.
    pub probing: bool,
    /// The chat notice this outage sends when it takes a provider down and when it recovers.
    pub notice: Option<Notice>,
    /// The lanes whose model call waits in place for a probe to answer, one sender each. An answering
    /// probe sends to every one; a lane that stopped waiting dropped its receiver.
    pub waiting: Vec<oneshot::Sender<()>>,
    /// The probe interval a waiting lane asked for (`retry.outageProbeMs`), the shortest of them.
    pub every: Option<Duration>,
    /// The rotation offset the next due probe starts its account at. Each due probe takes it and moves
    /// it on by one, so the probes of an outage try the provider's accounts in turn.
    pub probe_account: usize,
}

impl Outage {
    /// How long after a failed probe the next one runs: the waiting lanes' interval, or the shorter of it and
    /// `interval` while paused lanes wait on this outage too.
    fn probe_interval(&self, interval: Duration) -> Duration {
        match self.every {
            Some(every) if self.paused.is_empty() => every,
            Some(every) => every.min(interval),
            None => interval,
        }
    }
}

/// What an answering probe ends: the lanes the outage paused, for a batch revive with the notice the
/// outage carried, and how many lanes were waiting in place, each of which goes on by itself.
pub struct Answered {
    pub paused: Vec<Pause>,
    pub notice: Option<Notice>,
    pub resumed: usize,
}

/// The providers that are down right now, keyed by the provider name.
#[derive(Default)]
pub struct Outages {
    down: RefCell<BTreeMap<String, Outage>>,
    /// Lanes a recovered provider left paused while `lanes.autoRevive` is off, in the order they
    /// paused. Held in memory only: a daemon restart drops them.
    pub(crate) queued: RefCell<Vec<Pause>>,
    /// The lanes the last revive batch revived, so the next batch waits until they settle.
    pub(crate) last_batch: RefCell<Vec<String>>,
    /// When a refused revive last put its lanes back: no batch runs before this instant, so a
    /// refusal that persists is retried every `lanes.reviveRetryMs`, not on every tick.
    pub(crate) retry_at: Cell<Option<Instant>>,
    /// How many revive batches have run, for the log line each batch writes.
    pub(crate) batches: Cell<u64>,
    /// Woken when the last revive batch in admission ends, so a recovery waiting its turn runs.
    ended: tokio::sync::Notify,
    /// Lanes a probe or a queued batch has taken out of `down` or `queued` for a revive, until the revive admits
    /// them, refuses them back to the queue, or they are cancelled. The idle exit reads them with the queue, so a
    /// daemon with a paused lane mid-handover stays up.
    handing_over: RefCell<Vec<String>>,
    /// The session file of each refused lane whose review rework waits to start (lane -> transcript),
    /// so a cancel of the lane spends its round.
    rework_markers: RefCell<BTreeMap<String, PathBuf>>,
    /// The disk-floor hold line was logged and the floor has not cleared since.
    pub(crate) held_logged: Cell<bool>,
    /// The zero-restart-cap hold line was logged and the cap has not been raised since.
    pub(crate) cap_logged: Cell<bool>,
    /// The revive batches in admission: a queued batch waits while any runs, so two never admit at once.
    reviving: Cell<u32>,
}

impl Outages {
    /// A revive batch starts its admission. `end_batch` marks it done once its lanes are admitted.
    pub fn begin_batch(&self) {
        self.reviving.set(self.reviving.get() + 1);
    }

    pub fn end_batch(&self) {
        self.reviving.set(self.reviving.get() - 1);
        if !self.batch_running() {
            self.ended.notify_waiters();
        }
    }

    /// Whether a revive batch is still in admission.
    pub fn batch_running(&self) -> bool {
        self.reviving.get() > 0
    }

    /// Waits until no revive batch is in admission. A recovery calls it before its own batch, so two batches
    /// never admit at once.
    pub async fn batch_idle(&self) {
        loop {
            // Registered before the check, so a batch that ends between the check and the wait is not missed.
            let ended = self.ended.notified();
            if !self.batch_running() {
                return;
            }
            ended.await;
        }
    }

    /// Appends lanes a recovered provider left paused, to revive in batches later.
    pub fn queue(&self, paused: Vec<Pause>) {
        self.release_handover(&paused);
        self.queued.borrow_mut().extend(paused);
    }

    /// Puts refused lanes back at the front of the queue, in their order.
    pub(crate) fn put_back(&self, lanes: Vec<Pause>) {
        self.release_handover(&lanes);
        self.queued.borrow_mut().splice(0..0, lanes);
    }

    /// Takes these lanes out of the hand-over set: they are queued again, or they are no longer waiting for a revive.
    fn release_handover(&self, lanes: &[Pause]) {
        self.handing_over
            .borrow_mut()
            .retain(|held| !lanes.iter().any(|pause| pause.lane == *held));
    }

    /// A lane's revive admitted it, refused it back to the queue, or dropped it: it is no longer in hand-over.
    pub(crate) fn end_handover(&self, lane: &str) {
        self.handing_over.borrow_mut().retain(|held| held != lane);
        self.rework_markers.borrow_mut().remove(lane);
    }

    /// A refused lane's rework is in hand-over: a cancel before it starts marks its round started.
    pub(crate) fn register_rework(&self, lane: &str, transcript: PathBuf) {
        self.rework_markers.borrow_mut().insert(lane.to_owned(), transcript);
    }

    /// How many lanes wait in the queue.
    pub fn queued_len(&self) -> usize {
        self.queued.borrow().len()
    }

    /// Removes and returns the first `n` queued lanes, in the order they paused. They are in hand-over until
    /// their revive ends.
    pub fn take_queued(&self, n: usize) -> Vec<Pause> {
        let taken: Vec<Pause> = {
            let mut queued = self.queued.borrow_mut();
            let n = n.min(queued.len());
            queued.drain(..n).collect()
        };
        self.handing_over
            .borrow_mut()
            .extend(taken.iter().map(|pause| pause.lane.clone()));
        taken
    }

    /// The lanes an outage paused under a provider that is down, the lanes queued for a revive, and the lanes
    /// in hand-over to a revive: what an automatic revive continues, so the pool counts them as holding their
    /// slot, and the idle exit waits for them.
    pub fn parked_ids(&self) -> Vec<String> {
        let down = self.down.borrow();
        let queued = self.queued.borrow();
        let handing = self.handing_over.borrow();
        down.values()
            .flat_map(|outage| outage.paused.iter())
            .chain(queued.iter())
            .map(|pause| pause.lane.clone())
            .chain(handing.iter().cloned())
            .collect()
    }

    /// Whether any provider is down right now, with lanes paused under it.
    pub fn any_down(&self) -> bool {
        self.down
            .borrow()
            .values()
            .any(|outage| !outage.paused.is_empty())
    }

    /// Records the lanes the batch just revived.
    pub fn set_last_batch(&self, lanes: Vec<String>) {
        *self.last_batch.borrow_mut() = lanes;
    }

    /// The lanes the last revive batch revived.
    pub fn last_batch(&self) -> Vec<String> {
        self.last_batch.borrow().clone()
    }

    /// Whether `provider` is down with lanes paused under it: a lane that fails on it pauses too. A
    /// provider that only lanes waiting in place hold is not down: it pauses nothing, refuses no spawn and
    /// holds back no revive, and a lane that failed on it ran out of its wait.
    pub fn is_down(&self, provider: &str) -> bool {
        self.down
            .borrow()
            .get(provider)
            .is_some_and(|outage| !outage.paused.is_empty())
    }

    /// Whether a lane's model call waits in place for `provider` to answer a probe.
    pub(crate) fn holds_calls(&self, provider: &str) -> bool {
        self.down
            .borrow()
            .get(provider)
            .is_some_and(|outage| outage.waiting.iter().any(|lane| !lane.is_closed()))
    }

    /// The providers that are down, in name order: those `is_down` is true for.
    pub fn down(&self) -> Vec<String> {
        self.down
            .borrow()
            .iter()
            .filter(|(_, outage)| !outage.paused.is_empty())
            .map(|(provider, _)| provider.clone())
            .collect()
    }

    /// The provider a spawn on `chain` must be refused for: its first row runs on a provider that
    /// is down, and no row of the chain is on an up provider to run instead. A chain with a row on
    /// an up provider is not refused.
    pub fn spawn_refusal(&self, chain: &[String]) -> Option<String> {
        let first = chain.first()?;
        let provider = provider_of_model(first);
        (self.is_down(provider)
            && chain.iter().all(|model| self.is_down(provider_of_model(model))))
        .then(|| provider.to_owned())
    }

    /// Marks the provider of `model` down and pauses `lane` under it. `capacity` is true for a capacity hold;
    /// a credit failure passes false, and that makes the outage uncapped even when it joins a
    /// capacity hold. Returns whether this call took the provider down, so the caller logs and
    /// notices once per outage, not once per pause. An outage that only waiting lanes held becomes
    /// this one: it takes the kind and the clock of the first pause.
    pub fn mark_down(
        &self,
        model: &str,
        lane: &str,
        task: Option<String>,
        notice: Option<Notice>,
        now: Instant,
        capacity: bool,
    ) -> bool {
        let provider = provider_of_model(model);
        let mut down = self.down.borrow_mut();
        let outage = down.entry(provider.to_owned()).or_insert(Outage {
            model: model.to_owned(),
            paused: Vec::new(),
            since: now,
            capacity,
            next_probe: now,
            probing: false,
            notice: None,
            waiting: Vec::new(),
            every: None,
            probe_account: 0,
        });
        let newly = outage.paused.is_empty();
        if newly {
            outage.since = now;
            outage.capacity = capacity;
            outage.notice = notice;
        } else {
            outage.capacity = outage.capacity && capacity;
        }
        if !outage.paused.iter().any(|pause| pause.lane == lane) {
            outage.paused.push(Pause {
                lane: lane.to_owned(),
                task,
                model: None, pin: None,
                // A running lane's pause: its brief was rendered at admission and its row
                // carries its thinking level and transcript, so the revive runs verbatim.
                thinking: None, verbatim: true, transcript: None,
            });
        }
        newly
    }

    /// Registers one lane's model call that waits in place for the provider of `model` to answer a probe, and
    /// marks the provider down when no outage holds it yet. Probes run every `every` while it waits. Returns the
    /// receiver an answering probe sends to, and whether this call took the provider down, so the caller logs
    /// once per outage. The outage is never capped: a lane that waits has its own limit (`retry.outageWaitSecs`).
    pub fn wait(
        &self,
        model: &str,
        every: Duration,
        now: Instant,
    ) -> (oneshot::Receiver<()>, bool) {
        let provider = provider_of_model(model);
        let mut down = self.down.borrow_mut();
        let newly = !down.contains_key(provider);
        let outage = down.entry(provider.to_owned()).or_insert(Outage {
            model: model.to_owned(),
            paused: Vec::new(),
            since: now,
            capacity: false,
            next_probe: now,
            probing: false,
            notice: None,
            waiting: Vec::new(),
            every: None,
            probe_account: 0,
        });
        outage.every = Some(outage.every.map_or(every, |held| held.min(every)));
        outage.next_probe = outage.next_probe.min(now + every);
        let (sender, receiver) = oneshot::channel();
        outage.waiting.push(sender);
        (receiver, newly)
    }

    /// Takes `lane` out of every outage hold and the revive queue, so no revive of it fires. Returns
    /// whether it was held: a cancel of a held lane ends it here, and the lane's own state is left
    /// as it settled.
    pub fn forget(&self, lane: &str) -> bool {
        let mut held = false;
        // Written now, so a daemon that stops right after the cancel does not continue the rework.
        if let Some(transcript) = self.rework_markers.borrow_mut().remove(lane) {
            frank_tools_lanes::tools::task::land::mark_rework_started(&transcript);
        }
        {
            let mut handing = self.handing_over.borrow_mut();
            let before = handing.len();
            handing.retain(|held_lane| held_lane != lane);
            held |= handing.len() != before;
        }
        {
            let mut queued = self.queued.borrow_mut();
            let before = queued.len();
            queued.retain(|pause| pause.lane != lane);
            held |= queued.len() != before;
        }
        for outage in self.down.borrow_mut().values_mut() {
            let before = outage.paused.len();
            outage.paused.retain(|pause| pause.lane != lane);
            held |= outage.paused.len() != before;
        }
        held
    }

    /// Puts a paused or queued lane on `model`, at `thinking` when one is named. Returns its pause, in
    /// hand-over, for the caller to revive now. `None` when the lane waits on the provider of `model` already, so
    /// that provider's probe revives it, or when a revive has taken it.
    pub(crate) fn move_paused(
        &self,
        lane: &str,
        model: &str,
        thinking: Option<ThinkingLevel>,
    ) -> Option<Pause> {
        let mut down = self.down.borrow_mut();
        let mut queued = self.queued.borrow_mut();
        let (waits, held) = down
            .iter_mut()
            .map(|(provider, outage)| {
                (provider.as_str() == provider_of_model(model), &mut outage.paused)
            })
            .chain(std::iter::once((false, &mut *queued)))
            .find(|(_, held)| held.iter().any(|pause| pause.lane == lane))?;
        let at = held.iter().position(|pause| pause.lane == lane)?;
        held[at].model = Some(model.to_owned());
        held[at].thinking = thinking.or(held[at].thinking);
        if waits {
            return None;
        }
        self.handing_over.borrow_mut().push(lane.to_owned());
        Some(held.remove(at))
    }

    /// Pauses `lane` under an outage that is already marked down. Returns whether the lane is
    /// paused once this runs, so a caller parking a lane refused on a down provider knows
    /// whether the probe will revive it. `thinking`, `verbatim` and `transcript` carry the
    /// admission intent a parked spawn must revive with (see [`Pause`]); a running lane's
    /// pause passes `None`, `true`, `None`.
    pub fn pause(
        &self,
        provider: &str,
        lane: &str,
        task: Option<String>,
        pin: Option<String>,
        thinking: Option<ThinkingLevel>,
        verbatim: bool,
        transcript: Option<PathBuf>,
    ) -> bool {
        let down = &mut self.down.borrow_mut();
        let Some(outage) = down.get_mut(provider) else {
            return false;
        };
        if !outage.paused.iter().any(|pause| pause.lane == lane) {
            outage.paused.push(Pause {
                lane: lane.to_owned(),
                task,
                model: None, pin,
                thinking, verbatim, transcript,
            });
        }
        true
    }

    /// Takes the capacity hold on `provider` down once it has run `hold`, returning the lanes it
    /// paused. A credit outage, or a hold still inside `hold`, is left as it is.
    pub fn give_up(
        &self,
        provider: &str,
        now: Instant,
        hold: std::time::Duration,
    ) -> Option<Vec<Pause>> {
        let mut down = self.down.borrow_mut();
        let outage = down.get(provider)?;
        if !outage.capacity || now.duration_since(outage.since) < hold {
            return None;
        }
        down.remove(provider).map(|outage| outage.paused)
    }

    /// The due probe requests, one per downed provider, marked in flight so the next tick
    /// takes no second probe for the same provider. Each is `(provider, model selector, account
    /// offset)`; the offset advances by one for the next due probe of that provider.
    pub fn take_due(&self, now: Instant) -> Vec<(String, String, usize)> {
        let mut down = self.down.borrow_mut();
        // An outage that only waiting lanes held ends with the last of them: nothing is left to probe for.
        down.retain(|_, outage| {
            outage.waiting.retain(|lane| !lane.is_closed());
            if outage.waiting.is_empty() {
                // The interval was theirs: paused lanes left alone probe on the cooldown again.
                outage.every = None;
            }
            !(outage.paused.is_empty() && outage.waiting.is_empty())
        });
        let mut due = Vec::new();
        for (provider, outage) in down.iter_mut() {
            if !outage.probing && outage.next_probe <= now {
                outage.probing = true;
                due.push((provider.clone(), outage.model.clone(), outage.probe_account));
                outage.probe_account += 1;
            }
        }
        due
    }

    /// Records a probe result for `provider`. On a probe that failed again, the next probe is
    /// due after `interval`, or after the shorter wait its waiting lanes asked for. On a probe that
    /// answered, the outage ends: every lane waiting in place is told to go on, and the paused lanes
    /// come back for one batch revive, with the notice the outage carried. A capacity hold's next
    /// probe is due by its deadline, `since` plus `hold`, since `give_up` runs only on a due probe.
    pub fn probe_done(
        &self,
        provider: &str,
        ok: bool,
        interval: Duration,
        hold: Duration,
    ) -> Answered {
        let mut down = self.down.borrow_mut();
        let Some(mut outage) = down.remove(provider) else {
            return Answered {
                paused: Vec::new(),
                notice: None,
                resumed: 0,
            };
        };
        if ok {
            let resumed = outage.waiting.len();
            for lane in outage.waiting.drain(..) {
                // A lane that stopped waiting has no receiver left; its wait ended on its own.
                let _ = lane.send(());
            }
            self.handing_over
                .borrow_mut()
                .extend(outage.paused.iter().map(|pause| pause.lane.clone()));
            Answered {
                paused: outage.paused,
                notice: outage.notice,
                resumed,
            }
        } else {
            let now = Instant::now();
            let mut wait = outage.probe_interval(interval);
            if outage.capacity {
                wait = wait.min(hold.saturating_sub(now.duration_since(outage.since)));
            }
            let next_probe = now + wait;
            down.insert(
                provider.to_owned(),
                Outage {
                    probing: false,
                    next_probe,
                    ..outage
                },
            );
            Answered {
                paused: Vec::new(),
                notice: None,
                resumed: 0,
            }
        }
    }
}

/// One lane's way into the outage: the wait its chat calls once a model call has run out of retries on a
/// dropped network. It marks the provider down, so the daemon's next due probe tests it, and resolves
/// when a probe answers.
pub struct LaneWait {
    outages: Rc<Outages>,
    every: Duration,
}

impl LaneWait {
    /// A wait on `outages` whose provider is probed every `every`.
    pub fn new(outages: Rc<Outages>, every: Duration) -> Self {
        Self { outages, every }
    }
}

impl OutageWait for LaneWait {
    fn until_answered<'a>(&'a self, model: &'a str) -> Pin<Box<dyn Future<Output = ()> + 'a>> {
        let (answered, newly) = self.outages.wait(model, self.every, Instant::now());
        if newly {
            eprintln!(
                "frank-daemon: provider {} is unreachable: lanes wait for it, one probe every {} ms",
                provider_of_model(model),
                self.every.as_millis()
            );
        }
        // A closed channel means the outage ended without an answer (a capacity hold gave up on it): go on too.
        Box::pin(async move {
            let _ = answered.await;
        })
    }
}

