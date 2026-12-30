//! Settling a child from its lane's report, and reading a child back after a restart.
//!
//! A chat's child registry lives in memory, so a chat rebuilt on its session file, which is what a
//! daemon handover does to every running lane, holds none of the children it spawned. The children
//! themselves outlive it: each one's lane stays known to the daemon, on the roster or in the archive, and resumes with the daemon,
//! and the children ledger beside the session file names which lane each child ran on. `resolve`
//! brings a child back by its id or lane from those two, so a `task wait` or an `agent://` read
//! after the restart finds it as it would have before.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use frank_archive::child_ledger::ChildEntry;
use frank_types::{Message, Usage, UserContent};

use crate::msg::Hub;
use crate::spawn_host::SpawnSource;
use frank_session::session::store::{Kind, Role, user_message_text};
use frank_session::session::{SessionEntry, SessionManager};
use frank_lanes::children::{
    ChildHandle, ChildId, ChildRegistry, ChildResult, ChildStatus, LaneProgress, LaneSpawner, Phase,
};

use super::Subagents;
use super::agents;
use super::cancel::{self, Followed};
use super::card::Delivery;
use super::child::{failed, protocol_word};
use super::result;
use super::spawn::park;
use frank_settings::addr::AddrSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::task::TaskSettings;

/// Each child the journal showed delivered, per ledger directory: a child id with no delivered
/// line in the ledger, and the run count (`starts`) the journal showed its result delivered for.
/// A run that starts later changes the count, so that child is read from the journal again.
static SHOWN_DELIVERED: LazyLock<Mutex<HashMap<PathBuf, HashMap<String, usize>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remembers each of `unledgered` (see `unledgered_of`) that `owed` leaves out: the journal shows
/// its latest run delivered, so `is_shown` keeps the next readopts from reading the journal for
/// it. Writes nothing to the ledger.
fn record_shown(dir: &Path, unledgered: Vec<(String, usize)>, owed: &[ChildEntry]) {
    let owed_ids: HashSet<&str> = owed.iter().map(|entry| entry.id.as_str()).collect();
    let mut shown = SHOWN_DELIVERED.lock().unwrap_or_else(PoisonError::into_inner);
    for (id, starts) in unledgered {
        if !owed_ids.contains(id.as_str()) {
            shown.entry(dir.to_path_buf()).or_default().insert(id, starts);
        }
    }
}

/// The id and run count of each entry of `ledger` with no delivered line: the entries
/// `record_shown` may remember. Taken before `undelivered` or `filter_undelivered` consumes the
/// ledger.
fn unledgered_of(ledger: &[ChildEntry]) -> Vec<(String, usize)> {
    ledger
        .iter()
        .filter(|entry| !entry.ledgered)
        .map(|entry| (entry.id.clone(), entry.starts))
        .collect()
}

/// Whether `entry` has no delivered line and the journal showed its latest run delivered, as
/// `record_shown` remembered it. A child whose run count moved on is not shown. Does not allocate.
fn is_shown(dir: &Path, entry: &ChildEntry) -> bool {
    if entry.ledgered {
        return false;
    }
    let shown = SHOWN_DELIVERED.lock().unwrap_or_else(PoisonError::into_inner);
    let starts = shown.get(dir).and_then(|ids| ids.get(entry.id.as_str()));
    starts == Some(&entry.starts)
}

/// The ids a rebuilt chat must not give out again: every child in the ledger in `dir`. The daemon
/// answers a launch under an id it has a lane for with that lane.
pub(super) fn spent_ids(dir: &Path) -> impl Iterator<Item = String> {
    frank_archive::child_ledger::ids(dir).into_iter()
}

/// One child's run on a lane, as far as its settle needs to know.
pub(super) struct Ending {
    pub child: ChildId,
    pub lane: String,
    pub seat: String,
    /// What the child was asked; empty for a child read back after a restart, which lost it.
    pub task: String,
    /// The child's session file when its lane reports none.
    pub transcript: Option<PathBuf>,
    /// When the run began, in epoch milliseconds, which `duration_ms` counts from.
    pub began_ms: u64,
    /// When the ledger says the run ended. `None` for a run ending now, which also lands the
    /// child's branch when `task.autoLand` is on and writes its end line to the ledger. The chat
    /// that saw the run end before the restart did both already.
    pub ended_ms: Option<u64>,
}

