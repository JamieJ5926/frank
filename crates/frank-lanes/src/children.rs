//! The child agents of the `task` tool: each child's id, its row in the registry, the cancel token
//! it runs under, the lane it runs on, and the settled result its parent drains.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use frank_types::{
    AssistantContent, AssistantMessage, LaneState, LaneTool, Message, StopReason, TextContent,
    ThinkingLevel, Usage, UserMessage, UserMessageContent,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChildId(String);

impl ChildId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChildId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    /// The child spent a budget its seat set: `maxToolCalls`, `wallSecs` or `requests`.
    Budget,
}

impl ChildStatus {
    /// The status a `<task-result>` envelope or ledger word names. `running` is a word too.
    pub fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "budget" => Self::Budget,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildResult {
    pub index: usize,
    #[serde(default)]
    pub id: ChildId,
    pub name: Option<String>,
    pub agent: String,
    pub task: String,
    pub model: String,
    pub status: ChildStatus,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub turns: u32,
    pub tool_count: u32,
    pub usage: Usage,
    /// The child's session file, once its lane has built one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PathBuf>,
    /// The daemon lane the child runs on, once `task` has one for it. A child that never got a lane
    /// has none, so nothing can be cancelled for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// What the child is doing, as its card row shows it: the last tool it started, else its
    /// lane's last lifecycle word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// The daemon lane row's live token count, while the child runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// The goal this child was launched with. The daemon renders the full brief from it when it admits the lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Phase {
    Spawned,
    Running,
    Settled(ChildResult),
    Delivered(ChildResult),
}

impl Phase {
    /// The child's result, once it has settled.
    pub fn result(&self) -> Option<&ChildResult> {
        match self {
            Self::Settled(result) | Self::Delivered(result) => Some(result),
            Self::Spawned | Self::Running => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChildRow {
    pub id: ChildId,
    pub parent: Option<ChildId>,
    pub seat: String,
    pub model: String,
    /// The head this child reviews or verifies, recorded at launch for a reviewer or verifier
    /// child so a second launch on the same head with the same model can be refused while this
    /// child is still running. Empty for every other child.
    pub head: String,
    /// The task item's label (`--label` on a lane spawn), when the caller gave one, or the
    /// spawner's `cheap-review-` prefixed label. Only a deliberate label marks a row cheap
    /// (see `label_explicit` below; finding 2's archive alignment in
    /// `tools/review-ready.py` counts the hyphenated `cheap-review` prefix only, since
    /// `lane_runs` stores no explicit flag).
    pub label: String,
    /// Whether `label` is a deliberate label: the caller's explicit name, or the spawner's
    /// `cheap-review-` prefix on a `task.cheapReviewers` model. A label derived from the item's
    /// goal is not explicit, so a derived `CheapReview...` never marks the row cheap.
    pub label_explicit: bool,
    pub phase: Phase,
    pub started: Instant,
    /// The daemon lane the child runs on, once its `task` call has one. A message to the child is
    /// sent straight to this lane, so the sender sees a refused message as an error.
    pub lane: Option<String>,
}

pub struct ChildHandle {
    pub id: ChildId,
    pub cancel: CancellationToken,
}

/// The registry of child agents. Every method takes the lock for one step, so a child's row is
/// read and changed in one place.
pub struct ChildRegistry {
    state: Mutex<State>,
    /// Bumped once per settle, after the state lock is released, so a waiter sees every child end.
    settles: watch::Sender<u64>,
    session: CancellationToken,
    events: tokio::sync::broadcast::Sender<frank_types::AgentEvent>,
}

struct State {
    /// Every id handed out or seeded. A seeded id has no entry, but it is still taken.
    taken: HashSet<String>,
    /// Start order. Lookups scan it, since a session starts only a handful of children.
    entries: Vec<Entry>,
    settled: VecDeque<ChildId>,
    /// Children a completion notice delivered whose result no wait has returned yet. A wait that
    /// selects one reads it as settled, so an `any` wait returns at once rather than blocking on
    /// the children still running.
    notified: Vec<ChildId>,
    /// The session the chat holding this registry runs now.
    session: Option<String>,
}

struct Entry {
    row: ChildRow,
    cancel: CancellationToken,
    /// A settled result the parent has not claimed yet. `reopen` parks it here so a new run can
    /// take the row's phase without the parent losing what the previous run finished with.
    held: Option<ChildResult>,
    /// The report the parent was last delivered, kept readable by `agent://<id>` until a new run
    /// settles.
    kept: Option<ChildResult>,
    /// The current run has a follower that settles it from a lane that already ended, so a read
    /// waits for that settle instead of reporting the child running.
    ended_follow: bool,
    /// Messages the child produced, oldest first, bounded by `addr.historyMessages`.
    transcript: Vec<Message>,
    /// The session that started the child: a root child's is the session the registry names when it
    /// starts; a child of a child takes its parent's. `None` belongs to the current session.
    session: Option<String>,
}

impl Entry {
    fn take_held(&mut self) -> Option<ChildResult> {
        let result = self.held.take();
        if let Some(ref r) = result {
            self.kept = Some(r.clone());
        }
        result
    }
}

impl State {
    fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.row.id.as_str() == id)
    }

    fn entry_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries
            .iter_mut()
            .find(|entry| entry.row.id.as_str() == id)
    }

    /// The child `key` names: the one with that id, else the one running on lane `key`. A spawn
    /// result prints both, so a wait or a read takes either.
    fn find(&self, key: &str) -> Option<&Entry> {
        self.entry(key).or_else(|| {
            self.entries
                .iter()
                .find(|entry| entry.row.lane.as_deref() == Some(key))
        })
    }

    /// Whether `entry` belongs to the current session: its own session, or none recorded.
    fn here(&self, entry: &Entry) -> bool {
        entry.session.is_none() || entry.session == self.session
    }

    /// The session a child started by `owner` belongs to: the current one for a root child, the
    /// owner's for a child of a child.
    fn session_for(&self, owner: Option<&ChildId>) -> Option<String> {
        match owner {
            None => self.session.clone(),
            Some(owner) => self.entry(owner.as_str()).and_then(|entry| entry.session.clone()),
        }
    }

