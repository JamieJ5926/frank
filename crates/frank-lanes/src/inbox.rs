//! The decision inbox service (an earlier issue, layer 1): one process-wide list of the items a session or
//! a lane raised for the user. An item is deduped by key while open, answered, defaulted when its
//! decision time passes, dismissed, and pruned once it has been settled for a while. It also holds the
//! pending `frank inbox remind` reminders, each removed by the same write that posts its item.
//!
//! The item rules live in `frank_types::inbox`. This module holds the list, the claims that stop an
//! expiry racing an answer, and the store the daemon attaches. Every change is written to the store
//! before it is kept in memory, so a failed write changes nothing.
//!
//! Delivery of an answer is the daemon's job and happens before [`InboxService::answer`] is called.

use std::collections::btree_map::Values;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use frank_types::inbox::{InboxItem, InboxState, NewItem};
use serde::{Deserialize, Serialize};

/// The two numbers the service reads from settings: the decision time an item gets when its poster
/// names none, and how many days a settled item is kept before it is pruned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxPolicy {
    pub default_decide_by_secs: u64,
    pub keep_answered_days: u64,
}

/// A reminder waiting for its time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    pub id: u64,
    pub due_ms: u64,
    pub text: String,
}

/// The whole inbox as a store writes it: every item, the pending reminders, and the id counter, which
/// never goes back so an id is not reused after its item is pruned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub next: u64,
    pub items: Vec<InboxItem>,
    #[serde(default)]
    pub reminders: Vec<Reminder>,
}

/// Where the inbox persists. The daemon attaches one at start.
pub trait InboxStore: Send + Sync {
    fn load(&self) -> Result<Saved, String>;
    fn save(&self, next: u64, items: &[&InboxItem], reminders: &[Reminder]) -> Result<(), String>;
}

/// The answer to a post: the item, and whether this post created it. A post whose key matches an
/// open item returns that item with `created` false.
#[derive(Debug, Clone, PartialEq)]
pub struct Posted {
    pub item: InboxItem,
    pub created: bool,
}

struct State {
    items: BTreeMap<String, InboxItem>,
    next: u64,
    reminders: Vec<Reminder>,
    store: Option<Arc<dyn InboxStore>>,
    policy: InboxPolicy,
    claimed: HashSet<String>,
}

/// A copy of the state a writer changes and saves before committing it.
struct Snapshot {
    items: BTreeMap<String, InboxItem>,
    next: u64,
    reminders: Vec<Reminder>,
    store: Option<Arc<dyn InboxStore>>,
    policy: InboxPolicy,
    claimed: HashSet<String>,
}

/// The inbox of the process. Writers are serialised by `writing`, and the state lock is held only to
/// copy the state or commit a saved change, never across a store write.
pub struct InboxService {
    writing: Mutex<()>,
    state: Mutex<State>,
}

/// A claim on one open item while it is being answered. Expiry skips a claimed item, and a second
/// claim on the same id is refused until this one drops.
pub struct Claim<'a> {
    service: &'a InboxService,
    id: String,
}

impl Claim<'_> {
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        lock(&self.service.state).claimed.remove(&self.id);
    }
}

impl Default for InboxService {
    fn default() -> Self {
        Self::new()
    }
}

impl InboxService {
    /// An inbox with no store attached, for tests.
    pub fn new() -> Self {
        Self {
            writing: Mutex::new(()),
            state: Mutex::new(State {
                items: BTreeMap::new(),
                next: 0,
                reminders: Vec::new(),
                store: None,
                policy: InboxPolicy::default(),
                claimed: HashSet::new(),
            }),
        }
    }

