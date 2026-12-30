//! What a lane waiting for a slot has not sent to any model or machine yet, kept on disk so a
//! restart can start it again.
//!
//! A queued lane has a row and a folder but no session file, and only the daemon's memory holds its
//! brief. The file is written when the lane is queued, in `queued-lanes/<lane>.json` under the agent
//! directory, and stays while the lane runs because it also names the `task` group the lane counts
//! against, and the lane's `--report-to` target. It is removed when the lane settles, or, for a lane
//! held for its children, when that hold ends: until then it names no group. A start deletes what a
//! crash left. The daemon's event loop only reads these files: each change is a job on the lane files
//! writer, so it sees every change queued before it.
//!
//! Source: none (new code)

use frank_fs::durable_write::atomic_replace_private;
use frank_rpc::commands::spawn_lane::SpawnLaneRequest;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::group_slots::{GroupPermit, GroupSlots};
use super::*;
use crate::orch::registry::Lane;

const QUEUED_LANES: &str = "queued-lanes";

#[derive(Serialize, Deserialize)]
pub(super) struct Queued {
    /// The `task` call's group and its limit.
    pub group: Option<(String, usize)>,
    pub start: QueuedStart,
}

#[derive(Serialize, Deserialize)]
pub(super) enum QueuedStart {
    Local(Box<LocalStart>),
    Placed(Box<PlacedStart>),
    /// A new job waiting for room, not yet placed or started.
    Waiting(Box<WaitingStart>),
}

/// The parts of a reserved admission its row does not hold.
#[derive(Serialize, Deserialize)]
pub(super) struct WaitingStart {
    pub request: LaneSpawn,
    pub pin: Option<String>,
    pub replay_key: Option<String>,
    pub named: Option<String>,
    pub not_auto: Option<String>,
    pub parent_machine: Option<String>,
    pub for_load: bool,
    pub worktree_from: Option<String>,
    pub disk_floor_exempt: bool,
}

/// The parts of a local lane's job its row does not hold.
#[derive(Serialize, Deserialize)]
pub(super) struct LocalStart {
    pub task: String,
    pub thinking: Option<ThinkingLevel>,
    pub queued_at_ms: Option<i64>,
    pub transcripts: PathBuf,
    /// The session file a revive continues.
    pub resume: Option<PathBuf>,
    pub board_parent: String,
    pub context: Option<String>,
    pub delegation: Option<frank_types::Delegation>,
    pub lane_index: Option<String>,
}

/// The spawn a placed lane sends its machine once it has a slot.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PlacedStart {
    pub request: SpawnLaneRequest,
    /// The machine's checkout the base is pushed to before the spawn is sent.
    pub checkout: PathBuf,
    /// Set when `auto_place` picked the machine. A file saved without it has no way back here.
    #[serde(default)]
    pub home: Option<Home>,
}

/// What the request sent to the machine drops of the local spawn, which `remote/run_here.rs` needs to
/// run the lane here after a restart. The rest is in the request and on the lane's row.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Home {
    /// Before path translation. Older queued files kept only the wire text.
    pub task: Option<String>,
    pub context: Option<String>,
    pub agent: Option<String>,
    pub board: Option<String>,
    pub isolated: bool,
    pub shared: bool,
    /// The `--report-to` target as named: a file does not travel to the machine.
    pub report_to: Option<String>,
    pub approval_mode: Option<frank_types::ApprovalMode>,
    pub replay_key: Option<String>,
    pub disk_floor_exempt: bool,
}

/// A lane's place in its group's line, taken at a restart before any lane runs.
pub(super) enum Place {
    /// The lane ran before the restart, so it holds its permit again at once.
    Held(GroupPermit),
    /// The lane waits, behind the lanes queued before it.
    Waiting(JoinHandle<Result<GroupPermit, oneshot::error::RecvError>>),
}

/// The number of `lane-<n>`, which is the order the lanes were queued in.
fn lane_number(lane: &str) -> u64 {
    lane.rsplit('-')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX)
}

/// The saved start of `lane` in `dir`, the [`QUEUED_LANES`] folder.
fn start_file(dir: &Path, lane: &str) -> PathBuf {
    dir.join(format!("{lane}.json"))
}

fn read_start(path: &Path) -> Option<Queued> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("frank-daemon: {} not read: {error}", path.display());
            }
            return None;
        }
    };
    serde_json::from_slice(&bytes)
        .inspect_err(|error| eprintln!("frank-daemon: {} not read: {error}", path.display()))
        .ok()
}