    fn mark_running(&mut self, id: &str) {
        if let Some(entry) = self.entry_mut(id)
            && matches!(entry.row.phase, Phase::Spawned)
        {
            entry.row.phase = Phase::Running;
        }
    }
}

/// Collapse a failure message to the single report line stored on the lane.
pub fn one_line(message: &str) -> String {
    const MAX_CHARS: usize = 200;
    let first = message.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        "(empty error)".to_string()
    } else {
        first.chars().take(MAX_CHARS).collect()
    }
}

/// The first of `base`, `base-2`, `base-3`, ... that no id has taken.
fn free_id(taken: &HashSet<String>, base: &str) -> String {
    if !taken.contains(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !taken.contains(candidate))
        .expect("an unbounded range has a free suffix")
}

/// The child `caller` may cancel or message: never itself, and only one whose parent it is.
fn child<'a>(state: &'a State, caller: Option<&ChildId>, id: &str) -> Result<&'a Entry> {
    if caller.is_some_and(|caller| caller.as_str() == id) {
        bail!("cannot target {id}: that is this agent");
    }
    let entry = state
        .entry(id)
        .ok_or_else(|| anyhow!("unknown child {id}"))?;
    if entry.row.parent.as_ref() != caller {
        bail!("{id} is not a child of this agent");
    }
    Ok(entry)
}

/// Where the `write` tool's `agent://<id>` sends: the session's children. Kept a trait so the tool
/// names only the one call it makes, and a build with no children reports that.
pub trait ChildMessenger {
    fn message_child<'a>(
        &'a self,
        owner: Option<&'a ChildId>,
        id: &'a str,
        text: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + 'a>>;
}

/// What `take_settled_of` claimed: the selected children that have settled, in completion order,
/// and the selected ids that are still running, in the order given.
#[derive(Debug, Clone)]
pub struct Selection {
    pub settled: Vec<ChildResult>,
    pub running: Vec<String>,
}