/// What settling a lane child needs from its session, taken when the lane is followed so the task
/// that follows it owns it.
pub(super) struct Settling {
    children: Arc<ChildRegistry>,
    journal: Option<Rc<RefCell<SessionManager>>>,
    dir: Option<PathBuf>,
    history: usize,
    auto_land: bool,
    /// The reviewer seat, whose completed children get their VERDICT line whether or not steering is on.
    review_seat: String,
    /// Whether task.reviewVerdictSteer is on; the verdict guard applies to a reviewer child only then.
    review_steer: bool,
    land_timeout: Duration,
    /// The lane this chat runs as (`lane-NNNNN`), `None` from the root chat: a lane's chat holds a
    /// hub mount and a board naming the lane, the root's holds no mount and a board naming its
    /// session.
    parent: Option<String>,
    /// Whether a child's READY claim is `Final`: this chat does not hand its gate off (`Delegate`).
    final_claim: bool,
    hub: Option<Arc<Hub>>,
    source: Arc<dyn SpawnSource>,
}

impl Settling {
    /// Settles `ending.child` from how following its lane ended: its result reaches the registry,
    /// its calls the parent's journal, its end the ledger, and its agent is parked on `hub`.
    pub(super) async fn finish(self, ending: Ending, followed: Followed) {
        let Ending {
            child,
            lane,
            seat,
            task,
            transcript,
            began_ms,
            ended_ms,
        } = ending;
        let reviewer = self.review_seat == seat;
        let ((mut finished, verdict), report) = match followed {
            Followed::Report(boxed) => match *boxed {
                Ok(report) => (result::shape(&report, reviewer), Some(report)),
                Err(error) => ((failed(error), None), None),
            },
            Followed::Cancelled(error) => {
                (((ChildStatus::Cancelled, String::new(), error), None), None)
            }
        };
        // The verdict guard run_child applies to a task it ran: a reviewer that completed with no
        // verdict from its own record settles failed here too, when steering is on. No steer runs on
        // this path (result::Steer::NoSteerPath).
        finished = result::verdict_guard(
            finished,
            reviewer && self.review_steer,
            result::Steer::NoSteerPath,
            &verdict,
        );
        if self.auto_land && ended_ms.is_none() {
            let host = self.source.current();
            let write = report.as_ref().is_some_and(|report| report.write);
            host.land_lane(
                &mut finished.1,
                &task,
                self.land_timeout,
                &lane,
                self.parent.as_deref(),
                write,
                self.final_claim,
            )
            .await;
        }
        let (status, output, error) = finished;
        let model = report
            .as_ref()
            .and_then(|report| report.model.clone())
            .unwrap_or_default();
        // A run the ledger shows ended appended its calls to the journal before it wrote that end.
        if let (Some(journal), Some(report), None) = (&self.journal, &report, ended_ms) {
            let root = journal.borrow().header().id.clone();
            for mut call in report.calls.iter().cloned() {
                call.lane = Some(match call.lane.take() {
                    Some(below) => format!("{root}#{child}.{below}"),
                    None => format!("{root}#{child}"),
                });
                if journal.borrow_mut().append_call(&call).is_err() {
                    break;
                }
            }
        }
        self.children.bind(&child, &seat, &model);
        self.children.record_exchange(
            &child,
            &task,
            report.as_ref().and_then(|report| report.output.as_deref()),
            &model,
            self.history,
        );
        let result = ChildResult {
            index: 0,
            id: child.clone(),
            name: None,
            agent: seat.clone(),
            task,
            model: model.clone(),
            status,
            output,
            data: report.as_ref().and_then(|report| report.data.clone()),
            error,
            duration_ms: ended_ms
                .unwrap_or_else(agents::now_ms)
                .saturating_sub(began_ms),
            turns: report
                .as_ref()
                .and_then(|report| report.turns)
                .map_or(0, |turns| u32::try_from(turns).unwrap_or(u32::MAX)),
            tool_count: report
                .as_ref()
                .and_then(|report| report.tools)
                .map_or(0, |tools| u32::try_from(tools).unwrap_or(u32::MAX)),
            usage: Usage {
                total_tokens: report.as_ref().and_then(|report| report.tokens),
                ..Usage::default()
            },
            transcript: report
                .as_ref()
                .and_then(|report| report.transcript.clone())
                .or(transcript),
            lane: Some(lane),
            action: None,
            tokens: None,
            brief: None,
        };
        let mut note = Vec::new();
        if let (Some(dir), None) = (&self.dir, ended_ms) {
            let record = frank_archive::child_ledger::Record::End {
                id: child.as_str().to_owned(),
                seat,
                status: protocol_word(status).to_owned(),
                model,
                transcript: result.transcript.as_deref().and_then(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                }),
                error: result.error.clone(),
                at: agents::now_ms(),
            };
            if let Err(error) = agents::append(dir, &record) {
                note.push(format!("children ledger: {error:#}"));
            }
        }
        let host = self.source.current();
        host.print_warnings(&note);
        self.children.settle(&child, result);
        if let Some(hub) = &self.hub {
            park(hub, &child);
        }
    }
}