/// Owner-only, and not flushed: a file a power loss empties only costs that lane its restart. Runs on
/// the lane files writer.
fn write_start(lane: &str, path: &Path, start: serde_json::Result<Vec<u8>>) {
    let written = start
        .map_err(anyhow::Error::from)
        .and_then(|bytes| atomic_replace_private(path, &bytes));
    if let Err(error) = written {
        eprintln!(
            "frank-daemon: lane {lane} brief not saved, so a restart cannot start it again: {error:#}"
        );
    }
}

impl LaneRuntime {
    fn queued_file(&self, lane: &str) -> PathBuf {
        start_file(&self.agent_dir().join(QUEUED_LANES), lane)
    }

    /// Queues the write. A caller awaits `lane_files::written` before the lane runs and before its
    /// spawn is answered, so both find the start on disk.
    pub(super) fn store_queued(&self, lane: &str, queued: &Queued) {
        let start = serde_json::to_vec(queued);
        let (name, path) = (lane.to_owned(), self.queued_file(lane));
        if lane_files::submit(move || write_start(&name, &path, start)).is_err() {
            eprintln!(
                "frank-daemon: lane {lane} brief not saved, so a restart cannot start it again: the lane files writer is gone"
            );
        }
    }

    pub(super) fn load_queued(&self, lane: &str) -> Option<Queued> {
        read_start(&self.queued_file(lane))
    }