/// What the registry knows about a child id, for `agent://<id>`.
pub enum ResultLookup {
    Missing,
    Running,
    Settled(Box<ChildResult>),
}
impl Default for ChildRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ChildRegistry {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                taken: HashSet::new(),
                entries: Vec::new(),
                settled: VecDeque::new(),
                notified: Vec::new(),
                session: None,
            }),
            settles: watch::channel(0).0,
            session: CancellationToken::new(),
            events: tokio::sync::broadcast::channel(256).0,
        }
    }

    pub fn event_sink(&self) -> tokio::sync::broadcast::Sender<frank_types::AgentEvent> {
        self.events.clone()
    }

    /// The registry stays consistent across a panic in another thread, so a poisoned lock is
    /// still used.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn allocate(
        &self,
        owner: Option<&ChildId>,
        label: &str,
        label_explicit: bool,
    ) -> ChildHandle {
        let base = match owner {
            None => label.to_owned(),
            Some(owner) => format!("{owner}.{label}"),
        };
        let cancel = self.session.child_token();
        let mut state = self.lock();
        let id = free_id(&state.taken, &base);
        state.taken.insert(id.clone());
        let id = ChildId(id);
        let session = state.session_for(owner);
        state.entries.push(Entry {
            row: ChildRow {
                id: id.clone(),
                parent: owner.cloned(),
                seat: String::new(),
                model: String::new(),
                head: String::new(),
                label: label.to_owned(),
                label_explicit,
                phase: Phase::Spawned,
                started: Instant::now(),
                lane: None,
            },
            cancel: cancel.clone(),
            held: None,
            kept: None,
            ended_follow: false,
            transcript: Vec::new(),
            session,
        });
        ChildHandle { id, cancel }
    }

    /// Names the session the chat holding this registry runs now. A child that names none yet is
    /// stamped with the session it ran under before, so a later switch does not move it.
    pub fn set_session(&self, session: Option<String>) {
        let mut state = self.lock();
        if let Some(previous) = state.session.clone() {
            for entry in state.entries.iter_mut().filter(|entry| entry.session.is_none()) {
                entry.session = Some(previous.clone());
            }
        }
        state.session = session;
    }

    pub fn cancel_session(&self) {
        self.session.cancel();
    }

    pub fn mark_started(&self, id: &ChildId) {
        self.lock().mark_running(id.as_str());
    }

    pub fn seed(&self, taken: impl IntoIterator<Item = impl AsRef<str>>) {
        let mut state = self.lock();
        state
            .taken
            .extend(taken.into_iter().map(|id| id.as_ref().to_owned()));
    }

    /// Records the daemon lane the child runs on, which is where a message to it goes.
    pub fn attach_lane(&self, id: &ChildId, lane: &str) {
        let mut state = self.lock();
        if let Some(entry) = state.entry_mut(id.as_str()) {
            entry.row.lane = Some(lane.to_owned());
        }
    }

    /// Records the head a reviewer or verifier child is reviewing, beside `attach_lane`, so the
    /// launch check can refuse a second child on the same head with the same model while this
    /// child is still running.
    pub fn set_head(&self, id: &ChildId, head: &str) {
        let mut state = self.lock();
        if let Some(entry) = state.entry_mut(id.as_str()) {
            entry.row.head = head.to_owned();
        }
    }

    pub fn bind(&self, id: &ChildId, seat: &str, model: &str) {
        let mut state = self.lock();
        if let Some(entry) = state.entry_mut(id.as_str()) {
            entry.row.seat = seat.to_owned();
            entry.row.model = model.to_owned();
        }
    }

    /// The first settle wins: a second one changes nothing and does not bump the watch.
    pub fn settle(&self, id: &ChildId, result: ChildResult) {
        {
            let mut state = self.lock();
            let Some(entry) = state.entry_mut(id.as_str()) else {
                return;
            };
            if entry.row.phase.result().is_some() {
                return;
            }
            entry.row.phase = Phase::Settled(result);
            state.settled.push_back(id.clone());
        }
        self.settles.send_modify(|generation| *generation += 1);
    }

    /// Whether the child belongs to the session the chat runs now: the test `drain_for` applies to a
    /// root's results.
    pub fn belongs_here(&self, id: &ChildId) -> bool {
        let state = self.lock();
        state.entry(id.as_str()).is_some_and(|entry| state.here(entry))
    }

    /// Claims the owner's undelivered results in completion order, keeping them readable by id. A
    /// root's results are the current session's: another session's stay queued for its own resume.
    pub fn drain_for(&self, owner: Option<&ChildId>) -> Vec<(ChildId, ChildResult)> {
        let mut state = self.lock();
        let mut pending = std::mem::take(&mut state.settled);
        let mut results = Vec::new();
        let mut notified = Vec::new();
        while let Some(id) = pending.pop_front() {
            let here = owner.is_some() || state.entry(id.as_str()).is_some_and(|entry| state.here(entry));
            let entry = state.entry_mut(id.as_str()).expect("settled child exists");
            if entry.row.parent.as_ref() == owner && here {
                let result = if let Some(result) = entry.take_held() {
                    result
                } else {
                    let Phase::Settled(result) = &entry.row.phase else {
                        unreachable!("queued result is settled")
                    };
                    let result = result.clone();
                    entry.row.phase = Phase::Delivered(result.clone());
                    notified.push(id.clone());
                    result
                };
                results.push((id, result));
            } else {
                state.settled.push_back(id);
            }
        }
        state.notified.extend(notified);
        results
    }

    /// Claims selected children once all have settled. Previously delivered results remain readable.
    pub fn take_selected(
        &self,
        owner: Option<&ChildId>,
        ids: &[String],
    ) -> Result<Option<Vec<ChildResult>>> {
        let mut state = self.lock();
        let mut waiting = false;
        let mut unique = HashSet::new();
        for id in ids {
            if !unique.insert(id) {
                bail!("duplicate child {id}");
            }
            waiting |= child(&state, owner, id)?.row.phase.result().is_none();
        }
        if waiting {
            return Ok(None);
        }
        let mut results = Vec::with_capacity(ids.len());
        for id in ids {
            let entry = state.entry_mut(id).expect("validated child exists");
            // The phase holds the newest settled result, so a parked older one is superseded.
            entry.take_held();
            let result = entry
                .row
                .phase
                .result()
                .expect("settled child has a result")
                .clone();
            entry.row.phase = Phase::Delivered(result.clone());
            results.push(result);
        }
        state
            .settled
            .retain(|id| !ids.iter().any(|selected| selected == id.as_str()));
        state
            .notified
            .retain(|id| !ids.iter().any(|selected| selected == id.as_str()));
        Ok(Some(results))
    }

    /// Claims the selected children that have settled, in completion order, and reports the ones
    /// still running. Each claimed result is delivered once: a later call never returns it again.
    pub fn take_settled_of(&self, owner: Option<&ChildId>, ids: &[String]) -> Result<Selection> {
        let mut state = self.lock();
        let mut unique = HashSet::new();
        for id in ids {
            if !unique.insert(id) {
                bail!("duplicate child {id}");
            }
            child(&state, owner, id)?;
        }
        let picked: Vec<ChildId> = state
            .settled
            .iter()
            .filter(|id| ids.iter().any(|selected| selected == id.as_str()))
            .cloned()
            .collect();
        // The notified children settled before any child still queued (a notice drains the queue
        // whole), so they come first in completion order.
        let notified: Vec<ChildId> = state
            .notified
            .iter()
            .filter(|id| ids.iter().any(|selected| selected == id.as_str()))
            .cloned()
            .collect();
        let mut settled: Vec<ChildResult> = Vec::new();
        for id in &notified {
            let entry = state.entry_mut(id.as_str()).expect("notified child exists");
            if let Some(result) = entry
                .take_held()
                .or_else(|| entry.row.phase.result().cloned())
            {
                settled.push(result);
            }
        }
        state.notified.retain(|id| !notified.contains(id));
        for id in &picked {
            let entry = state
                .entry_mut(id.as_str())
                .expect("validated child exists");
            let result = if let Some(result) = entry.take_held() {
                result
            } else {
                let Phase::Settled(result) = &entry.row.phase else {
                    unreachable!("queued result is settled")
                };
                let result = result.clone();
                entry.row.phase = Phase::Delivered(result.clone());
                result
            };
            settled.push(result);
        }
        state.settled.retain(|id| !picked.contains(id));
        let running = ids
            .iter()
            .filter(|id| {
                state
                    .entry(id)
                    .is_some_and(|entry| entry.row.phase.result().is_none())
            })
            .cloned()
            .collect();
        Ok(Selection { settled, running })
    }

    /// Fires the child's token whatever its phase. Returns whether the child was running.
    pub fn cancel(&self, caller: Option<&ChildId>, id: &str) -> Result<bool> {
        let (token, running) = {
            let state = self.lock();
            let entry = child(&state, caller, id)?;
            (
                entry.cancel.clone(),
                matches!(entry.row.phase, Phase::Running),
            )
        };
        token.cancel();
        Ok(running)
    }

    /// The child `caller` may act on, or `None` when this registry holds no such id. A child
    /// another agent owns is an error, and so is the caller's own id.
    pub fn addressed(&self, caller: Option<&ChildId>, id: &str) -> Result<Option<ChildRow>> {
        let state = self.lock();
        if caller.is_some_and(|caller| caller.as_str() == id) {
            bail!("cannot target {id}: that is this agent");
        }
        match state.entry(id) {
            None => Ok(None),
            Some(entry) if entry.row.parent.as_ref() != caller => {
                bail!("{id} is not a child of this agent")
            }
            Some(entry) => Ok(Some(entry.row.clone())),
        }
    }

    /// Puts child `id` back to running for a new run of the same id. A result the parent has not
    /// claimed stays queued until `drain_for` or `take_settled_of` returns it. The row takes a
    /// fresh cancel token, and an id this registry no longer holds, such as one a daemon restart
    /// forgot, gets its row back under `caller`.
    pub fn reopen(&self, caller: Option<&ChildId>, id: &str) -> Result<ChildHandle> {
        if caller.is_some_and(|caller| caller.as_str() == id) {
            bail!("cannot target {id}: that is this agent");
        }
        let cancel = self.session.child_token();
        let mut state = self.lock();
        let session = state.session_for(caller);
        let (keep_settled, superseded) = match state.entry_mut(id) {
            Some(entry) => {
                if entry.row.parent.as_ref() != caller {
                    bail!("{id} is not a child of this agent");
                }
                // Only an unclaimed Settled result is parked. A Delivered result already left
                // through drain_for; parking it would hand the parent the same result again and
                // swallow the new run's settle. A newer unclaimed result replaces the older parked
                // one, which it supersedes.
                let mut superseded = false;
                if let Phase::Settled(result) = &entry.row.phase {
                    superseded = entry.held.is_some();
                    entry.held = Some(result.clone());
                }
                let keep_settled =
                    matches!(entry.row.phase, Phase::Settled(_)) || entry.held.is_some();
                if let Phase::Delivered(result) = &entry.row.phase {
                    entry.kept = Some(result.clone());
                }
                entry.row.phase = Phase::Spawned;
                entry.cancel = cancel.clone();
                entry.ended_follow = false;
                (keep_settled, superseded)
            }
            None => {
                state.taken.insert(id.to_owned());
                state.entries.push(Entry {
                    row: ChildRow {
                        id: ChildId(id.to_owned()),
                        parent: caller.cloned(),
                        seat: String::new(),
                        model: String::new(),
                        head: String::new(),
                        label: String::new(),
                        label_explicit: false,
                        phase: Phase::Spawned,
                        started: Instant::now(),
                        lane: None,
                    },
                    cancel: cancel.clone(),
                    held: None,
                    kept: None,
                    ended_follow: false,
                    transcript: Vec::new(),
                    session,
                });
                (false, false)
            }
        };
        if !keep_settled {
            state.settled.retain(|queued| queued.as_str() != id);
        }
        // The superseded result's queue entry goes, so the newer parked result has exactly one.
        if superseded
            && let Some(position) = state
                .settled
                .iter()
                .position(|queued| queued.as_str() == id)
        {
            state.settled.remove(position);
        }
        state.notified.retain(|queued| queued.as_str() != id);
        Ok(ChildHandle {
            id: ChildId(id.to_owned()),
            cancel,
        })
    }

    /// Records that child `id`'s current run has a follower on a lane that already ended. `reopen`
    /// clears it for the next run.
    pub fn mark_ended_follow(&self, id: &ChildId) {
        let mut state = self.lock();
        if let Some(entry) = state.entry_mut(id.as_str()) {
            entry.ended_follow = true;
        }
    }

    /// Whether child `id` has no result yet and only waits for the follower of its ended lane.
    pub fn awaits_ended_follow(&self, id: &str) -> bool {
        self.lock()
            .entry(id)
            .is_some_and(|entry| entry.ended_follow && entry.row.phase.result().is_none())
    }

    /// Drops the settled result `reopen` parked on child `id` and takes the id off the queue of unclaimed
    /// results: the lane that continues the child supersedes that result. The row is left as `reopen` set it.
    pub fn supersede_held(&self, id: &str) {
        let mut state = self.lock();
        if let Some(entry) = state.entry_mut(id) {
            entry.held = None;
        }
        state.settled.retain(|queued| queued.as_str() != id);
    }

    /// The id of the child `key` names: a child's own id, else the id of the child on lane `key`.
    pub fn resolve(&self, key: &str) -> Option<ChildId> {
        self.lock().find(key).map(|entry| entry.row.id.clone())
    }

    /// The child's row, whatever agent owns it.
    pub fn row(&self, id: &str) -> Option<ChildRow> {
        self.lock().entry(id).map(|entry| entry.row.clone())
    }

    pub fn snapshot(&self) -> Vec<ChildRow> {
        self.lock()
            .entries
            .iter()
            .map(|entry| entry.row.clone())
            .collect()
    }

    /// The children of the current session that have not settled yet: spawned or running.
    pub fn running_count(&self) -> usize {
        let state = self.lock();
        state
            .entries
            .iter()
            .filter(|entry| entry.row.phase.result().is_none() && state.here(entry))
            .count()
    }

    /// The children of the current session whose settled result the parent has not drained yet. A
    /// chat holding a lane waits on these too, so a result that settles between the lane's last
    /// steering poll and its release is not dropped.
    pub fn pending_completions(&self) -> usize {
        let state = self.lock();
        state
            .settled
            .iter()
            .filter(|id| state.entry(id.as_str()).is_some_and(|entry| state.here(entry)))
            .count()
    }

    /// Whether a root child of the current session has settled and waits for its completion notice.
    pub fn root_pending_here(&self) -> bool {
        let state = self.lock();
        state.settled.iter().any(|id| {
            state
                .entry(id.as_str())
                .is_some_and(|entry| entry.row.parent.is_none() && state.here(entry))
        })
    }

    /// The rows of the current session's children, every settled and running one of its tree.
    pub fn snapshot_here(&self) -> Vec<ChildRow> {
        let state = self.lock();
        state
            .entries
            .iter()
            .filter(|entry| state.here(entry))
            .map(|entry| entry.row.clone())
            .collect()
    }

    /// The queued settled results whose parent is `owner`, the ones `drain_for(owner)` would take.
    /// Counts without draining.
    pub fn pending_for(&self, owner: Option<&ChildId>) -> usize {
        let state = self.lock();
        state
            .settled
            .iter()
            .filter(|id| {
                state.entry(id.as_str()).is_some_and(|entry| {
                    entry.row.parent.as_ref() == owner
                        && (owner.is_some() || state.here(entry))
                })
            })
            .count()
    }

    pub fn settled_watch(&self) -> watch::Receiver<u64> {
        self.settles.subscribe()
    }

    /// The child's settled result for `agent://<id>`. `drain_for` leaves it in place, so a read
    /// after the parent's drain still finds it. During a rerun, returns the last delivered report
    /// until the new run settles.
    pub fn result(&self, id: &str) -> ResultLookup {
        let state = self.lock();
        match state.find(id) {
            None => ResultLookup::Missing,
            Some(entry) => match entry
                .held
                .as_ref()
                .or(entry.row.phase.result())
                .or(entry.kept.as_ref())
            {
                Some(result) => ResultLookup::Settled(Box::new(result.clone())),
                None => ResultLookup::Running,
            },
        }
    }

    /// The child's recorded messages, oldest first. `None` when no child has that id.
    pub fn transcript(&self, id: &str) -> Option<Vec<Message>> {
        let state = self.lock();
        state.find(id).map(|entry| entry.transcript.clone())
    }

    /// Appends one message to child `id`'s transcript and drops the oldest past `cap`.
    pub fn record_message(&self, id: &ChildId, message: &Message, cap: usize) {
        let mut state = self.lock();
        let Some(entry) = state.entry_mut(id.as_str()) else {
            return;
        };
        entry.transcript.push(message.clone());
        if entry.transcript.len() > cap {
            let excess = entry.transcript.len() - cap;
            entry.transcript.drain(..excess);
        }
    }

    /// Records what a lane child's parent can see of its run: the goal it was given (an empty
    /// goal, as for a child read back after a daemon restart, records none) and, when the lane
    /// produced one, its final answer. A lane runs in the daemon, so the parent holds no
    /// per-message stream to record from.
    pub fn record_exchange(
        &self,
        id: &ChildId,
        goal: &str,
        output: Option<&str>,
        model: &str,
        cap: usize,
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                elapsed.as_millis().try_into().unwrap_or(u64::MAX)
            });
        if !goal.is_empty() {
            self.record_message(
                id,
                &Message::User(UserMessage {
                    content: UserMessageContent::Text(goal.to_owned()),
                    timestamp: now,
                }),
                cap,
            );
        }
        if let Some(output) = output {
            self.record_message(
                id,
                &Message::Assistant(AssistantMessage {
                    content: vec![AssistantContent::Text(TextContent {
                        text: output.to_owned(),
                    })],
                    api: String::new(),
                    provider: String::new(),
                    model: model.to_owned(),
                    response_model: None,
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: now,
                    duration_ms: None,
                    thinking_level: None,
                    web_sources: Vec::new(),
                    paused_blocks: Vec::new(),
                    replay_key: None,
                }),
                cap,
            );
        }
    }
}