/// A ledger child reopened under its owner, with what following its lane needs to settle it.
struct Adoption {
    handle: ChildHandle,
    spawner: Rc<dyn LaneSpawner>,
    lane: String,
    known: Option<LaneProgress>,
    ending: Ending,
    settling: Settling,
}

impl Adoption {
    /// Whether the lane already ended, so following it returns promptly.
    fn has_ended(&self) -> bool {
        self.known.as_ref().map_or_else(
            || {
                self.spawner
                    .progress(&self.lane)
                    .is_some_and(|p| p.state.is_settled())
            },
            |p| p.state.is_settled(),
        )
    }

    /// Follows the lane to its report and settles the child from it. The follow claims nothing, so
    /// the result stays queued for the wake loop.
    async fn settle(self) {
        let session = self
            .settling
            .journal
            .as_ref()
            .map(|journal| journal.borrow().header().id.clone());
        let followed = cancel::follow(
            self.spawner.as_ref(),
            &self.lane,
            session.as_deref(),
            &self.handle.cancel,
        )
        .await;
        self.settling.finish(self.ending, followed).await;
    }
}

impl Subagents {
    /// What settling a child of this session needs; `hub` is the hub the child's agent is parked
    /// on when it settles, `None` for a child this session never opened there.
    pub(super) fn settling(&self, hub: Option<Arc<Hub>>) -> Settling {
        let host = self.source.current();
        let settings = host.settings();
        Settling {
            children: Arc::clone(&self.children),
            journal: self.journal.borrow().clone(),
            dir: self.children_dir(),
            history: settings.get::<AddrSettings>().history_messages,
            auto_land: settings.get::<TaskSettings>().auto_land && self.lands_children,
            review_seat: settings.get::<LanesSettings>().review_seat.clone(),
            review_steer: settings.get::<TaskSettings>().review_verdict_steer,
            land_timeout: Duration::from_secs(settings.get::<LanesSettings>().land_timeout_secs),
            parent: self.mount().and_then(|_| {
                self.board.borrow().as_ref().map(|board| board.lane.clone())
            }),
            final_claim: self.delegation() != frank_types::Delegation::Delegate,
            hub,
            source: Arc::clone(&self.source),
        }
    }

    /// The id of the child `key` names, a child's id or its lane's. A child this session's
    /// registry does not hold, such as one a daemon restart forgot, is read back from the ledger
    /// and followed on its lane; a lane that already ended settles it before this returns. A key
    /// neither knows comes back as it is, so the caller's own lookup reports it.
    pub async fn resolve(&self, owner: Option<&ChildId>, key: &str) -> String {
        if let Some(id) = self
            .children
            .resolve(key)
            .or_else(|| self.child_on_successor(key))
        {
            self.follow_successor(owner, &id).await;
            // A child `readopt` reopened on an ended lane settles on its local task: wait for it.
            // A closed watch cannot happen while this session holds the registry.
            let mut settles = self.children.settled_watch();
            let _ = settles
                .wait_for(|_| !self.children.awaits_ended_follow(id.as_str()))
                .await;
            return id.as_str().to_owned();
        }
        self.read_back(owner, key)
            .await
            .unwrap_or_else(|| key.to_owned())
    }

    /// A key naming an old lane of a child a revive moved on resolves to the child on the lane that
    /// continues it. `None` when the successor chain ends with no child on it.
    fn child_on_successor(&self, key: &str) -> Option<ChildId> {
        let spawner = self.lane_spawner()?;
        let mut lane = key.to_owned();
        while let Some(next) = spawner.progress(&lane).and_then(|progress| progress.successor) {
            if let Some(id) = self.children.resolve(&next) {
                return Some(id);
            }
            lane = next;
        }
        None
    }

