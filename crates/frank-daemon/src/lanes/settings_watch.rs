//! The settings watch the daemon's seat tick runs. A settings reload records the keys a hand edit
//! changed in the change log, and a `user` row another writer logged shows as a notice in every
//! interactive chat. The reads and the appends run on a blocking thread.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use frank_runtime::generation::Generation;
use frank_settings::changes::{self, ChangeRow, Notice};
use frank_settings::chat::{ChatSettings, TimestampZone};

use crate::registry::Registry;

/// The change log under the agent dir.
const LOG: &str = "data/settings-changes.tsv";

/// The log's size and modification time, read before the log is read so a row appended during the
/// read is read again on the next pass.
type Stamp = Option<(u64, Option<SystemTime>)>;

/// The row ids already seen and the log stamp they were read at.
struct Seen {
    ids: BTreeSet<String>,
    stamp: Stamp,
}

/// The rows a read found new: the notices to show, and the ids and stamp to mark seen once shown.
struct Fresh {
    notices: Vec<Notice>,
    ids: Vec<String>,
    stamp: Stamp,
}

/// The state a settings watch keeps between seat ticks, shared with the blocking threads.
pub(crate) struct Watch {
    agent_dir: PathBuf,
    /// The generation the last settings reload installed. The next reload diffs against it.
    baseline: Mutex<Option<Arc<Generation>>>,
    seen: Mutex<Seen>,
    /// True while one notice check runs on a blocking thread, so a tick during it starts no second one.
    busy: Mutex<bool>,
}

impl Watch {
    /// A watch for `agent_dir` whose seen rows are the ones the log holds now, so rows written before
    /// the daemon started do not show as notices.
    pub(crate) fn new(agent_dir: &Path) -> Self {
        let stamp = stamp(&agent_dir.join(LOG));
        let ids = match changes::read_changes(agent_dir, usize::MAX, None) {
            Ok(rows) => rows.into_iter().map(|row| row.id).collect(),
            Err(error) => {
                eprintln!("frank-daemon: reading the settings change log: {error:#}");
                BTreeSet::new()
            }
        };
        Self {
            agent_dir: agent_dir.to_path_buf(),
            baseline: Mutex::new(None),
            seen: Mutex::new(Seen { ids, stamp }),
            busy: Mutex::new(false),
        }
    }

    /// Records the keys a reload from `source` to `next` changed that no writer logged, against the
    /// file that sets each. `source` is the generation the reload started from, used until a reload
    /// has run in this process.
    pub(crate) fn record_reload(&self, source: &Arc<Generation>, next: &Arc<Generation>) {
        let before = lock(&self.baseline)
            .replace(Arc::clone(next))
            .unwrap_or_else(|| Arc::clone(source));
        let mut keys = frank_settings::Loaded::changed_keys(&before.setup.loaded, &next.setup.loaded);
        let old = before.setup.loaded.leaves();
        let new = next.setup.loaded.leaves();
        keys.extend(old.keys().filter(|key| !new.contains_key(*key)).cloned());
        if keys.is_empty() {
            return;
        }
        let global = self.agent_dir.join(frank_settings::FILE);
        let changed: Vec<(String, String)> = keys
            .into_iter()
            .map(|key| {
                let file = next.setup.loaded.source(&key).unwrap_or(global.as_path()).display().to_string();
                (key, file)
            })
            .collect();
        if let Err(error) = changes::record_unlogged(&self.agent_dir, &changed) {
            eprintln!("frank-daemon: recording the settings change: {error:#}");
        }
    }

    /// The notices for the `user` rows the log gained since the last delivery. The log is read only
    /// when its stamp moved. Nothing is marked seen here: `mark_seen` runs once the notices are shown.
    /// The notices show local time when `local`, else UTC.
    fn fresh_notices(&self, local: bool) -> anyhow::Result<Fresh> {
        let log = self.agent_dir.join(LOG);
        let now = stamp(&log);
        if lock(&self.seen).stamp == now {
            return Ok(Fresh { notices: Vec::new(), ids: Vec::new(), stamp: now });
        }
        let rows = changes::read_changes(&self.agent_dir, usize::MAX, None)?;
        let seen = lock(&self.seen);
        let fresh: Vec<ChangeRow> = rows.into_iter().filter(|row| !seen.ids.contains(&row.id)).collect();
        let ids = fresh.iter().map(|row| row.id.clone()).collect();
        let users: Vec<ChangeRow> = fresh
            .into_iter()
            .filter(|row| row.who == "user" || row.who.starts_with("user ") || row.who.starts_with("inbox answer "))
            .collect();
        Ok(Fresh { notices: changes::notices(&users, local), ids, stamp: now })
    }

    /// Marks the rows of `fresh` seen, so a later read does not show them again.
    fn mark_seen(&self, fresh: &Fresh) {
        let mut seen = lock(&self.seen);
        seen.ids.extend(fresh.ids.iter().cloned());
        seen.stamp = fresh.stamp;
    }
}

/// One seat tick's settings watch: reads the notices on a blocking thread, then shows each in every
/// loaded chat on this thread and marks the rows seen.
pub(crate) fn tick(watch: &Arc<Watch>, registry: &Rc<Registry>) {
    {
        let mut busy = lock(&watch.busy);
        if *busy {
            return;
        }
        *busy = true;
    }
    let watch = Arc::clone(watch);
    let registry = Rc::clone(registry);
    crate::slow_step::spawn_named("settings_notices", async move {
        let reader = Arc::clone(&watch);
        let local = local_zone(&registry);
        match tokio::task::spawn_blocking(move || reader.fresh_notices(local)).await {
            Ok(Ok(fresh)) => {
                deliver(&registry, &fresh.notices);
                watch.mark_seen(&fresh);
            }
            Ok(Err(error)) => eprintln!("frank-daemon: reading the settings change log: {error:#}"),
            Err(error) => eprintln!("frank-daemon: settings notice read failed: {error}"),
        }
        *lock(&watch.busy) = false;
    });
}

/// Whether `chat.timestampZone` is `local` in the generation the seat refresh keeps, so an edit counts
/// without a restart. The daemon's start settings answer when no generation is held.
fn local_zone(registry: &Registry) -> bool {
    let lanes = registry.lanes();
    let held = lanes.held_generation();
    let settings = held.as_deref().map_or_else(|| lanes.settings(), Generation::settings);
    settings.get::<ChatSettings>().timestamp_zone == TimestampZone::Local
}

/// Queues each notice on every loaded chat. A notice that names a chat (`chat-model` changes) goes
/// only to that chat; a notice with no chat goes to every chat. The chat keeps the queue until its
/// next turn, so no interactive client needs to be attached. An entry with no loaded chat handle
/// cannot be reached, so it is skipped here.
fn deliver(registry: &Registry, notices: &[Notice]) {
    if notices.is_empty() {
        return;
    }
    for entry in registry.held_unordered() {
        let Some(chat) = entry.chat() else {
            continue;
        };
        for notice in notices {
            if let Some(id) = &notice.chat {
                if chat.session_id().as_deref() != Some(id.as_str()) {
                    continue;
                }
            }
            chat.push_settings_notice(notice.line.clone(), notice.model_note.clone());
        }
    }
}

fn stamp(log: &Path) -> Stamp {
    let meta = std::fs::metadata(log).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