    /// Writes a moved limit into every saved start of the group, so a restart keeps it also when the
    /// spawn that moved it was cancelled.
    pub(super) fn resave_limit(&self, group: &str, limit: usize) {
        let (moved, dir) = (group.to_owned(), self.agent_dir().join(QUEUED_LANES));
        let submitted = lane_files::submit(move || {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return;
            };
            for path in entries.flatten().map(|entry| entry.path()) {
                let Some(lane) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                let file = start_file(&dir, lane);
                let Some(mut queued) = read_start(&file) else {
                    continue;
                };
                if let Some((saved, old)) = &mut queued.group
                    && *saved == moved
                    && *old != limit
                {
                    *old = limit;
                    write_start(lane, &file, serde_json::to_vec(&queued));
                }
            }
        });
        if submitted.is_err() {
            eprintln!(
                "frank-daemon: limit {limit} of group {group} not saved, so a restart uses the old one: the lane files writer is gone"
            );
        }
    }

    /// The group slots of a lane `revive --batch` continues under its own id. Its settle removed its
    /// saved start, so one is saved again for the next restart.
    pub(super) fn rejoin_group(&self, session: String, job: &Job) -> Option<Arc<GroupSlots>> {
        let (slots, group) = self.group_slots(Some(self.continued_group(session)), true)?;
        self.store_queued(
            &job.lane,
            &Queued {
                group: Some(group),
                start: QueuedStart::Local(Box::new(LocalStart {
                    task: job.task.clone(),
                    thinking: job.thinking,
                    queued_at_ms: job.queued_at_ms,
                    transcripts: job.transcripts.clone(),
                    resume: job.resume.clone(),
                    board_parent: job.board_parent.clone(),
                    context: job.context.clone(),
                    delegation: job.delegation,
                    lane_index: job.lane_index.clone(),
                })),
            },
        );
        Some(slots)
    }

    /// The saved brief of a running local lane that never built its chat, so it sent no request.
    pub(super) fn queued_local(&self, row: &Lane) -> Option<LocalStart> {
        if row.state != LaneState::Running || row.remote.is_some() || row.transcript.is_some() {
            return None;
        }
        match self.load_queued(&row.id)?.start {
            QueuedStart::Local(start) => Some(*start),
            QueuedStart::Placed(_) | QueuedStart::Waiting(_) => None,
        }
    }

    /// Takes a place in each restored lane's group and returns `rows` in the order to launch them:
    /// the lanes that ran before the restart first, then the queued ones by lane number. A placed
    /// lane the mirrors hold takes its place here too, in the same line. No mirror has been polled
    /// yet, so none waits ahead of these.
    pub(super) fn restore_places(&self, rows: Vec<Lane>, held: &[Lane]) -> Vec<Lane> {
        self.forget_settled_queued(held);
        let placed: Vec<Lane> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|row| row.state == LaneState::Running && row.remote.is_some())
            .map(std::borrow::Cow::into_owned)
            .collect();
        let mut waiting = Vec::new();
        let (ran, mut queued): (Vec<Lane>, Vec<Lane>) =
            rows.into_iter().partition(|row| row.transcript.is_some());
        queued.sort_by_key(|row| lane_number(&row.id));
        // The newest spawn's limit holds: the saved starts, in the order their lanes were queued.
        let rows_saved = ran.iter().chain(&queued).chain(&placed);
        let mut saved: Vec<&str> = rows_saved.map(|row| row.id.as_str()).collect();
        saved.sort_by_key(|lane| lane_number(lane));
        // All read before any is applied, as a moved limit is written back to the files.
        let limits: Vec<_> = saved
            .into_iter()
            .filter_map(|lane| self.load_queued(lane)?.group)
            .collect();
        // Kept to the end of this function, so no group is dropped before its places are taken.
        let _groups: Vec<_> = limits
            .into_iter()
            .filter_map(|group| self.group_slots(Some(group), false))
            .collect();
        for row in &ran {
            self.hold_place(&row.id);
        }
        for row in placed {
            let sent = row
                .remote
                .as_ref()
                .is_some_and(|remote| remote.row.lane.is_some())
                || self.load_spawn(&row.id).is_some();
            if sent {
                self.hold_place(&row.id);
            } else {
                waiting.push(row.id);
            }
        }
        waiting.extend(queued.iter().map(|row| row.id.clone()));
        waiting.sort_by_key(|lane| lane_number(lane));
        for lane in waiting {
            if let Some(slots) = self.queued_group(&lane) {
                let place = crate::slow_step::spawn_named("queued_place", slots.acquire());
                self.restored_places
                    .borrow_mut()
                    .insert(lane, Place::Waiting(place));
            }
        }
        ran.into_iter().chain(queued).collect()
    }

    /// The group slots of the lane's saved start. A saved limit never replaces a newer spawn's.
    pub(super) fn queued_group(&self, lane: &str) -> Option<Arc<GroupSlots>> {
        Some(self.join_group(self.load_queued(lane)?.group?))
    }

    fn hold_place(&self, lane: &str) {
        if let Some(slots) = self.queued_group(lane) {
            self.restored_places
                .borrow_mut()
                .insert(lane.to_owned(), Place::Held(slots.hold()));
        }
    }

    /// For a lane that settles into a hold for its children: the saved start stays, so a wake run a
    /// restart cuts still knows its `--report-to` target. It drops the group, so no restart counts
    /// the lane against it.
    pub(super) fn keep_queued_for_hold(&self, lane: &str) {
        let (name, path) = (lane.to_owned(), self.queued_file(lane));
        let submitted = lane_files::submit(move || {
            if let Some(mut queued) = read_start(&path)
                && queued.group.take().is_some()
            {
                write_start(&name, &path, serde_json::to_vec(&queued));
            }
        });
        if submitted.is_err() {
            eprintln!(
                "frank-daemon: lane {lane} still names its group in its saved start: the lane files writer is gone"
            );
        }
    }

    /// Drops the saved start of a lane that goes on to start.
    pub(super) fn remove_queued(&self, lane: &str) {
        let path = self.queued_file(lane);
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("frank-daemon: {} not removed: {error}", path.display());
        }
    }

    /// Once the lane's row is no longer running, removes its saved start and gives back a restored
    /// place it never took. Every settle of a lane that can hold one comes through here.
    pub(super) fn forget_queued(&self, lane: &str) {
        self.remove_if_settled(lane, &self.queued_file(lane));
    }

    fn remove_if_settled(&self, lane: &str, path: &Path) {
        let running = self
            .orch
            .borrow()
            .lane(lane)
            .is_some_and(|row| row.state == LaneState::Running);
        if running {
            return;
        }
        // A waiting place detaches here, so the permit it is granted is dropped with its task.
        self.restored_places.borrow_mut().remove(lane);
        let file = path.to_owned();
        let submitted = lane_files::submit(move || {
            if let Err(error) = std::fs::remove_file(&file)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("frank-daemon: {} not removed: {error}", file.display());
            }
        });
        if submitted.is_err() {
            eprintln!(
                "frank-daemon: {} not removed: the lane files writer is gone",
                path.display()
            );
        }
    }

    /// `held` are the settled lanes this start holds again, whose saved start stays.
    fn forget_settled_queued(&self, held: &[Lane]) {
        let Ok(entries) = std::fs::read_dir(self.agent_dir().join(QUEUED_LANES)) else {
            return;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            let Some(lane) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !held.iter().any(|row| row.id == lane) {
                self.remove_if_settled(lane, &path);
            }
        }
    }
}