    /// The newest lane that continues `lane` through its successors, `lane` itself when none does.
    pub(super) fn newest_lane(&self, lane: &str) -> String {
        let mut newest = lane.to_owned();
        if let Some(spawner) = self.lane_spawner() {
            while let Some(next) = spawner
                .progress(&newest)
                .and_then(|progress| progress.successor)
            {
                newest = next;
            }
        }
        newest
    }

    /// Re-attaches child `id` to the newest lane its revive moved it on to, and settles it from that
    /// lane's report as `read_back` does, unclaimed. A child still running, or whose pinned lane is
    /// already the newest, is left as it is.
    async fn follow_successor(&self, owner: Option<&ChildId>, id: &ChildId) {
        let Some(row) = self.children.row(id.as_str()) else {
            return;
        };
        let Some(pinned) = row.lane.clone() else {
            return;
        };
        if row.phase.result().is_none() {
            return;
        }
        let Some(spawner) = self.lane_spawner() else {
            return;
        };
        let newest = self.newest_lane(&pinned);
        if newest == pinned {
            return;
        }
        let Some(handle) = self.reopen_on(owner, id.as_str(), &newest, &row.seat, &row.model) else {
            return;
        };
        self.children.supersede_held(id.as_str());
        // The Start record carries only what was named: the ended-with model is a revive
        // spawn's chain head, never a start's named model.
        let named = self.named_model_raw(id.as_str());
        let label = self.named_label_raw(id.as_str());
        self.note(frank_archive::child_ledger::Record::Start {
            id: id.as_str().to_owned(),
            lane: newest.clone(),
            seat: row.seat.clone(),
            model: named,
            label,
            at: agents::now_ms(),
        });
        let ending = Ending {
            child: handle.id.clone(),
            lane: newest.clone(),
            seat: row.seat,
            task: String::new(),
            transcript: spawner.progress(&newest).and_then(|progress| progress.transcript),
            began_ms: agents::now_ms(),
            ended_ms: None,
        };
        let adoption = Adoption {
            handle,
            spawner,
            lane: newest,
            known: None,
            ending,
            settling: self.settling(None),
        };
        Self::settle_follow(adoption).await;
    }

    /// Reopens ledger child `entry` under `owner` on the newest lane of its successor chain.
    /// A read-back and a readopt both take this step and differ only in whether the follow claims
    /// the result. `None` when the entry names no lane or this session has no lane spawner.
    fn adopt_entry(&self, owner: Option<&ChildId>, entry: ChildEntry) -> Option<Adoption> {
        self.adopt_entry_with(owner, entry, None)
    }

    /// `adopt_entry` over an already-read `roster`: with one, it asks no `spawner.progress` and
    /// skips a lane that has a successor or is absent from the roster.
    fn adopt_entry_with(
        &self,
        owner: Option<&ChildId>,
        entry: ChildEntry,
        roster: Option<&HashMap<String, LaneProgress>>,
    ) -> Option<Adoption> {
        let stored = entry.lane.clone()?;
        let (lane, known) = match roster {
            Some(map) => {
                let progress = map.get(&stored)?;
                if progress.successor.is_some() {
                    return None;
                }
                (stored.clone(), Some(progress.clone()))
            }
            None => (self.newest_lane(&stored), None),
        };
        let spawner = self.lane_spawner()?;
        if lane != stored {
            self.note(frank_archive::child_ledger::Record::Start {
                id: entry.id.clone(),
                lane: lane.clone(),
                seat: entry.seat.clone(),
                model: entry.named_model.clone(),
                label: entry.label.clone(),
                at: agents::now_ms(),
            });
        }
        let handle = self.reopen_on(
            owner,
            &entry.id,
            &lane,
            &entry.seat,
            entry.model.as_deref().unwrap_or(""),
        )?;
        // A newer lane runs a new run that starts now: the stored entry's end belongs to the run the
        // lane replaced, so the ending takes none of it.
        let ending = if lane == stored {
            Ending {
                child: handle.id.clone(),
                lane: lane.clone(),
                seat: entry.seat,
                task: String::new(),
                transcript: entry.transcript,
                began_ms: entry.at.saturating_sub(entry.duration_ms.unwrap_or(0)),
                ended_ms: entry.duration_ms.map(|_| entry.at),
            }
        } else {
            Ending {
                child: handle.id.clone(),
                lane: lane.clone(),
                seat: entry.seat,
                task: String::new(),
                transcript: spawner.progress(&lane).and_then(|progress| progress.transcript),
                began_ms: agents::now_ms(),
                ended_ms: None,
            }
        };
        Some(Adoption {
            handle,
            spawner,
            lane,
            known,
            ending,
            settling: self.settling(None),
        })
    }