/// The caps a spawn asks its lane to run under: the six axes the wire's `LaneBudget` carries and
/// the daemon's per-lane `Budget` enforces. `None` on an axis leaves it unlimited. It lives here
/// because the `task` tool builds one and cannot name either of those types; the spawner converts
/// it once, at its own edge. The keys are the ones the `task` tool's `budget` object and
/// `frank lane spawn --budget` take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SpawnBudget {
    /// Model requests the lane may send. The tighter of this and the seat's `requests` wins.
    pub requests: Option<u64>,
    /// Prompt tokens the lane may spend, as the provider billed them uncached.
    pub input_tokens: Option<u64>,
    /// Reply tokens the lane may spend.
    pub output_tokens: Option<u64>,
    /// The lane's price, in micro-dollars.
    pub usd_micros: Option<u64>,
    /// Wall-clock seconds the lane may run. The tighter of this and the seat's `wall_secs` wins.
    pub wall_secs: Option<u64>,
    /// Percent, 1 to 100, of the account's active usage window the lane may use (the `accountUsage` key).
    pub account_usage: Option<u32>,
}

/// The worker cap a lane's brief states on the children it may run: the settings key the width came
/// from (`task.width.<size>`) and the worker count that key gives. The lane may run that many
/// children at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidthCap {
    pub key: String,
    pub count: usize,
}