    /// Runs one change against a copy of the state, saves the copy, and commits it only when the store
    /// accepts it. The state lock is held for the copy and the commit only, never across the store write,
    /// so a reader on another thread does not wait on disk I/O. Writers are serialised by `writing`.
    fn write<T>(&self, plan: impl FnOnce(&mut Snapshot) -> Result<T, String>) -> Result<T, String> {
        let _writing = lock(&self.writing);
        let mut snapshot = {
            let state = lock(&self.state);
            Snapshot {
                items: state.items.clone(),
                next: state.next,
                reminders: state.reminders.clone(),
                store: state.store.clone(),
                policy: state.policy.clone(),
                claimed: state.claimed.clone(),
            }
        };
        let out = plan(&mut snapshot)?;
        let unchanged = {
            let state = lock(&self.state);
            state.next == snapshot.next
                && state.items == snapshot.items
                && state.reminders == snapshot.reminders
        };
        if !unchanged {
            if let Some(store) = &snapshot.store {
                let items: Vec<&InboxItem> = snapshot.items.values().collect();
                store.save(snapshot.next, &items, &snapshot.reminders)?;
            }
        }
        let mut state = lock(&self.state);
        state.items = snapshot.items;
        state.next = snapshot.next;
        state.reminders = snapshot.reminders;
        Ok(out)
    }

    /// Attach the store and take what it holds in place of the items in memory. A store that fails
    /// to load fails the attach and leaves the inbox as it was.
    pub fn attach(&self, store: Box<dyn InboxStore>, policy: InboxPolicy) -> Result<(), String> {
        let _writing = lock(&self.writing);
        let saved = store.load()?;
        let numbered = |id: &str| id.strip_prefix('i').and_then(|n| n.parse::<u64>().ok());
        if let Some(item) = saved
            .items
            .iter()
            .find(|item| numbered(&item.id).is_some_and(|number| number >= saved.next))
        {
            return Err(format!(
                "inbox counter {} is at or below item {}",
                saved.next, item.id
            ));
        }
        let mut state = lock(&self.state);
        state.items = saved
            .items
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect();
        state.next = saved.next;
        state.reminders = saved.reminders;
        state.policy = policy;
        state.store = Some(Arc::from(store));
        Ok(())
    }

    /// Whether any item is open. The daemon's idle arm reads this to pick its tick period.
    pub fn has_open(&self) -> bool {
        lock(&self.state).items.values().any(|item| item.is_open())
    }

    /// Adds an item, or returns the open item that has its key. Ids count up from `i0` and are not
    /// reused.
    pub fn post(&self, new: NewItem, now: u64) -> Result<Posted, String> {
        self.write(move |s| {
            if let Some(key) = &new.key {
                let open = s
                    .items
                    .values()
                    .find(|item| item.is_open() && item.key.as_deref() == Some(key.as_str()));
                if let Some(open) = open {
                    return Ok(Posted {
                        item: open.clone(),
                        created: false,
                    });
                }
            }
            Ok(Posted {
                item: insert_item(s, new, now)?,
                created: true,
            })
        })
    }

    /// The pending reminders.
    pub fn reminders(&self) -> Vec<Reminder> {
        lock(&self.state).reminders.clone()
    }

    /// Adds a pending reminder. Its id is one above the highest pending id, or 0.
    pub fn add_reminder(&self, due_ms: u64, text: String) -> Result<Reminder, String> {
        self.write(move |s| {
            let id = s
                .reminders
                .iter()
                .map(|reminder| reminder.id)
                .max()
                .map_or(0, |id| id + 1);
            let reminder = Reminder { id, due_ms, text };
            s.reminders.push(reminder.clone());
            Ok(reminder)
        })
    }

    /// Removes the pending reminder `id` and adds its item in one write, so it arrives exactly once.
    /// Returns false, and adds nothing, when no pending reminder has that id.
    pub fn fire_reminder(&self, id: u64, new: NewItem, now: u64) -> Result<bool, String> {
        self.write(move |s| {
            let Some(at) = s.reminders.iter().position(|reminder| reminder.id == id) else {
                return Ok(false);
            };
            s.reminders.remove(at);
            insert_item(s, new, now)?;
            Ok(true)
        })
    }