    async fn read_back(&self, owner: Option<&ChildId>, key: &str) -> Option<String> {
        let entry = self
            .children_dir()
            .into_iter()
            .flat_map(|dir| frank_archive::child_ledger::read(&dir))
            .find(|entry| entry.id == key || entry.lane.as_deref() == Some(key))?;
        let adoption = self.adopt_entry(owner, entry)?;
        let id = adoption.handle.id.as_str().to_owned();
        if Self::settle_follow(adoption).await {
            // The caller asked for this child, so its result is not queued to arrive again as a
            // message. The row was reopened under `owner` above, so the claim cannot fail.
            let _ = self.claim_selected(owner, std::slice::from_ref(&id));
        }
        Some(id)
    }

    /// Follows `adoption`'s lane. A lane that already ended settles its child now and returns
    /// `true`; a running one settles the child when its follow ends, on a local task, and returns `false`.
    async fn settle_follow(adoption: Adoption) -> bool {
        // An RPC follow is never ready on its first poll, even of an ended lane, so an ended one is
        // awaited to the end.
        if adoption.has_ended() {
            // A parallel read of the same child waits for this settle instead of reading it as running.
            adoption.settling.children.mark_ended_follow(&adoption.handle.id);
            // Spawned, so a cancelled read does not drop the only follower behind the mark.
            // Only a panic fails the join, and then the child stays unsettled and unclaimed.
            let _ = tokio::task::spawn_local(adoption.settle()).await;
            return true;
        }
        let mut report = adoption.spawner.follow(&adoption.lane);
        let ready = std::future::poll_fn(|cx| Poll::Ready(report.as_mut().poll(cx))).await;
        drop(report);
        match ready {
            Poll::Ready(report) => {
                adoption
                    .settling
                    .finish(adoption.ending, Followed::Report(Box::new(report)))
                    .await;
                true
            }
            Poll::Pending => {
                tokio::task::spawn_local(adoption.settle());
                false
            }
        }
    }

    /// The reopen step `adopt_entry` and `follow_successor` share: reopens child `id` under `owner`,
    /// attaches it to `lane` and marks it started. `None` when the registry will not reopen it.
    fn reopen_on(
        &self,
        owner: Option<&ChildId>,
        id: &str,
        lane: &str,
        seat: &str,
        model: &str,
    ) -> Option<ChildHandle> {
        let handle = self.children.reopen(owner, id).ok()?;
        self.children.attach_lane(&handle.id, lane);
        self.children.bind(&handle.id, seat, model);
        self.children.mark_started(&handle.id);
        Some(handle)
    }

    /// The lanes of ledger entries whose latest run's result never reached the parent, leaving out
    /// entries whose row is active or settled, and entries the journal already showed delivered
    /// (see `is_shown`). Those checks run before the journal is read, so a child the registry
    /// holds, or a shown child, costs no scan. Reads local files only, asking the lane spawner
    /// nothing.
    pub fn owed_lanes(&self) -> anyhow::Result<Vec<String>> {
        let Some(dir) = self.children_dir() else {
            return Ok(Vec::new());
        };
        let ledger: Vec<ChildEntry> = frank_archive::child_ledger::read(&dir)
            .into_iter()
            .filter(|entry| !self.row_held(&entry.id) && !is_shown(&dir, entry))
            .collect();
        let unledgered = unledgered_of(&ledger);
        let journal = self.journal.borrow().clone();
        let owed = undelivered(ledger, journal.as_ref().map(|journal| journal.borrow()).as_deref())?;
        record_shown(&dir, unledgered, &owed);
        let mut lanes: Vec<String> = owed.into_iter().filter_map(|entry| entry.lane).collect();
        lanes.sort_unstable();
        lanes.dedup();
        Ok(lanes)
    }