/// What one seat runs on under the settings of the machine that placed a lane: its model rows in order
/// and its thinking level. A placed lane carries one for every seat its placer loaded, so the lane and
/// the helpers it starts take these instead of what the machine that runs them sets for the seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleRoute {
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
}

/// The owning chat's approval journal a helper lane's held calls write their tickets to: the journal's
/// absolute directory and the chat's approval session id. A helper waits there for its verdict, so the
/// chat it was spawned from answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalTarget {
    pub dir: PathBuf,
    pub session: String,
}

/// One child a `task` call asks the daemon to run as a lane. `role` is the seat the lane resolves
/// its model and tools from, `parent` this chat's own lane id (absent at the root), and `write`
/// true when the seat may edit files. A write lane in a git repository gets its own worktree unless
/// it is `shared`, whatever its `cwd` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneSpawn {
    /// The level of the parent that spawned this lane, so the child's own level can never sit
    /// above it. `None` for a lane with no `task`-call parent, which caps at nothing.
    pub delegation: Option<frank_types::Delegation>, pub gate_handoff: bool,
    /// Whether the lane is a result check's box: its copy of the project, confined by the OS box, with its approvals
    /// asked by the box rules alone. Set only by the result check, which spawns the lane only when a box can run here.
    pub result_check: bool,
    /// The owning chat's approval journal the lane's held calls write to. `None` for a lane whose
    /// spawner has no chat to ask, which keeps its tickets in its own folder.
    pub approval_target: Option<ApprovalTarget>,
    /// The goal the daemon renders into the seat's launch brief, unless `verbatim` is set.
    pub task: String,
    /// True when `task` is the lane's text as it is: a client rendered the brief already, or a revived child's transcript holds it. False when `task` is the goal the daemon renders into the seat's launch brief when it admits the lane.
    pub verbatim: bool,
    pub role: Option<String>,
    pub parent: Option<String>,
    pub label: String,
    /// When the spawner decided this lane should run, in epoch milliseconds.
    /// `None` for a lane spawned with no queue (revive, or a path that does not
    /// know): the archive then records `queued_at_ms = started_ms`, so its wait
    /// reads 0 rather than unknown.
    pub queued_at_ms: Option<i64>,
    pub model: Option<String>, pub model_grants: BTreeMap<String, String>,
    /// The route of each seat, by seat, that the machine which placed the lane resolved. Empty for a
    /// spawn no other machine sent: the daemon then takes the routes of the lane it revives, else of
    /// its parent.
    pub role_routes: BTreeMap<String, RoleRoute>,
    /// The model chain the spawn's placer resolved: the spawn's model first, then the seat's rows.
    /// A placed lane walks it as its route. Empty for every other spawn, whose chat
    /// resolves its route from the seat it runs under.
    pub chain: Vec<String>,
    /// The thinking level the child runs at, from the `task` item's `effort`. `None` leaves the
    /// lane's chat to resolve it from the seat, then `defaultThinkingLevel`, and a resumed
    /// session keeps the level it saved.
    pub thinking: Option<ThinkingLevel>,
    /// The approval mode the spawn carries for the lane. `None` leaves the lane's chat to resolve
    /// it from its own settings, which is how a local task child and an operator spawn run.
    pub approval_mode: Option<frank_types::ApprovalMode>,
    /// The priority level the lane's build-slot calls run at, exported to its shell as `BUILD_PRIORITY`.
    /// One of the `[priority.<level>]` names; `None` sets no `BUILD_PRIORITY`.
    pub priority: Option<String>,
    pub write: bool,
    pub cwd: Option<PathBuf>,
    /// The `task` caller's directory, whose hub a lane with no parent lane works on. `None` for a
    /// lane no `task` call spawned or revived.
    pub hub_cwd: Option<PathBuf>,
    /// The id the spawning `task` call gave this child on its hub. The lane's tools answer to it,
    /// so the parent that registered the child reads the child's mail. `None` for a lane no `task`
    /// call spawned.
    pub agent: Option<String>,
    /// The calling session's id, and the number of that session's lanes allowed to run at once.
    /// The id also names whose journal the lane's calls are indexed under: the `task` call that
    /// spawned the lane copies them there as `<session id>#<agent>`.
    pub concurrency: Option<(String, usize)>,
    /// The directory the lane's session file is written in: the calling session's file path without
    /// its `.jsonl`. `None` for a lane no session called, which saves under the project's session
    /// directory as a root chat does.
    pub transcripts: Option<PathBuf>,
    /// The session file the lane resumes instead of starting an empty one. A revived child runs on
    /// its own saved session, so the new run carries the history it had.
    pub resume: Option<PathBuf>,
    /// The parent session whose board the child acts on. `None` for a lane no session called, which
    /// acts on a board of its own.
    pub board: Option<String>,
    /// The profile the spawning session runs when it pinned one over `activeProfile`, so the lane
    /// builds under the same profile. `None` lets the lane read `activeProfile` as it builds.
    pub profile: Option<String>,
    /// The peer machine that runs the lane, from the `task` item's `machine`. `None` runs it on the
    /// daemon's own machine. A machine that cannot be reached refuses the spawn rather than
    /// running the lane here.
    pub machine: Option<String>,
    /// The `context` the spawning `task` call shares with every item of its batch, rendered into
    /// the child's system prompt as its `§ Context` section.
    pub context: Option<String>,
    /// The delegable slot's scope from the task item's solutionSpace. None renders `delegable: none`, except for a child that may spawn with a width line, which gets no delegable line.
    pub delegable: Option<String>,
    /// The width: line the child's brief carries, from the item's width. None for a seat that cannot spawn children, and for a lane no task call spawned.
    pub width: Option<String>,
    /// The cap this lane's own brief states on the children it may run. None for a lane whose brief
    /// states no width, which the daemon reads as task.width.med.
    pub width_cap: Option<WidthCap>,
    /// The reviewers: line the child's brief carries, from the item's reviewers or task.panels.reviewer. None when the list is empty, for a seat with no task tool, and for a lane no task call spawned.
    pub reviewers: Option<String>,
    /// Run in a private git worktree on `frank/lane/<id>`. Forces a worktree for a write lane even when
    /// `shared` is set. A write lane in a git repository already gets one unless `shared`, so this
    /// matters only with `shared` set.
    pub isolated: bool,
    /// Edit the `cwd` checkout directly instead of the worktree a write lane otherwise gets. `isolated`
    /// wins over this. A lane that starts at a commit or resumes a worktree lane's session always gets a
    /// worktree.
    pub shared: bool,
    /// The tool ceiling the spawning run carries. `None` when the spawning run named no tool flag, so the child keeps its own tool list. `Some` is the spawning run's final built-in tool list (`--tools`, `--exclude-tools`, `--no-tools`, `--no-builtin-tools` already applied), and the child is offered only names that are also in it.
    pub tools: Option<Vec<String>>,
    /// The caps the lane runs under, from the `task` item's `budget` or `frank lane spawn --budget`.
    /// The daemon clamps each axis to what the lane's ancestors have left, and a spent cap ends the
    /// lane in state `budget`.
    pub budget: SpawnBudget,
    /// The head this lane reviews or verifies, when the spawning call named one. `None` for every
    /// other spawn, so a second launch on the same head with the same model can be refused while
    /// this lane is still running.
    pub review_head: Option<String>,
    /// The revive this spawn is: the settled lane it continues and who revived it. `None` on every
    /// other spawn.
    pub revive: Option<Revive>,
    /// Where the lane's reports go: a session id the hub knows, or a file path. `None` sends each
    /// report to the lane's usual owner.
    pub report_to: Option<String>,
    /// The trust choice of the `frank lane spawn` that asked for the lane: `Some(true)` for `--approve`,
    /// `Some(false)` for `--no-approve`, `None` for neither. The lane's settings load under it. `None` for
    /// every other spawn, a `task` child included.
    pub trust: Option<bool>,
}