    /// The open items, or every item when `all` is set.
    pub fn list(&self, all: bool) -> Vec<InboxItem> {
        lock(&self.state)
            .items
            .values()
            .filter(|item| all || item.is_open())
            .cloned()
            .collect()
    }

    /// Runs `read` over every item, borrowed, in the order `list` returns them. The state lock is
    /// held until it returns, so `read` must not call back into the inbox.
    pub fn read_all<T>(&self, read: impl FnOnce(Values<'_, String, InboxItem>) -> T) -> T {
        read(lock(&self.state).items.values())
    }

    pub fn get(&self, id: &str) -> Option<InboxItem> {
        lock(&self.state).items.get(id).cloned()
    }

    /// Claims an open item to answer it. The claim drops with the returned guard.
    pub fn claim(&self, id: &str) -> Result<Claim<'_>, String> {
        let _writing = lock(&self.writing);
        let mut state = lock(&self.state);
        let item = state
            .items
            .get(id)
            .ok_or_else(|| format!("no inbox item {id}"))?;
        if !item.is_open() {
            return Err(format!("inbox item {id} is not open"));
        }
        if !state.claimed.insert(id.to_owned()) {
            return Err(format!("inbox item {id} is already being answered"));
        }
        Ok(Claim {
            service: self,
            id: id.to_owned(),
        })
    }

    /// Records the user's answer to the item the claim holds.
    pub fn answer(&self, claim: &Claim<'_>, text: &str, now: u64) -> Result<InboxItem, String> {
        self.answer_with(claim, text, None, None, now)
    }

    /// Records the user's answer to the item the claim holds, with who closed it and why a
    /// recorded answer could not be delivered to its chat.
    pub fn answer_with(
        &self,
        claim: &Claim<'_>,
        text: &str,
        by: Option<&str>,
        undelivered: Option<&str>,
        now: u64,
    ) -> Result<InboxItem, String> {
        self.update(claim.id(), |item| item.answer_as(text, by, undelivered, now))
    }

    /// Marks the already answered item `id` as not delivered to its chat, for example the earlier
    /// answers of a multi-question call whose delivery failed when its last answer settled.
    pub fn mark_undelivered(&self, id: &str, why: &str) -> Result<InboxItem, String> {
        self.update_unclaimed(id, |item| {
            if item.is_open() {
                return Err("the item is not answered".to_owned());
            }
            item.undelivered = Some(why.to_owned());
            Ok(())
        })
    }

    /// Clears an earlier undelivered marker from an answered item once its call is delivered.
    pub fn clear_undelivered(&self, id: &str) -> Result<InboxItem, String> {
        self.update_unclaimed(id, |item| {
            item.undelivered = None;
            Ok(())
        })
    }

    /// Reopens the answered item `id`, the undo of [`InboxService::answer`]. The effects the answer had
    /// on its session, lane or setting are not reversed here.
    pub fn reopen(&self, id: &str, now: u64) -> Result<InboxItem, String> {
        self.update_unclaimed(id, |item| item.reopen(now))
    }

    /// Makes the open item `id` urgent.
    pub fn raise(&self, id: &str) -> Result<(), String> {
        self.update_unclaimed(id, |item| {
            if !item.is_open() {
                return Err("the item is not open".to_owned());
            }
            item.urgent = true;
            Ok(())
        })
        .map(drop)
    }

    pub fn defer(&self, id: &str, secs: u64) -> Result<InboxItem, String> {
        self.update_unclaimed(id, |item| item.defer(secs))
    }

    pub fn dismiss(&self, id: &str, now: u64) -> Result<InboxItem, String> {
        self.update_unclaimed(id, |item| item.dismiss(now))
    }