    /// Re-follows every ledger child whose latest run's result never reached the parent, so a rebuilt
    /// chat delivers a result a handover cut off, and a revived run's result reaches it after
    /// its restart failure was already delivered. A row the registry still holds as running or
    /// settled is left alone (an unclaimed settled result stays queued as it is); a delivered or
    /// absent row is reopened. A rebuilt chat starts with an empty registry, and a child that settled before the handover, or
    /// while its parent was mid-turn, would otherwise never reach the parent. Each one settles into
    /// the registry unclaimed, so the wake loop delivers it. Each follow is a `spawn_local`, so this
    /// must run inside a `LocalSet`.
    pub fn readopt(&self) -> anyhow::Result<()> {
        self.readopt_with(None)
    }

    /// `readopt` over an already-read lane `roster` when `Some`: makes no `spawner.progress`
    /// calls of its own, so a split root can pass a roster read on a blocking thread.
    pub fn readopt_with(&self, roster: Option<&HashMap<String, LaneProgress>>) -> anyhow::Result<()> {
        let (Some(dir), Some(spawner)) = (self.children_dir(), self.lane_spawner()) else {
            return Ok(());
        };
        // A child this chat cannot take up now (its delivered line is written, the journal showed
        // its latest run delivered in this process, its row is held, or its lane is unknown) is
        // dropped before the journal is read, so it costs no scan on each idle tick. `is_shown`
        // comes before `can_follow`, so a shown child's lane is not asked about.
        let ledger: Vec<ChildEntry> = frank_archive::child_ledger::read(&dir)
            .into_iter()
            .filter(|entry| {
                !(entry.ledgered && entry.delivered)
                    && !is_shown(&dir, entry)
                    && self.can_follow(entry, &*spawner, roster)
            })
            .collect();
        let unledgered = unledgered_of(&ledger);
        let journal = self.journal.borrow().clone();
        let owed = undelivered(ledger, journal.as_ref().map(|journal| journal.borrow()).as_deref())?;
        record_shown(&dir, unledgered, &owed);
        self.follow_owed(owed, &*spawner, roster);
        Ok(())
    }

    /// Prepares the readopt of an unpublished daemon chat. The caller must apply it without
    /// another await. Only legacy entries need a transcript snapshot; a changed revision
    /// invalidates the entire scan, not just the entries on the active branch.
    pub async fn prepare_readopt(self: Rc<Self>) -> anyhow::Result<impl FnOnce()> {
        let ready = match (self.children_dir(), self.lane_spawner()) {
            (Some(dir), Some(spawner)) => Some((self.owed_off_loop(&dir).await?, spawner)),
            _ => None,
        };
        Ok(move || {
            if let Some((owed, spawner)) = ready {
                self.follow_owed(owed, &*spawner, None);
            }
        })
    }

    /// The ledger entries in `dir` whose latest run's result never reached the parent, read off
    /// the loop. The unledgered ones the journal showed delivered are remembered (see `is_shown`),
    /// so the first idle tick after this does not read the journal for them again.
    async fn owed_off_loop(&self, dir: &Path) -> anyhow::Result<Vec<ChildEntry>> {
        let journal = self.journal.borrow().clone();
        let mut ledger = frank_archive::child_ledger::read(dir);
        let envelopes = loop {
            let Some(journal) = journal.as_ref().filter(|_| needs_envelopes(&ledger)) else {
                break HashMap::new();
            };
            let reader = journal.borrow().reader()?;
            let revision = reader.revision().clone();
            let scanned = tokio::task::spawn_blocking(move || {
                let entries = reader.entries_of_kinds(false, envelope_kind)?;
                Ok::<_, anyhow::Error>(envelope_counts(&entries))
            })
            .await;
            // A delivery recorded while we were away wins over the transcript, as it does in
            // the synchronous path. A ledger that no longer needs history ignores the scan.
            ledger = frank_archive::child_ledger::read(dir);
            if !needs_envelopes(&ledger) {
                break HashMap::new();
            }
            if journal.borrow().revision() == revision {
                break scanned??;
            }
        };
        let unledgered = unledgered_of(&ledger);
        let owed = filter_undelivered(ledger, &envelopes);
        record_shown(dir, unledgered, &owed);
        Ok(owed)
    }