/// The error a lane settles with when it stops without calling yield after its last nudge.
pub const ENDED_WITHOUT_YIELD: &str = "ended without a yield";

/// The error a read-only seat settles with when it stops without calling yield but left a
/// non-empty last assistant message: that message is kept as the lane's result.
pub const ENDED_WITHOUT_YIELD_REPORT_KEPT: &str = "ended without a yield; read-only report kept";

/// The seats whose lanes produce a report and are granted no write tool, so a stop without a
/// yield still gave its result in its last assistant message.
pub const READ_ONLY_SEATS: &[&str] = &[
    "explorer",
    "researcher",
    "reviewer",
    "watcher",
    "diagnose",
    "docs-keeper",
];

/// Whether `seat` is a read-only seat (`READ_ONLY_SEATS`).
pub fn is_read_only_seat(seat: &str) -> bool {
    READ_ONLY_SEATS.contains(&seat)
}

/// The error a lane that stopped without calling yield settles with. A read-only seat
/// (`is_read_only_seat`) whose last assistant message is non-empty keeps that message as its
/// result and settles with `ENDED_WITHOUT_YIELD_REPORT_KEPT`; every other seat, and a read-only
/// seat with no text, keeps `ENDED_WITHOUT_YIELD`. Both markers count as an unfinished end in
/// `is_unfinished_end`, so the task result still shows the kept text under the reason line.
pub fn ended_without_yield_error(seat: &str, last_text: Option<&str>) -> &'static str {
    if is_read_only_seat(seat) && last_text.is_some_and(|text| !text.trim().is_empty()) {
        ENDED_WITHOUT_YIELD_REPORT_KEPT
    } else {
        ENDED_WITHOUT_YIELD
    }
}