    /// Defaults every unclaimed open item whose decision time has passed, and prunes the settled
    /// items older than the policy keeps. Returns the items this call defaulted. When the store
    /// refuses the write its error is returned and nothing changes, so the next call tries again.
    /// When nothing is due it returns without writing; that check does not take `writing`, so it can
    /// miss an item posted or unclaimed concurrently, which the next call picks up.
    pub fn expire(&self, now: u64) -> Result<Vec<InboxItem>, String> {
        let pending = {
            let state = lock(&self.state);
            state.items.values().any(|item| {
                is_due(item, &state.claimed, now)
                    || is_prunable(item, state.policy.keep_answered_days, now)
            })
        };
        if !pending {
            return Ok(Vec::new());
        }
        self.write(move |s| {
            let Snapshot {
                items,
                claimed,
                policy,
                ..
            } = &mut *s;
            let mut defaulted = Vec::new();
            for item in items.values_mut() {
                if is_due(item, claimed, now) {
                    item.expire(now);
                    defaulted.push(item.clone());
                }
            }
            let settled_ids: Vec<String> = items
                .values()
                .filter(|item| is_prunable(item, policy.keep_answered_days, now))
                .map(|item| item.id.clone())
                .collect();
            let pruned: Vec<InboxItem> = settled_ids
                .iter()
                .filter_map(|id| items.remove(id))
                .collect();
            if defaulted.is_empty() && pruned.is_empty() {
                return Ok(Vec::new());
            }
            Ok(defaulted)
        })
    }

    /// Applies one change to the item `id` and persists it.
    fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut InboxItem) -> Result<(), String>,
    ) -> Result<InboxItem, String> {
        self.write(move |s| apply_change(s, id, change))
    }

    /// Applies one change to the item `id` unless a claim holds it, and persists it.
    fn update_unclaimed(
        &self,
        id: &str,
        change: impl FnOnce(&mut InboxItem) -> Result<(), String>,
    ) -> Result<InboxItem, String> {
        self.write(move |s| {
            if s.claimed.contains(id) {
                return Err(format!("inbox item {id} is being answered"));
            }
            apply_change(s, id, change)
        })
    }
}

/// Adds `new` as an open item under the next id.
fn insert_item(state: &mut Snapshot, new: NewItem, now: u64) -> Result<InboxItem, String> {
    let id = format!("i{}", state.next);
    let item = InboxItem::new(id, new, now, state.policy.default_decide_by_secs)?;
    state.items.insert(item.id.clone(), item.clone());
    state.next += 1;
    Ok(item)
}

fn apply_change(
    state: &mut Snapshot,
    id: &str,
    change: impl FnOnce(&mut InboxItem) -> Result<(), String>,
) -> Result<InboxItem, String> {
    let mut changed = state
        .items
        .get(id)
        .cloned()
        .ok_or_else(|| format!("no inbox item {id}"))?;
    change(&mut changed)?;
    state.items.insert(id.to_owned(), changed.clone());
    Ok(changed)
}

/// Whether expiry defaults this item: open, past its decision time and not being answered.
fn is_due(item: &InboxItem, claimed: &HashSet<String>, now: u64) -> bool {
    item.is_open() && item.decide_by <= now && !claimed.contains(&item.id)
}

/// Whether expiry prunes this item: settled for at least the days the policy keeps.
fn is_prunable(item: &InboxItem, keep_answered_days: u64, now: u64) -> bool {
    let keep_ms = keep_answered_days.saturating_mul(86_400_000);
    answered_at(&item.state).is_some_and(|settled| settled.saturating_add(keep_ms) <= now)
}

fn answered_at(state: &InboxState) -> Option<u64> {
    match state {
        InboxState::Open => None,
        InboxState::Answered { answered_at, .. }
        | InboxState::Defaulted { answered_at, .. }
        | InboxState::Dismissed { answered_at } => Some(*answered_at),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The inbox of the process that hosts the sessions: under the daemon, every session it serves.
static SHARED: OnceLock<InboxService> = OnceLock::new();

pub fn shared() -> &'static InboxService {
    SHARED.get_or_init(InboxService::new)
}