    /// Whether the registry holds `id`'s latest run as running, or settled and not yet claimed. A
    /// readopt leaves such a child alone: its result has not arrived, or is already queued for
    /// the wake.
    fn row_held(&self, id: &str) -> bool {
        self.children.row(id).is_some_and(|row| {
            row.phase.result().is_none() || matches!(row.phase, Phase::Settled(_))
        })
    }

    /// Whether a readopt may take up `entry`'s child: no row held (see `row_held`), and a lane
    /// the daemon still knows, looked up on `roster` when one is given and asked of `spawner`
    /// otherwise.
    fn can_follow(
        &self,
        entry: &ChildEntry,
        spawner: &dyn LaneSpawner,
        roster: Option<&HashMap<String, LaneProgress>>,
    ) -> bool {
        if self.row_held(&entry.id) {
            return false;
        }
        let Some(lane) = entry.lane.as_deref() else {
            return false;
        };
        match roster {
            Some(map) => map.contains_key(lane),
            None => spawner.progress(lane).is_some(),
        }
    }

    fn follow_owed(
        &self,
        owed: Vec<ChildEntry>,
        spawner: &dyn LaneSpawner,
        roster: Option<&HashMap<String, LaneProgress>>,
    ) {
        for entry in owed {
            if !self.can_follow(&entry, spawner, roster) {
                continue;
            }
            if let Some(adoption) = self.adopt_entry_with(None, entry, roster) {
                self.children.supersede_held(adoption.handle.id.as_str());
                if adoption.has_ended() {
                    self.children.mark_ended_follow(&adoption.handle.id);
                }
                tokio::task::spawn_local(adoption.settle());
            }
        }
    }
}

fn envelope_kind(kind: Kind) -> bool {
    matches!(kind, Kind::Message(Role::User | Role::ToolResult))
}

/// How many `<task-result>` envelopes a session's journal holds for each child id: a
/// delivered batch is a user message or a `background-task` notice, and a `task` wait's result is
/// a tool result. An assistant reply is left out, since a reply that quotes an envelope delivered
/// nothing.
fn envelope_counts(entries: &[Cow<'_, SessionEntry>]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    let envelopes = entries
        .iter()
        .filter_map(|entry| match &**entry {
            SessionEntry::Message(entry) => match &entry.message {
                Message::User(user) => Some(user_message_text(&user.content)),
                Message::Custom(custom) if custom.custom_type == "background-task" => {
                    Some(user_message_text(&custom.content))
                }
                Message::ToolResult(result) => Some(
                    result
                        .content
                        .iter()
                        .filter_map(|content| match content {
                            UserContent::Text(text) => Some(text.text.as_str()),
                            UserContent::Image(_) => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            },
            _ => None,
        })
        .filter_map(|text| Delivery::parse(&text))
        .flat_map(|delivery| delivery.cards)
        .map(|card| card.id);
    for id in envelopes {
        *counts.entry(id).or_insert(0) += 1;
    }
    counts
}

fn needs_envelopes(ledger: &[ChildEntry]) -> bool {
    ledger.iter().any(|entry| !entry.ledgered)
}

/// The entries of `ledger` whose latest run's result never reached the parent. The ledger's `delivered`
/// line says it did; a ledger written before that line existed has none, so there `journal`, the parent's
/// session, must hold as many envelopes for the id as the ledger has runs. Only such an entry reads the
/// journal, so a session whose children are all ledgered pays no scan. A rebuilt chat's readopt and
/// the daemon's restart hold both answer from this, so a hold wakes only for a result the chat then gets.
pub fn undelivered(ledger: Vec<ChildEntry>, journal: Option<&SessionManager>) -> anyhow::Result<Vec<ChildEntry>> {
    let envelopes = match journal {
        Some(journal) if needs_envelopes(&ledger) => {
            envelope_counts(&journal.entries_of_kinds(false, envelope_kind)?)
        }
        _ => HashMap::new(),
    };
    Ok(filter_undelivered(ledger, &envelopes))
}

fn filter_undelivered(
    ledger: Vec<ChildEntry>,
    envelopes: &HashMap<String, usize>,
) -> Vec<ChildEntry> {
    ledger
        .into_iter()
        .filter(|entry| {
            if entry.ledgered {
                !entry.delivered
            } else {
                envelopes.get(&entry.id).copied().unwrap_or_default() < entry.starts
            }
        })
        .collect()
}