/// How the last reply of a lane stopped at its length limit: the output and thinking token counts it carried, when
/// known. `Accum` keeps the one the lane's last reply set, so a missing hand-in's error can say why the reply ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LengthCut {
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
}

/// The fixed start of the note `length_cut_note` writes. `without_length_cut` reads a note back by it.
const LENGTH_CUT_PREFIX: &str = "the reply stopped at its length limit";

/// The note a length-cut reply puts before a missing hand-in's error: `the reply stopped at its length limit`, then
/// the counts it carried, when known.
pub fn length_cut_note(cut: &LengthCut) -> String {
    let counts = match (cut.output, cut.reasoning) {
        (Some(output), Some(reasoning)) => {
            format!(" after {output} output tokens, {reasoning} of them thinking")
        }
        (Some(output), None) => format!(" after {output} output tokens"),
        (None, Some(reasoning)) => format!(" after {reasoning} thinking tokens"),
        (None, None) => String::new(),
    };
    format!("{LENGTH_CUT_PREFIX}{counts}")
}

/// `reason` with the length note before it (`note; reason`) when the last reply stopped at its length limit, else
/// `reason` unchanged.
pub fn with_length_cut(cut: Option<&LengthCut>, reason: &str) -> String {
    match cut {
        Some(cut) => {
            let note = length_cut_note(cut);
            format!("{note}; {reason}")
        }
        None => reason.to_owned(),
    }
}

/// `error` without the length note `with_length_cut` put in front of it, so every classifier reads the words it reads
/// with no note. `error` unchanged when it has none.
pub fn without_length_cut(error: &str) -> &str {
    if error.starts_with(LENGTH_CUT_PREFIX) {
        error.split_once("; ").map_or(error, |(_, reason)| reason)
    } else {
        error
    }
}

/// The error is `stopped with N todo items open: <item>; <item>`, where N counts the items the lane owes: its
/// open ones, and the dropped or blocked ones no one else checked, each with that state and its reason. The
/// count leads, so a lane row that clips the line still holds what `is_unfinished_end` reads.
const OPEN_TODOS_PREFIX: &str = "stopped with ";
const OPEN_TODOS_SUFFIX: &str = " todo items open";

/// The error a lane settles with when it stops or hands in still owing the todo items `open` after
/// `todo.remindersMax` is spent. One line: the line breaks and runs of spaces in an item become one space.
pub fn open_todos_error(open: &[String]) -> String {
    let items: Vec<String> = open
        .iter()
        .map(|item| item.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    format!("{OPEN_TODOS_PREFIX}{}{OPEN_TODOS_SUFFIX}: {}", open.len(), items.join("; "))
}

/// The error a lane settles with when its brief names a playbook and it stops or hands in with no todo
/// list after `todo.remindersMax` is spent.
pub const NO_TODO_LIST: &str = "never wrote its todo list, though its brief names a playbook";

/// An unfinished end is a stop without a yield (with or without a kept read-only report), or an end with
/// todo items open or with no todo list where the brief asks for one. Such a lane keeps the report it handed
/// in, or else its last text, as its report: the task result shows that text under the reason line. The mail
/// of a lane that handed in carries both; any other's is only the stopped-jobs notice. The task result and the
/// lane settle both read this one predicate.
pub fn is_unfinished_end(error: &str) -> bool {
    let error = without_length_cut(error);
    error == ENDED_WITHOUT_YIELD
        || error == ENDED_WITHOUT_YIELD_REPORT_KEPT
        || error == NO_TODO_LIST
        || error
            .strip_prefix(OPEN_TODOS_PREFIX)
            .and_then(|rest| rest.split_once(OPEN_TODOS_SUFFIX))
            .is_some_and(|(count, _)| count.parse::<usize>().is_ok())
}

/// What a finished lane reports back to the `task` call that spawned it.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneReport {
    pub lane: String,
    pub model: Option<String>,
    pub state: LaneState,
    /// Result text. A completed lane that yielded a string `report` stores that string.
    /// A budget lane keeps its last assistant text. A failed or cancelled lane leaves this empty.
    pub output: Option<String>,
    pub error: Option<String>,
    pub tokens: Option<u64>,
    pub cost_micros: Option<u64>,
    /// Assistant messages the lane produced.
    pub turns: Option<u64>,
    /// Tool calls the lane started.
    pub tools: Option<u64>,
    /// The last tool call the lane started.
    pub last_tool: Option<LaneTool>,
    /// The object the lane's `yield` submitted.
    pub data: Option<serde_json::Value>,
    /// The model calls the lane made, for the parent session's journal.
    pub calls: Vec<frank_types::Call>,
    /// The lane's session file.
    pub transcript: Option<PathBuf>,
    /// Whether the lane may commit: the write grant its row holds. A `READY <sha>` result is a
    /// landing claim only from such a lane.
    pub write: bool,
}

/// The `explanation` of a yield that has no `report`. A reviewer seat's yield keeps its verdict there,
/// the explanation's last line being the `VERDICT:` line (roles/reviewer/agent.md), so that text is the
/// lane's result. `None` when the yield has a `report` or no explanation text.
pub fn yield_explanation(data: &Option<serde_json::Value>) -> Option<String> {
    let data = data.as_ref()?;
    if data
        .get("report")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
    {
        return None;
    }
    data.get("explanation")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// What a lane has done so far, read off its row while it runs. `model` is the one the daemon
/// resolved when it admitted the lane. `transcript` is its session file, `None` until the lane's
/// chat is built. `action` is the daemon lane row's last lifecycle word and `tokens` its live
/// token count. `state` is the daemon's lane state, the same word `frank lane list` prints.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneProgress {
    pub model: Option<String>,
    pub turns: u64,
    pub tools: u64,
    pub last_tool: Option<LaneTool>,
    pub transcript: Option<PathBuf>,
    pub action: Option<String>,
    pub tokens: Option<u64>,
    /// The daemon's lane state. A steer treats `Running` as live. `Unknown` is not settled.
    pub state: LaneState,
    /// The lane's own stalled flag (`lanes.stallSecs`): `stalled` on its row without the mark a parent's
    /// blocked wait sets. A `task` wait returns a waited child on it, so a child blocked on its own children
    /// is never handed back to its parent.
    pub stalled: bool,
    /// Unix milliseconds the lane's open model request was sent (`LaneRow.inflight_since`). Absent when
    /// no request is open, and on a row an older daemon wrote. A `task` wait uses it to tell a helper
    /// thinking on a live request from one with no sign of life, without a second read.
    pub inflight_since: Option<u64>,
    /// Unix milliseconds the oldest tool call executing now started (`LaneRow.tool_since`). Absent
    /// when no tool call is in flight, and on a row an older daemon wrote. `last_tool` stays after a
    /// call ends, so a `task` wait needs this to name a live tool truthfully.
    pub tool_since: Option<u64>,
    /// The live tool call whose start is `tool_since` (`LaneRow.active_tool`), not the sticky `last_tool`.
    pub active_tool: Option<LaneTool>,
    /// The daemon's activity word for the lane (`LaneActivity::word`), such as `queued` or `gate q`
    /// for a lane waiting for a build place, or `helper` for one waiting on its own children.
    /// Absent on a row an older daemon wrote.
    pub activity_word: Option<String>,
    /// The lane that continues this one, when a revive or a resume made one. A `task` wait follows it
    /// before it reads a settled child, so a child revived by its operator or the daemon is waited on
    /// on its newest lane.
    pub successor: Option<String>,
}

/// One lane a spawner currently has running, for a cross-session running check: the same-head,
/// same-model refusal reads these so it counts a reviewer another session launched, not only its
/// own children. `review_head` is empty on a lane that reviews or verifies no head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningLane {
    pub lane: String,
    pub seat: String,
    pub model: String,
    pub review_head: String,
}

#[path = "children_error.rs"]
mod children_error;
pub use children_error::LaneSpawnError;

pub use crate::revive::{Reviver, Revive};

/// A spawned lane: its id, and where the daemon placed it (`placed=<machine or local> why=...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedLane {
    pub lane: String,
    pub placed: String,
}

/// The daemon lane runner a `task` call spawns its children on. `frank-tools-lanes`, whose `task` tool calls this, has no `frank-rpc` edge,
/// so the trait lives here and the wire client implements it: the print, rpc and chat
/// modes hand in `frank_rpc::lane_client`, and the daemon hands in its own lane runtime, so no
/// mode runs a child in-process.
pub trait LaneSpawner {
    /// Ask for a lane and return its id and placement. The lane runs without this caller waiting on it.
    fn spawn(&self, request: LaneSpawn) -> Result<SpawnedLane, LaneSpawnError>;

    /// Follow `lane` until it reaches a terminal state. A restarted daemon's row is followed by
    /// the same call, so a re-attach is the client's own business.
    fn follow<'a>(
        &'a self,
        lane: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<LaneReport, String>> + 'a>>;

    /// What `lane` has done so far, without waiting for it to end. `None` when the daemon does not
    /// answer or no longer holds the lane.
    fn progress(&self, lane: &str) -> Option<LaneProgress>;

    /// What each of `lanes` has done so far, in the order asked. A spawner that reaches a daemon answers them
    /// from one read; the default asks `progress` for each lane.
    fn progress_all(&self, lanes: &[&str]) -> Vec<Option<LaneProgress>> {
        lanes.iter().map(|lane| self.progress(lane)).collect()
    }

    /// Every lane this spawner currently has running. The default answers none, for a spawner
    /// with no running lanes to name; a spawner that reaches a daemon lists its live lanes.
    fn running_lanes(&self) -> Vec<RunningLane> {
        Vec::new()
    }

    /// The calling lane's `(running children, width)` by the spawn check's own rules, `None` when the
    /// caller is no lane, has no free slot or may start no child now.
    fn free_width(&self) -> Option<(usize, usize)> {
        None
    }

    /// The route the calling lane carries for `seat` from the machine that placed it, which a child on
    /// that seat runs. `None` when it carries none: the child then resolves the seat's own settings.
    fn role_route(&self, _seat: &str) -> Option<RoleRoute> {
        None
    }

    /// Every lane running as `(lane id, label)`, with no `review_head` filter; none by default.
    fn running_lane_labels(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Whether `lane` is a mirror of a lane another machine runs, so a message to it must be steered
    /// to that machine. `false` by default, for a spawner with no placement to read.
    fn placed_remotely(&self, _lane: &str) -> bool {
        false
    }

    /// The lane store write failure count now. A caller takes it before its spawn and passes it to
    /// [`LaneSpawner::persisted`]; the default has no writes, so 0.
    fn write_mark(&self) -> u64 {
        0
    }

    /// Resolves once the lane writes this spawner has queued are stored: `Err` when a write of one of
    /// `lanes` failed after `mark`. A spawn that answers its id before its row is written awaits this before the id is acknowledged.
    fn persisted(&self, _mark: u64, _lanes: &[String]) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Cancel `lane`'s run. A lane already terminal is left alone. `session` names the session asking,
    /// so a lane another session owns is refused; `None` cancels it regardless of owner.
    fn cancel(&self, lane: &str, session: Option<&str>) -> Result<(), String>;

    /// Send `text` into `lane`'s running conversation.
    fn send(&self, lane: &str, text: &str) -> Result<(), String>;

    /// Replace the `heading` section (a full heading line, e.g. `# Target`) of the brief `lane` runs
    /// under with `text`, so its next model round sees the corrected brief. Returns the one line the
    /// parent reads back.
    fn amend(&self, lane: &str, heading: &str, text: &str) -> Result<String, String>;

    /// Where this spawner's chat reaches the board its lanes act on. A spawner that runs its lanes
    /// in this process answers with the in-process board; one that reaches a daemon over the wire
    /// answers with the daemon's. `None` for a spawner with no board behind it.
    fn board(&self) -> Option<Rc<dyn crate::board::BoardLink>> {
        None
    }

    /// Whether `provider` is down, so a relayed panel prefers a member on another provider. The default
    /// answers false, for a spawner with no provider health to read.
    fn provider_down(&self, _provider: &str) -> bool {
        false
    }
}
