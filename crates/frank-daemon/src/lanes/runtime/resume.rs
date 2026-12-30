//! Picking up the lanes a handover left running, and settling every other lane a restart left `Running`.
//!
//! A lane's row in `lanes.tsv` is the only part of a lane that outlives the daemon. A handover (the
//! wire `handover` op, or a self-reload onto a newly installed binary) writes the ids of the lanes it
//! hands over to [`HANDOVER_LANES`] in the daemon directory, then exits. The daemon that starts next
//! reads that list, deletes it, and resumes exactly those lanes in place: the same id, seat, model and
//! parent, on the session file each was writing. A crash, a `kill -9` or a forced exit past
//! `daemon.drainSecs` writes no list; a start that finds no list resumes only Running rows with a
//! fresh transcript, a job still running or a tool call still open, shallowest first, up to
//! `daemon.restartResumeMax`, and a stale one settles revivable with its journal kept.
//! That cap is the lanes in their first resumed turn, shared with `frank lane revive --batch`.
//! A settled lane that saved a session reads `revivable` in `frank lane list`,
//! `frank lane revive <id> <text>` continues it from its transcript when someone asks, and
//! `frank lane revive --batch <text>` continues every lane the restart stopped in one command.
//!
//! The lane's chat is built on the session file it was writing and sent [`CONTINUE`], so the lane
//! carries its own brief and everything it did before the restart and picks up from there. A lane
//! that was still queued for a slot starts from its saved brief instead (`queued.rs`). A listed
//! lane whose row leaves nothing to continue (no seat, no working directory, no saved session or
//! brief, no worktree for a write lane) is settled as failed with the reason. A start that resumes lanes also
//! continues each review rework round an earlier daemon took and never started. A listed lane with no free daemon
//! permit at a start is a restart casualty instead, which `revive --batch` takes. A start also retires every `lane-<n>` dir that no `lanes.tsv` row names, and the dir of a settled lane past `lanes.worktreeKeepHours`.
//!
//! Source: resumed in place as the relaunch in `git show 280e5d9f4^:crates/frank-daemon/src/lanes/runtime/resume.rs`
//! did. Reshaped: only the lanes a handover listed are relaunched, and every other row is settled.

use super::*;
mod owed_cancel;
mod owner;
pub(crate) use owner::{reader_tree_head, revived_kept_dirs, workspace_owner};
use owner::check_out;
mod root;
mod session_spend;
mod shell;
pub(super) use root::mail_identity;
use super::resume_handover::{HANDOVER_LANES, take_handover};
use crate::admission::{non_root_rerun_refusal, pause_refusal};
use crate::lane_workspace::retire::capture_in_use;
use crate::lane_workspace::{
    holds_only_daemon_files, retire_daemon_files_dir, retire_orphan, sweep_lane_targets,
    sweep_retired, sweep_verify_scratch, take_back,
};
use crate::lanes::settle::release_claims;
use crate::orch::MailOwed;
use crate::orch::registry::{Lane, Rearm, worktree_kept};
use crate::orch::transcript_mtime;
use frank_session::session::SessionManager;
use frank_session::session::store_caps::{hold_transcript, resolve_transcript};
use frank_tools::jobs::{discard_journal, has_running_job};
use frank_fs::durable_write::durable_write;
use frank_proc::process_groups::{remove_owner_token, unheld_owner_tokens};
use frank_rpc::daemon::{pause_marker, paused};
use frank_rpc::protocol::{LaneRow, NOT_RESUMED, RESTART_STOP};
use frank_types::{AssistantContent, Message};
use std::collections::HashSet;
use std::fs;
use std::sync::atomic::Ordering;

/// Frees a lane's place in the restart budget when its first resumed turn ends, by any exit, and
/// its transcript hold when the run ended before a chat was built.
struct BudgetLeave {
    rt: Rc<LaneRuntime>,
    lane: String,
}

impl Drop for BudgetLeave {
    fn drop(&mut self) {
        self.rt.first_resumed_turns.borrow_mut().remove(&self.lane);
        self.rt.launch_holds.borrow_mut().remove(&self.lane);
    }
}

/// The first-run outcome of a launched lane: `Ok` once its chat is built, `Err` with the reason it
/// settled failed before one was. A dropped sender means the lane ended before it started.
pub type Started = tokio::sync::oneshot::Receiver<Result<(), String>>;
/// A lane a revive launched: its row, and the [`Started`] the reply waits on.
pub type Launched = (LaneRow, Started);

/// Whether a loop-lag sample lets the next resume batch start: it must be newer than the sample the
/// wait began with, and under `clear_ms`.
fn lag_clear(fresh: bool, lag_ms: u64, clear_ms: u64) -> bool {
    fresh && lag_ms < clear_ms
}

/// Whether `agent`'s inbox holds `lane`'s owed report, sent as `from`, alone or as its line of a held
/// batch. Each page is read on the blocking pool (`Hub::peek_inbox`), so the read does not hold the loop.
async fn in_inbox(hub: &Arc<Hub>, agent: &str, from: &str, lane: &str, owed: &MailOwed) -> bool {
    let mut cursor = 0;
    loop {
        // A read is capped at `msg.historyLimit`, so page until it comes back empty.
        let page = match hub.peek_inbox(agent, Some(cursor), None).await {
            Ok(page) => page,
            Err(error) => {
                eprintln!("frank-daemon: lane {lane}: inbox of {agent} not read: {error}");
                return false;
            }
        };
        let Some(last) = page.last() else {
            return false;
        };
        cursor = last.seq;
        let found = page.iter().filter(|mail| mail.at.is_some_and(|at| at >= owed.since_ms)).any(|mail| {
            (mail.from == from && mail.body == owed.text)
                || (mail.body.lines().next().is_some_and(|line| line.ends_with("lanes settled in the same second:"))
                    && mail.body.lines().any(|line| line.strip_prefix(lane).is_some_and(|rest| rest.starts_with(": "))))
        });
        if found {
            return true;
        }
    }
}

/// Waits until the serve loop has measured an idle tick lag under `clear_ms` after this call began.
async fn wait_for_clear_lag(clear_ms: u64) {
    let (_, seen) = crate::slow_step::lag_sample();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let (lag, count) = crate::slow_step::lag_sample();
        if lag_clear(count > seen, lag, clear_ms) {
            return;
        }
    }
}

/// What a resumed lane is sent in place of the brief it was running when the daemon died. The
/// session file it resumes holds the brief and the work so far, so the message only has to say why
/// the conversation carries on.
const CONTINUE: &str = "the daemon restarted; continue from where your transcript stops";
const GONE_WORKTREE: &str = "your worktree was gone when the daemon restarted and was checked out again from your branch; any uncommitted files it held are not in it";
const GONE_READER_WORKTREE: &str = "your worktree was gone when the daemon restarted and was checked out again at the commit it was cut at; any files you made in it are not in it";

/// The text a held lane's wake run starts with. Its delivered completions carry the child
/// results; the text only names why the lane is running again.
pub(super) const WAKE: &str = "This lane runs again after its last run ended with children or background jobs outstanding; delivered results and steers follow with this turn. Continue with them.";

/// The text the settled lane's error offers `frank lane revive --batch`. The command needs one, so
/// the error can be pasted as it stands.
const REVIVE_TEXT: &str = "continue";

impl LaneRuntime {
    /// Record the lanes this daemon hands over: each one `Running` on this machine with its worker
    /// live here. A handover calls this after `hand_over` has stopped new lanes, so the list is final.
    /// The file is replaced whole, so it names only the lanes this handover handed over.
    pub fn write_handover(&self, dir: &Path) -> anyhow::Result<()> {
        let live = self.live.borrow();
        // A queued resume is not in `live` yet, but the lane is still this daemon's: list it so the next start resumes it.
        let queued = self.resume_queue.borrow();
        let text: String = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| {
                lane.state == LaneState::Running
                    && lane.remote.is_none()
                    && (live.contains_key(&lane.id) || queued.contains_key(&lane.id))
            })
            .map(|lane| format!("{}\n", lane.id))
            .collect();
        durable_write(&dir.join(HANDOVER_LANES), text.as_bytes())
    }

    /// Resume the lanes the handover listed, in place, and settle every other lane a restart left
    /// `Running`. No list at all means the previous daemon died without one, so a crash start resumes
    /// only Running rows with a fresh transcript, a running job or an open tool call, shallowest first,
    /// up to `daemon.restartResumeMax`, and a stale one settles revivable with its journal kept. The cap
    /// is the lanes in their first resumed turn, shared with
    /// `revive --batch`. The list is read and deleted before any lane starts, so a start that dies part
    /// way never resumes the same lanes twice.
    pub fn resume_or_settle_after_restart(self: &Rc<Self>, dir: &Path) {
        let max_age = self.settings.get::<DaemonSettings>().restart_resume_max_age_secs;
        let taken = take_handover(dir);
        let crashed_handover = taken.is_none();
        let handed = taken.unwrap_or_default();
        let floor = self.disk_floor_short();
        let mut rows = self.reconciled_running_rows();
        // A lane whose cancel never arrived is cancelled here, so it is neither resumed nor settled below.
        self.apply_owed_cancels(dir);
        rows.retain(|row| self.orch.borrow().lane(&row.id).is_some_and(|lane| lane.state == LaneState::Running));
        // A lane still waiting for room, placement or its folder started nothing, so its saved
        // request runs its admission again whatever holds the other rows.
        if !paused(dir) && !frank_settings::safe::active() {
            rows.retain(|row| !self.resume_room_wait(row));
        }
        let cap = self.restart_cap();
        let safe = frank_settings::safe::active();
        let held = paused(dir) || safe || floor.is_some();
        let mut stale_count = 0usize;
        let (to_resume, to_settle): (Vec<Lane>, Vec<Lane>) = if held {
            // A paused daemon, or a disk under its floor, resumes no lane: every row the restart
            // left running settles.
            (Vec::new(), rows)
        } else if crashed_handover {
            // A row whose session file is gone never resumes: `resume_lane` fails it before it takes a
            // slot, so it is set apart rather than counted against the cap.
            let (gone, rows): (Vec<Lane>, Vec<Lane>) = rows
                .into_iter()
                .partition(|row| row.transcript.as_ref().is_some_and(|path| resolve_transcript(path).is_none()));
            let (mut resume, settle, stale) = split_crash_rows(
                rows,
                SystemTime::now(),
                max_age,
                self.restart_budget_left(),
                |row| {
                    has_running_job(&self.journal_path(&row.id), self.agent_dir())
                        || row.transcript.as_deref().is_some_and(tool_call_open)
                        || self.queued_local(row).is_some()
                },
            );
            resume.extend(gone);
            stale_count = stale;
            (resume, settle)
        } else {
            rows.into_iter().partition(|row| handed.contains(&row.id))
        };
        // A settled lane whose child still runs was held for it: the child rows are the record. The child is
        // one this start resumes, or one on another machine, which the restart does not stop.
        let placed: Vec<Lane> = if safe || floor.is_some() {
            Vec::new()
        } else {
            self.orch
                .borrow()
                .roster()
                .into_iter()
                .filter(|row| row.state == LaneState::Running && row.remote.is_some())
                .map(std::borrow::Cow::into_owned)
                .collect()
        };
        let parents = self.held_parents(to_resume.iter().chain(&placed));
        // A lane queued for a slot takes its old place in line, before any lane here launches.
        let to_resume = self.restore_places(to_resume, &parents);
        // A queued resume is served `Running` before its batch launches, so a reader between batches
        // sees it. A writer owed a worktree counts as a unit from the handover, so its branch is set
        // here; a read-only lane, a shared lane and a write lane outside a repository never do.
        for row in &to_resume {
            let owner = workspace_owner(&self.orch.borrow(), row);
            let root = self.lane_root(&owner, row);
            if row.branch.is_some() || crate::lane_workspace::lane_is_detached(&root.join(&owner)) || !restorable_worktree(row, &owner, &root) {
                continue;
            }
            self.orch
                .borrow_mut()
                .set_branch(&row.id, crate::lanes::git_peer::workspace_branch(row.branch.as_deref(), &owner));
        }
        // A settled lane that saved a session keeps its journal: `frank lane revive` re-adopts its
        // jobs, and the reaper leaves their groups alone until then.
        let keep: Vec<PathBuf> = to_resume
            .iter()
            .chain(to_settle.iter().filter(|row| saves_session(row)))
            .map(|row| self.journal_path(&row.id))
            .collect();
        self.discard_unresumed_journals(&keep);
        let resumed = to_resume.len();
        // Each queued transcript is leased here, before anything can ask to open it; the lane's chat
        // joins the lease. A refused hold leaves the lane queued, and its own open reports why.
        self.resume_queue.borrow_mut().extend(to_resume.iter().map(|row| {
            let hold = row
                .transcript
                .as_deref()
                .filter(|path| resolve_transcript(path).is_some())
                .and_then(|path| {
                    hold_transcript(path)
                        .inspect_err(|error| {
                            eprintln!("frank-daemon: lane {} queued without its transcript: {error:#}", row.id)
                        })
                        .ok()
                });
            let queued = QueuedResume { label: row.label.clone(), hold };
            (row.id.clone(), queued)
        }));
        // A queued resume is not in `live` yet, so a reader would otherwise fail a parent's child as still
        // running. The gate makes the reader wait for the launch; `pace_resumes` clears it.
        for row in &to_resume {
            self.admitting
                .borrow_mut()
                .insert(row.id.clone(), watch::channel(false).0);
        }
        // Held again, so its mail and the child's report find it.
        for parent in parents {
            self.hold_after_restart(&parent);
        }
        crate::slow_step::spawn_named("resume_pace", Rc::clone(self).pace_resumes(to_resume));
        let stopped = to_settle.len();
        let mut revivable = 0usize;
        for row in to_settle {
            if self.settle_lane(&row) {
                revivable += 1;
            }
        }
        if paused(dir) {
            eprintln!(
                "frank-daemon: the daemon is paused ({} exists): {stopped} lanes the restart left running were not resumed",
                pause_marker(dir).display()
            );
        } else if safe {
            eprintln!(
                "frank-daemon: the daemon started on the safe floor (--safe): {stopped} lanes the restart left running were not resumed and no pause marker was written; they stay revivable. Lift the floor by restarting without --safe, or resume them with frank lane revive"
            );
        } else if let Some(disk) = floor.as_ref().filter(|_| stopped > 0) {
            eprintln!(
                "frank-daemon: {}",
                floor_hold_line(
                    disk,
                    &format!(
                        "{stopped} lanes the restart stopped resume none; {revivable} stay revivable (frank lane revive --batch 'continue' continues them once there is room)"
                    ),
                )
            );
        } else if crashed_handover {
            eprintln!(
                "frank-daemon: the previous daemon wrote no handover list, so {resumed} lanes it left running are queued to resume from their transcripts, daemon.resumeMaxConcurrent at a time; daemon.restartResumeMax caps that at {cap}, and the rest settle as revivable"
            );
        }
        if stale_count > 0 {
            eprintln!("frank-daemon: {stale_count} lanes with no transcript written within {max_age} seconds (daemon.restartResumeMaxAgeSecs) settle without resuming");
        }
        if !held && stopped > 0 {
            let casualty_keep = self.settings.get::<LanesSettings>().casualty_keep_secs;
            eprintln!(
                "frank-daemon: {stopped} lanes stopped by the restart, {revivable} saved a session; `frank lane revive --batch '{REVIVE_TEXT}'` continues all {revivable}; they stay listed for {casualty_keep} seconds (lanes.casualtyKeepSecs) from the restart that stopped them, then the roster drops them"
            );
        }
        self.retire_settled_dirs();
        // Any row still `Running` with no live entry and no queued resume was left phantom by a path
        // that never launched it; settle it as a restart casualty instead of reporting it running forever.
        self.sweep_stranded_running();
        if !held {
            self.continue_pending_reworks();
        }
        self.post_owed_mail();
        self.drop_unheld_tokens();
    }

    /// The completed lanes, up each tree, that were held for a lane in `running`: the child had started by
    /// the time its parent settled, and the parent can still continue. A cancelled or failed lane is not one,
    /// nor is one a later lane goes on with; a completed one that cannot continue is noted as not woken. The
    /// lanes above either of the last two are still looked at.
    fn held_parents<'a>(&self, running: impl Iterator<Item = &'a Lane>) -> Vec<Lane> {
        let mut held: Vec<Lane> = Vec::new();
        let mut unwoken: Vec<String> = Vec::new();
        for row in running {
            let mut child = row.clone();
            loop {
                let parent = child.parent.as_deref().and_then(|id| self.orch.borrow().lane(id).cloned());
                let Some(parent) = parent else { break };
                if parent.state != LaneState::Completed
                    || parent.remote.is_some()
                    || child.started_at > parent.settled_at
                    || held.iter().any(|lane| lane.id == parent.id)
                    || unwoken.contains(&parent.id)
                {
                    break;
                }
                if self.orch.borrow().successor_anywhere(&parent.id).is_some() {
                    // Its successor runs on the same session file: a wake would run that conversation twice.
                } else if let Some(reason) = self.resume_blocker(&parent) {
                    // Its own parent is still held, to read this lane's end from its children ledger.
                    self.note_unwoken(&parent.id, &reason);
                    unwoken.push(parent.id.clone());
                } else {
                    held.push(parent.clone());
                }
                child = parent;
            }
        }
        held
    }

    /// Post the report mail a settled row still owes: the previous daemon died between the settle and
    /// the send. A report already in the recipient's or the root's inbox is only marked sent.
    fn post_owed_mail(self: &Rc<Self>) {
        if !self.settings.get::<MsgSettings>().enabled {
            return;
        }
        // Read before the task starts: a lane that settles from here on sends its own report.
        let owed = self.orch.borrow().owed_mail();
        if owed.is_empty() {
            return;
        }
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("resume_post_owed_mail", async move {
            for (lane, owed) in owed {
                runtime.post_one_owed(lane, owed).await;
            }
        });
    }

    async fn post_one_owed(&self, lane: String, owed: MailOwed) {
        let settings = self.settings.get::<MsgSettings>();
        let hub = match self.open_hub_at(&owed.dir) {
            Some(hub) => hub,
            None => match msg::hub_for_dir(msg::HubConfig {
                dir: owed.dir.clone(),
                root_name: settings.root_name.clone(),
                default_room: settings.default_room.clone(),
                history_limit: settings.history_limit,
                wait_timeout_ms: settings.wait_timeout_ms,
            }) {
                Ok(hub) => {
                    self.hubs.borrow_mut().insert(owed.dir.clone(), Arc::clone(&hub));
                    hub
                }
                Err(error) => {
                    eprintln!("frank-daemon: lane {lane} report not posted, no hub in {}: {error:#}", owed.dir.display());
                    return;
                }
            },
        };
        let root = hub.root();
        if hub.agent(&root).is_none() {
            hub.open_agent(&root, None, &root);
        }
        if hub.agent(&owed.to).is_none() {
            hub.open_agent(&owed.to, Some(&root), &owed.to);
        }
        // A placed `task` child's late result is sent as its child id; every other report as the lane.
        let from = self
            .orch
            .borrow()
            .lane(&lane)
            .and_then(|row| mail_identity(row).0)
            .unwrap_or_else(|| lane.clone());
        // The sender is registered as finished, so a message to it says so.
        if hub.agent(&from).is_none() {
            hub.open_agent(&from, Some(&root), &from);
            hub.close_agent(&from);
        }
        let sent = in_inbox(&hub, &owed.to, &from, &lane, &owed).await || in_inbox(&hub, &root, &from, &lane, &owed).await || {
            let to = if owed.to != root && !self.owner_receives(&owed.to) { &root } else { &owed.to };
            send_report_off_loop(&hub, &from, to, &owed.text, &lane).await
        };
        // A lane that settled again during the send owes a newer report: its mark stays.
        if sent && self.orch.borrow().lane(&lane).is_some_and(|row| row.mail_owed.as_ref() == Some(&owed)) {
            self.orch.borrow_mut().mail_sent(&lane);
        }
    }

    /// Settle every local `Running` row this daemon has no live entry for, no resume queued and
    /// no admission in flight, as a restart casualty (`settle_lane`, so revivable iff it saved a
    /// session). Called at the tail of [`Self::resume_or_settle_after_restart`] and when the
    /// resume pacer stops early, where a queued lane was left `Running` with nothing to launch it.
    /// An `admitting` lane is mid-spawn (reserve done, live insert pending), so the pacer arm,
    /// which runs after an await, must leave it to admission's own stopping refusal.
    fn sweep_stranded_running(&self) {
        let live = self.live.borrow();
        let queued = self.resume_queue.borrow();
        let admitting = self.admitting.borrow();
        let stranded: Vec<Lane> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|row| {
                row.state == LaneState::Running
                    && row.remote.is_none()
                    && !queued.contains_key(&row.id)
                    && !live.contains_key(&row.id)
                    && !admitting.contains_key(&row.id)
            })
            .map(std::borrow::Cow::into_owned)
            .collect();
        drop(admitting);
        drop(queued);
        drop(live);
        for row in &stranded {
            self.settle_lane(row);
        }
    }

    /// Launches the queued resumes `daemon.resumeMaxConcurrent` at a time. Each batch after the first
    /// waits for a fresh loop-lag sample under `daemon.slowStepMs`, so the serve loop answers between
    /// batches. A lane leaves the queue when it is launched, or when its resume settles it. While the
    /// daemon is stopping nothing launches: the task waits for `clear_stop` and then carries on.
    /// A batch's gone worktrees are checked out again first, off the loop, while its rows are still
    /// queued and gated, so a stop or a cancel during the checkout finds them as it would before it.
    async fn pace_resumes(self: Rc<Self>, rows: Vec<Lane>) {
        let (batch, clear_ms) = {
            let settings = self.settings.get::<DaemonSettings>();
            (
                usize::try_from(settings.resume_max_concurrent.max(1)).unwrap_or(usize::MAX),
                // 0 would wait for a lag under 0 ms, which no sample reaches: clamp it to 1 as the setting's doc says.
                settings.slow_step_ms.max(1),
            )
        };
        let mut rows = rows;
        let mut first = true;
        // Outlives the iteration: a stop after a checkout keeps its result, so the lane is still told.
        let mut restored: HashMap<String, Result<bool, String>> = HashMap::new();
        while !rows.is_empty() {
            if !first {
                wait_for_clear_lag(clear_ms).await;
            }
            first = false;
            // A handover has listed the queued lanes for the next start: launching one now would start it twice.
            if self.is_stopping() {
                // The lanes left unlaunched were never released: release them here so their readers do not wait forever.
                for row in &rows {
                    if let Some(done) = self.admitting.borrow_mut().remove(&row.id) {
                        done.send_replace(true);
                    }
                }
                // They stay queued for the next daemon: the sweep settles only rows with no live
                // entry and no queued resume, never these.
                self.sweep_stranded_running();
                // A refused handover clears the stop; a real stop never does, so this stays parked.
                // No await between the check and the wait, so the wakeup cannot be missed.
                while self.is_stopping() {
                    self.stop_cleared.notified().await;
                }
                // Gate the rows still queued again; one cancelled meanwhile is not.
                let queued = self.resume_queue.borrow();
                let mut admitting = self.admitting.borrow_mut();
                for row in rows.iter().filter(|row| queued.contains_key(&row.id)) {
                    admitting.insert(row.id.clone(), watch::channel(false).0);
                }
                continue;
            }
            for row in &rows[..batch.min(rows.len())] {
                if self.is_stopping() {
                    break;
                }
                if restored.contains_key(&row.id) || !self.resume_queue.borrow().contains_key(&row.id) {
                    continue;
                }
                let running = self
                    .orch
                    .borrow()
                    .roster()
                    .into_iter()
                    .any(|lane| lane.id == row.id && lane.state == LaneState::Running);
                if running {
                    let result = self.restore_off_loop(row).await;
                    restored.insert(row.id.clone(), result);
                }
            }
            // A stop that landed during a checkout launches and drains nothing.
            if self.is_stopping() {
                continue;
            }
            for row in rows.drain(..batch.min(rows.len())) {
                let hold = self.resume_queue.borrow_mut().remove(&row.id).and_then(|queued| queued.hold);
                // A cancel that landed while the lane waited in the queue wins: the lane is no longer
                // Running, so it is neither resumed nor settled as a casualty.
                let still_running = self
                    .orch
                    .borrow()
                    .roster()
                    .into_iter()
                    .any(|lane| lane.id == row.id && lane.state == LaneState::Running);
                if still_running {
                    // Kept until the lane's chat holds the lease itself.
                    if let Some(hold) = hold {
                        self.launch_holds.borrow_mut().insert(row.id.clone(), hold);
                    }
                    if !self.resume_lane(row.clone(), restored.remove(&row.id).unwrap_or(Ok(false))) {
                        self.launch_holds.borrow_mut().remove(&row.id);
                    }
                }
                // Released last: `resume_lane` inserts the live entry with no await in between, so a woken
                // reader finds the lane live.
                if let Some(done) = self.admitting.borrow_mut().remove(&row.id) {
                    done.send_replace(true);
                }
            }
        }
    }

    /// The labels of the queued resumes that have not launched, for `reconcile_stranded`.
    pub(crate) fn queued_resume_labels(&self) -> Vec<String> {
        self.resume_queue
            .borrow()
            .values()
            .filter_map(|queued| queued.label.clone())
            .collect()
    }

    /// The configured `daemon.restartResumeMax`.
    pub(crate) fn restart_cap(&self) -> usize {
        usize::try_from(self.settings.get::<DaemonSettings>().restart_resume_max)
            .unwrap_or(usize::MAX)
    }

    /// The volume of `workspace_root` when it is under `gate.diskFloorGb`, else `None`. Admission
    /// and the restart and batch revives read the same floor, so a short disk holds all three.
    pub(crate) fn disk_floor_short(&self) -> Option<frank_loadbalance::disk::DiskFloor> {
        let disk = frank_loadbalance::disk::disk_floor(
            &self.workspace_root,
            self.settings.get::<GateSettings>().disk_floor_gb,
        );
        disk.is_short().then_some(disk)
    }

    /// The restart budget not yet spent: the cap less the lanes still in their first resumed turn.
    fn restart_budget_left(&self) -> usize {
        self.restart_cap()
            .saturating_sub(self.first_resumed_turns.borrow().len())
            .saturating_sub(self.resume_queue.borrow().len())
    }

    /// The refusal for a lane the spent restart budget has no place for. A cap of 0 refuses every
    /// lane, so the text says to raise it instead of to run the batch again.
    fn budget_refusal(&self, accepted: usize) -> String {
        let cap = self.restart_cap();
        if cap == 0 {
            return "daemon.restartResumeMax is 0, so revive --batch refuses every lane; raise it to continue them".to_owned();
        }
        // The lanes accepted earlier in this batch and the restart's queued resumes are not in the set yet; they join it when they launch.
        let in_first_turn =
            self.first_resumed_turns.borrow().len() + self.resume_queue.borrow().len() + accepted;
        format!(
            "{in_first_turn} lanes are still in their first resumed turn (daemon.restartResumeMax {cap}); run revive --batch again when they finish"
        )
    }

    /// Retire the `lane-<n>` dirs no live lane or held casualty owns: one a crash left before its
    /// lane's first row, and one whose lane has ended. A settled lane's row no longer keeps its dir:
    /// unsaved work is saved to a verified bundle first, and a save failure keeps the dir. A held
    /// restart casualty keeps its dir for `frank lane revive --batch`. The lanes root also holds
    /// `frank task` isolation dirs (`lane-<pid>-<ms>`) and the shared target, which are not lanes of
    /// this daemon, and a row this build cannot decode still names its lane.
    ///
    /// The files and the lanes root are read on the blocking pool. Each lane is then judged from the
    /// daemon's memory; due dirs are checked against one in-use snapshot captured on the blocking pool
    /// for the sweep, so a lane in use keeps its dir.
    ///
    /// The lane files are read at start, and on the timer only until one read has succeeded
    /// (`files_read`): a file that turns unreadable after that cannot change a decision, but one
    /// unreadable at start leaves memory incomplete (an archived lane whose revived row is only in
    /// `lanes.tsv` would look due), so the sweep stops until it reads.
    async fn retire_orphan_dirs(self: &Rc<Self>, announce: bool, files_read: &mut bool) {
        let read_files = announce || !*files_read;
        let store = self.orch.borrow().store_dir().to_owned();
        let root = self.workspace_root.clone();
        let read = tokio::task::spawn_blocking(move || {
            let named = if read_files {
                Some(Orch::named_on_disk(&store)?)
            } else {
                None
            };
            let lanes: Vec<String> = fs::read_dir(&root)
                .ok()?
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|lane| {
                    lane.strip_prefix("lane-")
                        .is_some_and(|n| n.parse::<u64>().is_ok())
                })
                .collect();
            Some((named, lanes))
        });
        let Ok(Some((mut named, lanes))) = read.await else {
            return;
        };
        *files_read |= named.is_some();
        // The live generation, so the settle trailer and excludes match the current settings.
        let live = self.live_generation().await.unwrap_or_else(|_| self.cached_held_generation());
        if self.is_stopping() {
            return;
        }
        if let Some(named) = named.as_mut() {
            self.orch.borrow().add_order_ids(named);
        }
        let settle = crate::lane_workspace::Settle::of(live.settings().get::<LanesSettings>());
        enum SweepAction {
            Retire(String),
            Kept,
            DaemonFiles(String),
            Announce(String),
        }
        let mut kept = HashSet::new();
        let mut kept_version = None;
        let mut due_lanes: Vec<String> = Vec::new();
        let mut actions: Vec<SweepAction> = Vec::new();
        for lane in lanes {
            // Absence from `named` is not proof the lane is over. `named` reads `lanes.tsv`, and the
            // daemon rewrites that file from its in-memory roster, which drops the rows of lanes it no
            // longer holds (`Orch::fold_store`). A lane deleted on that absence loses a worktree and
            // every uncommitted file in it: three lanes were lost that way on 2026-12-11, each logged
            // as a lane that could not resume. So a dir is retired only when `worktree_due` says the
            // lane is not running, not held and not a held restart casualty, reading the roster's state.
            let due = self.orch.borrow().worktree_due(&lane, SystemTime::now());
            if due {
                // `worktree_due` judges only the lane itself; a revived row still working in this dir needs it.
                // A revive or hold during the previous yield may have changed the owners to keep.
                let version = self.orch.borrow().state_version();
                if kept_version != Some(version) {
                    kept = revived_kept_dirs(&self.orch.borrow());
                    kept_version = Some(version);
                }
                if !kept.contains(&lane) {
                    due_lanes.push(lane.clone());
                    actions.push(SweepAction::Retire(lane));
                } else {
                    actions.push(SweepAction::Kept);
                }
            } else if named.as_ref().is_none_or(|n| !n.contains(&lane))
                && self.orch.borrow().lane_or_archived(&lane).is_none()
                && holds_only_daemon_files(&self.workspace_root.join(&lane))
            {
                actions.push(SweepAction::DaemonFiles(lane));
            } else if announce && named.as_ref().is_some_and(|n| !n.contains(&lane)) {
                actions.push(SweepAction::Announce(lane));
            }
        }
        // One in-use scan covers every due non-kept lane dir in this sweep; a failed scan
        // (None) keeps all of them. A sweep with no due lanes lists no processes or open paths.
        let snapshot = if due_lanes.is_empty() {
            None
        } else {
            let dirs: Vec<std::path::PathBuf> = due_lanes
                .iter()
                .map(|lane| self.workspace_root.join(lane))
                .collect();
            tokio::task::spawn_blocking(move || capture_in_use(&dirs))
                .await
                .ok()
                .flatten()
        };
        for action in actions {
            let due = matches!(action, SweepAction::Retire(_) | SweepAction::Kept);
            match action {
                SweepAction::Retire(lane) => {
                    let due_still = self.orch.borrow().worktree_due(&lane, SystemTime::now());
                    if due_still {
                        let version = self.orch.borrow().state_version();
                        if kept_version != Some(version) {
                            kept = revived_kept_dirs(&self.orch.borrow());
                            kept_version = Some(version);
                        }
                        if !kept.contains(&lane) {
                            let branch = self
                                .orch
                                .borrow()
                                .lane_or_archived(&lane)
                                .and_then(|row| row.branch.clone());
                            if let Some(snapshot) = &snapshot {
                                retire_orphan(
                                    &self.workspace_root,
                                    &lane,
                                    branch.as_deref(),
                                    &settle,
                                    Some(Arc::clone(snapshot)),
                                );
                            }
                        }
                    }
                }
                SweepAction::Kept => {}
                SweepAction::DaemonFiles(lane) => {
                    // No row names this dir and it holds only the daemon's own files (a write lane's
                    // `gitconfig` and marks, left when its row is gone): there is nothing to keep.
                    retire_daemon_files_dir(&self.workspace_root.join(&lane), &settle);
                }
                SweepAction::Announce(lane) => {
                    eprintln!(
                        "frank-daemon: lane dir {} kept: no lane row names it, and no settled lane is due",
                        self.workspace_root.join(&lane).display()
                    );
                }
            }
            if due {
                // A bulk removal gives the loop back after each due lane.
                tokio::task::yield_now().await;
                if self.is_stopping() {
                    return;
                }
            }
        }
    }

    /// Retry the verifier scratch of every ended lane with no successor that is not held: a dir kept
    /// at settle because a live process used it, a failed save or a claim goes here on a later tick.
    fn retry_verify_scratch(&self) {
        let scratch_root = self.settings.get::<GateSettings>().scratch_root.clone();
        let mut projects = std::collections::BTreeMap::new();
        let lanes: Vec<String> = {
            let orch = self.orch.borrow();
            let successors = orch.successors();
            orch.known_rows()
                .filter(|row| {
                    matches!(
                        row.state,
                        LaneState::Completed | LaneState::Failed | LaneState::Cancelled | LaneState::Budget
                    ) && !successors.contains_key(&row.id)
                        && orch.worktree_due(&row.id, std::time::SystemTime::now())
                })
                .map(|row| {
                    if let Some(project) = &row.project {
                        projects.insert(row.id.clone(), project.clone());
                    }
                    row.id.clone()
                })
                .collect()
        };
        sweep_verify_scratch(&scratch_root, &lanes, &projects);
    }

    /// Runs the lanes-root retire sweep [`Self::retire_orphan_dirs`] once at start and then on a timer,
    /// so an ended lane's folder is deleted within one tick whether its row is still in the roster or
    /// already in the archive (`lanes.keepSettled`). The period is 60 seconds (`RETIRE_SWEEP_EVERY`);
    /// `daemon.heartbeatSecs` set to 0 disables the timer, not the start's sweep. One task runs every
    /// sweep, so two never overlap. Each tick also runs [`sweep_retired`], which retries a renamed dir
    /// whose delete failed, and retries an ended lane's kept verifier scratch.
    pub(crate) fn start_retire_timer(self: &Rc<Self>) {
        let runtime = Rc::clone(self);
        let heartbeat_secs = runtime.settings.get::<DaemonSettings>().heartbeat_secs;
        crate::slow_step::spawn_named("resume_retire_timer", async move {
            let mut files_read = false;
            runtime.retire_orphan_dirs(true, &mut files_read).await;
            runtime.sweep_settled_lane_targets().await;
            let mut targets_swept = Instant::now();
            if heartbeat_secs == 0 {
                return;
            }
            let mut tick = tokio::time::interval(RETIRE_SWEEP_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                if runtime.is_stopping() {
                    break;
                }
                runtime.retire_orphan_dirs(false, &mut files_read).await;
                sweep_retired(&runtime.workspace_root);
                runtime.retry_verify_scratch();
                // A sweep reads the whole roster and runs git and ps, too much for every tick.
                if targets_swept.elapsed() >= TARGET_SWEEP_EVERY {
                    runtime.sweep_settled_lane_targets().await;
                    targets_swept = Instant::now();
                }
            }
        });
    }

    /// Hand [`sweep_lane_targets`] the lane dirs whose every lane settled `lanes.reclaimGraceMinutes`
    /// ago, whatever the outcome, and those it must keep: a lane that runs, is held for a child's wake
    /// run or is inside its grace keeps the dir it owns and the one it works in. Only the dirs that
    /// exist are considered: the roster's archive names tens of thousands of dirs long gone.
    async fn sweep_settled_lane_targets(&self) {
        let root = self.workspace_root.clone();
        let Ok(Ok(present)) = tokio::task::spawn_blocking(move || {
            std::fs::read_dir(&root).and_then(|entries| {
                entries
                    .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                    .collect::<std::io::Result<HashSet<String>>>()
            })
        })
        .await
        else {
            return;
        };
        if self.is_stopping() {
            return;
        }
        let settings = self.settings.get::<LanesSettings>();
        let grace = Duration::from_secs(settings.reclaim_grace_minutes.saturating_mul(60));
        let max_bytes = settings.lane_target_max_gb.saturating_mul(1024 * 1024 * 1024);
        let now = SystemTime::now();
        let mut settled = BTreeSet::new();
        let mut kept = BTreeSet::new();
        let orch = self.orch.borrow();
        for row in orch.known_rows() {
            let owner = workspace_owner(&orch, &row);
            let live = row.state == LaneState::Running || orch.held(&row.id);
            if live
                && let Some(cwd) = row.cwd.as_deref()
                && let Ok(under) = cwd.strip_prefix(&self.workspace_root)
                && let Some(dir) = under.components().next()
            {
                kept.insert(dir.as_os_str().to_string_lossy().into_owned());
            }
            if !live && !present.contains(&row.id) && !present.contains(&owner) {
                continue;
            }
            // A row with neither a settle stamp nor a transcript cannot be aged, so it keeps its dir.
            let since = row
                .settled_at
                .map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .or_else(|| transcript_mtime(&row));
            let past_grace = !live
                && since.is_some_and(|since| now.duration_since(since).is_ok_and(|age| age >= grace));
            let set = if past_grace { &mut settled } else { &mut kept };
            set.insert(row.id.clone());
            set.insert(owner);
        }
        drop(orch);
        let due = settled.difference(&kept).cloned().collect();
        sweep_lane_targets(&self.workspace_root, due, kept, grace, max_bytes);
    }

    /// Retire the whole lane dir of every ended lane that is due at daemon start and that no live or
    /// held lane works in: unsaved work is saved to a verified bundle first, and a save failure or a
    /// live process keeps the dir. One in-use scan covers the batch.
    fn retire_settled_dirs(&self) {
        let now = SystemTime::now();
        let settle = crate::lane_workspace::Settle::of(self.settings.get::<LanesSettings>());
        let due: Vec<(String, Option<String>)> = {
            let orch = self.orch.borrow();
            let successors = orch.successors();
            let kept = revived_kept_dirs(&orch);
            orch.roster()
                .into_iter()
                .filter(|lane| {
                    !successors.contains_key(&lane.id)
                        && !kept.contains(&lane.id)
                        && orch.worktree_due(&lane.id, now)
                })
                .map(|lane| (lane.id.clone(), lane.branch.clone()))
                .collect()
        };
        let dirs: Vec<PathBuf> = due
            .iter()
            .map(|(id, _)| self.workspace_root.join(id))
            .filter(|dir| dir.is_dir())
            .collect();
        let Some(snapshot) = capture_in_use(&dirs) else {
            return;
        };
        for (id, branch) in due {
            if !self.workspace_root.join(&id).is_dir() {
                continue;
            }
            retire_orphan(
                &self.workspace_root,
                &id,
                branch.as_deref(),
                &settle,
                Some(Arc::clone(&snapshot)),
            );
        }
    }

    /// Whether a lane may still run a process that holds its owner token: it has a live entry (a wake run
    /// clears its hold yet still starts shells), it is held, or its row is `Running`.
    fn token_in_use(&self, lane: &str) -> bool {
        let live = self.live.borrow().contains_key(lane);
        let orch = self.orch.borrow();
        live || orch.held(lane) || orch.lane(lane).is_some_and(|row| row.state == LaneState::Running)
    }

    /// Removes the owner token of every lane that no process holds and no lane may still run, so a token an
    /// ended job or a settled lane left behind is not kept for the life of the agent dir. It signals nothing:
    /// a process that still holds its token (a persist service, say) keeps it. The process table is read on a
    /// blocking thread; each returned lane is checked again on the loop, and unlinked with no await between that
    /// check and the unlink.
    pub(crate) fn drop_unheld_tokens(self: &Rc<Self>) {
        let scope = self.lane_scope();
        let mut candidates: Vec<String> = self.orch.borrow().roster().into_iter().map(|row| row.id.clone()).collect();
        candidates.extend(self.live.borrow().keys().cloned());
        let busy: HashSet<String> = candidates.into_iter().filter(|lane| self.token_in_use(lane)).collect();
        let listing = scope.clone();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("drop_unheld_tokens", async move {
            let unheld = match tokio::task::spawn_blocking(move || unheld_owner_tokens(&listing, &busy)).await {
                Ok(unheld) => unheld,
                Err(error) => {
                    eprintln!("frank-daemon: owner tokens not swept: {error}");
                    return;
                }
            };
            for lane in unheld {
                // A lane that started since the table was read is in use now, so it keeps its token.
                if !runtime.token_in_use(&lane) {
                    remove_owner_token(&scope, &lane);
                }
            }
        });
    }

    /// Discard every journal not in `keep` nor `journal_owned`, so ended jobs leave no orphan groups.
    /// A journal whose capture is kept stays on disk with only its kept records, so a later start
    /// discards it again once the capture is older than the keep window.
    fn discard_unresumed_journals(&self, keep: &[PathBuf]) {
        let Ok(entries) = std::fs::read_dir(&self.jobs_dir) else {
            return;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            let json = path.extension().is_some_and(|ext| ext == "json");
            if json && !keep.contains(&path) && !self.journal_owned(&path) {
                discard_journal(&path, self.agent_dir());
            }
        }
    }

    /// A refused revive releases the claims of a settled lane that failed, was cancelled or ran out
    /// of budget. A completed lane keeps its claims, and a running one is still working.
    fn release_refused_claims(lane: &str, state: LaneState) {
        if matches!(
            state,
            LaneState::Failed | LaneState::Cancelled | LaneState::Budget
        ) {
            release_claims(lane);
        }
    }

    /// Settle a row a restart left `Running` that no handover listed, so `frank lane list` stops
    /// showing it as running. Its error starts with [`RESTART_STOP`], which `frank lane revive
    /// --batch` selects on, and offers that command only when the row's session file is there, as
    /// `resume_blocker` requires. Whether it is there is the return value.
    /// A row without one cannot continue, so its board claims are released; a revivable
    /// one keeps them, because `revive --batch` continues it under the same id.
    fn settle_lane(&self, row: &Lane) -> bool {
        let lane = row.id.as_str();
        let revivable = saves_session(row);
        let error = if revivable {
            eprintln!("frank-daemon: lane {lane} stopped by the restart");
            format!(
                "{RESTART_STOP}; `frank lane revive --batch '{REVIVE_TEXT}'` continues it and every other lane the restart stopped, from their transcripts"
            )
        } else {
            eprintln!("frank-daemon: lane {lane} stopped by the restart with no session file");
            format!(
                "{RESTART_STOP} with no session file, so there is nothing to revive; spawn a new lane"
            )
        };
        let outcome = LaneOutcome::Failed(error);
        let reason = crate::lanes::settle::settle_reason(&outcome);
        let mut orch = self.orch.borrow_mut();
        orch.mark_casualty(lane);
        let top_level = orch.lane(lane).is_some_and(|casualty| casualty.depth == 0);
        orch.settle(lane, outcome, None);
        drop(orch);
        self.forget_queued(lane);
        if !revivable {
            let grace = Duration::from_millis(
                self.settings.get::<frank_settings::bash::BashSettings>().kill_grace_ms,
            );
            crate::lanes::settle::spawn_stop_lane(self.lane_scope(), lane.to_owned(), grace);
        }
        if top_level {
            let search = self.settings.get::<frank_settings::session_search::SessionSearchSettings>().clone();
            crate::slow_step::spawn_named("resume_record_ended_facts", crate::lanes::settle::record_ended_facts(self.agent_dir.clone(), search, lane.to_owned(), reason));
        }
        self.record_job_labels(lane, None);
        if !revivable {
            release_claims(lane);
        }
        revivable
    }

    /// The refusals `resume_blocker` gives a row before it looks at the lane's git state: no seat to
    /// build the chat from, no working directory, no session file to continue. The restart handover
    /// asks the same question before it records a lane's branch, so a row the restart will refuse
    /// never ends up with branch metadata ([`restorable_worktree`]).
    fn resume_precheck(row: &Lane, queued: bool) -> Option<&'static str> {
        if row.seat.is_empty() {
            return Some("the row names no seat to build the lane's chat from");
        }
        if row.cwd.is_none() {
            return Some("the row has no working directory, so there is nothing to continue");
        }
        // The sweep compresses an idle transcript in place; the leased open restores the plain file.
        if !queued && !row.transcript.as_deref().is_some_and(|path| resolve_transcript(path).is_some()) {
            return Some("the lane saved no session file, so there is nothing to continue");
        }
        None
    }

    /// Why `row` cannot continue, as the reason its lane is settled with; `None` when it can. Nothing
    /// here changes state, so a refused lane's row stays as the restart left it.
    fn resume_blocker(&self, row: &Lane) -> Option<String> {
        if let Some(reason) = Self::resume_precheck(row, self.queued_local(row).is_some()) {
            return Some(reason.to_owned());
        }
        // A write lane whose worktree is gone is checked out again from its branch (`worktree_to_rebuild`),
        // so only a missing branch refuses it. Looked at here, not through `LaneWorkspace::reopen`,
        // whose drop would retire the worktree.
        // A shared lane has no worktree or branch of its own, and neither has a write lane that ran in place
        // outside a repository (its row holds no branch and no start head): its cwd is all it needs.
        let in_place = row.shares_checkout || (row.write && row.branch.is_none() && row.start_head.is_none());
        if in_place && !row.cwd.as_deref().is_some_and(|cwd| cwd.is_dir()) {
            return Some("the folder it ran in is gone, so it cannot resume in it".to_owned());
        }
        let owner = workspace_owner(&self.orch.borrow(), row);
        let lane_dir = self.lane_root(&owner, row).join(&owner);
        if !crate::lane_workspace::lane_is_detached(&lane_dir) && !worktree_kept(&lane_dir, row.write && !in_place) {
            let cwd = row.cwd.as_deref()?;
            if crate::lane_workspace::lane_tip(cwd, &owner, row.branch.as_deref()).is_err() {
                return Some(format!(
                    "its worktree and its branch {} are both gone, so it cannot resume in place; `frank lane revive {} <text>` needs that branch too",
                    crate::lanes::git_peer::workspace_branch(row.branch.as_deref(), &owner),
                    row.id
                ));
            }
        }
        None
    }

    /// The `(root, owner, cwd, reader)` of the worktree [`check_out`] has to check out again for
    /// `row`; `None` when the lane needs none: it shares the checkout, its worktree stands, or it ran in
    /// place (a reader, or a writer with no branch and no start head). A worktree queued for retire is
    /// taken back first.
    fn worktree_to_rebuild(&self, row: &Lane) -> Result<Option<(PathBuf, String, PathBuf, Option<Option<String>>)>, String> {
        if row.shares_checkout || (row.write && row.branch.is_none() && row.start_head.is_none()) {
            return Ok(None);
        }
        let owner = workspace_owner(&self.orch.borrow(), row);
        let root = self.lane_root(&owner, row);
        let lane_dir = root.join(&owner);
        take_back(&lane_dir);
        let reader = if row.write { None } else { reader_tree_head(row.start_head.as_deref(), &lane_dir) };
        if (!row.write && reader.is_none()) || worktree_kept(&lane_dir, true) {
            return Ok(None);
        }
        let cwd = row
            .cwd
            .clone()
            .ok_or_else(|| "the row has no working directory".to_owned())?;
        Ok(Some((root, owner, cwd, reader)))
    }

    /// Checks out a lane's own worktree again when it is gone. `Err` names why the lane cannot
    /// resume; `Ok(true)` means it was checked out again.
    fn restore_worktree(&self, row: &Lane) -> Result<bool, String> {
        let Some((root, owner, cwd, reader)) = self.worktree_to_rebuild(row)? else {
            return Ok(false);
        };
        check_out(&root, &owner, &cwd, reader)?;
        Ok(true)
    }

    /// [`Self::restore_worktree`] for a restart's resume, with the git work on the blocking pool. A
    /// row `resume_lane` will refuse has nothing checked out for it.
    async fn restore_off_loop(&self, row: &Lane) -> Result<bool, String> {
        if self.resume_blocker(row).is_some() {
            return Ok(false);
        }
        self.check_out_off_loop(row).await
    }

    /// [`Self::restore_worktree`] with the git work on the blocking pool.
    async fn check_out_off_loop(&self, row: &Lane) -> Result<bool, String> {
        let Some((root, owner, cwd, reader)) = self.worktree_to_rebuild(row)? else {
            return Ok(false);
        };
        tokio::task::spawn_blocking(move || check_out(&root, &owner, &cwd, reader))
            .await
            .map_err(|error| format!("its worktree is gone and could not be checked out again: {error}"))??;
        Ok(true)
    }

    /// [`Self::restore_worktree`] for the wake of a held lane. A lane that had its own worktree runs only
    /// in it: without one its run would use the source checkout. A write lane with no branch never had one;
    /// a reader has no branch either way, so `restore_worktree` tells whether it had a tree.
    pub(super) fn restore_for_wake(&self, row: &Lane) -> Result<bool, String> {
        if row.branch.is_none() && row.write {
            return Ok(false);
        }
        self.restore_worktree(row)
    }

    /// [`Self::restore_for_wake`] with the git work on the blocking pool.
    pub(super) async fn restore_for_wake_off_loop(&self, row: &Lane) -> Result<bool, String> {
        if row.branch.is_none() && row.write {
            return Ok(false);
        }
        self.check_out_off_loop(row).await
    }

    /// Names on the row and in the log why a lane that was held for its children is not woken.
    pub(super) fn note_unwoken(&self, lane: &str, reason: &str) {
        eprintln!("frank-daemon: lane {lane} not woken: {reason}");
        let mut orch = self.orch.borrow_mut();
        let prior = orch.lane(lane).map(|row| row.action.clone()).unwrap_or_default();
        let note = format!("not woken: {reason}");
        let action = if prior.is_empty() { note } else { format!("{prior}; {note}") };
        orch.set_action(lane, action);
    }

    /// Launches `row` in place, with what [`Self::restore_off_loop`] found. `false` means it was
    /// settled failed instead, so the restart's count of resumed lanes does not include it.
    fn resume_lane(self: &Rc<Self>, row: Lane, restored: Result<bool, String>) -> bool {
        let lane = row.id.clone();
        if let Some(reason) = self.resume_blocker(&row) {
            self.give_up(&lane, &reason);
            return false;
        }
        let Ok(rebuilt) = restored.inspect_err(|reason| self.give_up(&lane, reason))
        else { return false; };
        // The permit comes before the workspace: a workspace dropped on the way out removes its
        // worktree, and a write lane's worktree holds its uncommitted work.
        if !self.orch.borrow_mut().revive_unstarted(&lane) {
            // Settled as a restart casualty, so `revive --batch` takes it once a permit is free. The row
            // saved a session (`resume_blocker` checked it), so its journal stays for that revive.
            self.settle_lane(&row);
            return false;
        }
        let gone = if row.write { GONE_WORKTREE } else { GONE_READER_WORKTREE };
        self.launch_resumed(&row, &if rebuilt { format!("{CONTINUE}; {gone}") } else { CONTINUE.to_owned() }, false);
        // Only a restart's resume logs this line; a manual `lane revive` goes through
        // `launch_resumed` too and must not read as a restart in `frank daemon log --restarts`.
        eprintln!("frank-daemon: lane {} resumed after the restart", row.id);
        true
    }

    /// `frank lane revive --batch` and `Op::LaneRevive`: continue each listed lane under its own id
    /// with `text`. A lane is refused, with its reason, unless it is known, local, stopped by a
    /// restart, has no successor and can resume; a refused row is left as it was. Accepted lanes are
    /// re-armed parents first, so a child re-enters a tree its parent already holds, then launched.
    /// Each accepted lane takes one place in the `daemon.restartResumeMax` budget shared with the
    /// crash start; past it, lanes are refused and stay revivable. A permanent refusal releases the
    /// lane's board claims; a temporary one (budget, capacity, pause, disk floor) leaves them. A
    /// permanent refusal releases the lane's board claims unless a revive already ran for it.
    pub async fn revive_stopped(
        self: &Rc<Self>,
        lanes: &[String],
        text: &str,
    ) -> Vec<(String, Result<Launched, String>)> {
        // The checks and launches below read the saved starts, so every queued change is on disk first.
        lane_files::written().await;
        // A repeated id answers once: the outcomes name each lane, not each request.
        let mut seen = std::collections::BTreeSet::new();
        let lanes: Vec<String> = lanes
            .iter()
            .filter(|lane| seen.insert(lane.as_str()))
            .cloned()
            .collect();
        let lanes = lanes.as_slice();
        if self.is_stopping() {
            return lanes
                .iter()
                .map(|lane| (lane.clone(), Err("the daemon is stopping".to_owned())))
                .collect();
        }
        if let Some(refusal) = pause_refusal(&self.daemon_dir) {
            return lanes
                .iter()
                .map(|lane| (lane.clone(), Err(refusal.clone())))
                .collect();
        }
        if let Some(disk) = self.disk_floor_short() {
            let refusal = floor_hold_line(
                &disk,
                &format!(
                    "{} lanes stay revivable and none is revived (frank lane revive --batch 'continue' continues them once there is room)",
                    lanes.len()
                ),
            );
            return lanes
                .iter()
                .map(|lane| (lane.clone(), Err(refusal.clone())))
                .collect();
        }
        // An archived lane is restored into the roster only once it passes the refusal a roster lane
        // meets, so a refused one stays archived.
        let mut outcomes = Vec::new();
        for lane in lanes {
            if self.orch.borrow().lane(lane).is_some() {
                continue;
            }
            let archived = self.orch.borrow().archived(lane);
            let Some(row) = archived else {
                continue;
            };
            let epoch = self.orch.borrow().revive_epoch.load(Ordering::Relaxed);
            match self.revive_refusal(&row) {
                Some(reason) => {
                    if !self.orch.borrow().seen_revive_epoch(epoch) {
                        Self::release_refused_claims(lane, row.state);
                    }
                    outcomes.push((lane.clone(), Err(reason)));
                }
                None => {
                    self.orch.borrow_mut().restore(lane);
                }
            }
        }
        let order: Vec<Lane> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|row| lanes.contains(&row.id))
            .map(std::borrow::Cow::into_owned)
            .collect();
        let unknown: Vec<String> = lanes
            .iter()
            .filter(|id| {
                !order.iter().any(|row| row.id == **id)
                    && !outcomes.iter().any(|(done, _)| done == *id)
            })
            .cloned()
            .collect();
        let mut accepted = Vec::new();
        let mut budget = self.restart_budget_left();
        for row in order {
            let id = row.id.clone();
            let epoch = self.orch.borrow().revive_epoch.load(Ordering::Relaxed);
            let refused = match self.revive_refusal(&row) {
                Some(reason) => {
                    if !self.orch.borrow().seen_revive_epoch(epoch) {
                        Self::release_refused_claims(&id, row.state);
                    }
                    Some(reason)
                }
                None => (budget == 0)
                    .then(|| self.budget_refusal(accepted.len()))
                    .or_else(|| non_root_rerun_refusal(self, &row))
                    .or_else(|| self.restore_worktree(&row).err())
                    // Last check that changes no lane: `rearm` below already marks the row running.
                    .or_else(|| row.transcript.as_deref().and_then(|file| self.release_open_session(file).err()))
                    .or_else(|| {
                        self.orch.borrow().mark_revive_epoch();
                        match self.orch.borrow_mut().rearm(&id) {
                            Rearm::Rearmed => None,
                            Rearm::AtCapacity => {
                                Some("no daemon permit is free to run it".to_owned())
                            }
                            Rearm::Busy => Some("it is already running".to_owned()),
                            Rearm::NotTerminal => Some("it is still running".to_owned()),
                            Rearm::Unknown => Some("the daemon no longer holds it".to_owned()),
                            Rearm::TreeRefused(err) => Some(err.to_string()),
                        }
                    }),
            };
            match refused {
                Some(reason) => outcomes.push((id, Err(reason))),
                None => {
                    budget -= 1;
                    accepted.push(id);
                }
            }
        }
        // Every re-armed lane is launched before the first await, so no other task sees one marked
        // running with no worker.
        let launched: Vec<_> = accepted
            .into_iter()
            .map(|id| {
                let row = self.orch.borrow().lane(&id).cloned();
                if let Some(row) = &row {
                    self.rearm_task_child(row);
                }
                let started = row.map(|row| self.launch_resumed(&row, text, true));
                (id, started)
            })
            .collect();
        for (id, started) in launched {
            let result = match started {
                Some(started) => self
                    .row(&id)
                    .await
                    .or_else(|| self.archived_row(&id))
                    .ok_or_else(|| format!("lane {id} is missing"))
                    .map(|row| (row, started)),
                None => Err("the daemon no longer holds it".to_owned()),
            };
            outcomes.push((id, result));
        }
        outcomes.extend(
            unknown
                .into_iter()
                .map(|id| (id, Err("unknown lane".to_owned()))),
        );
        outcomes
    }

    /// Opens a fresh run for a revived `task` child in its parent's children ledger and readopts it
    /// on a loaded parent chat, so the revived run's report reaches the parent as a task result even
    /// though the restart's failure notice already closed the child's earlier run.
    fn rearm_task_child(self: &Rc<Self>, row: &Lane) {
        let (Some(child_id), _) = mail_identity(row) else {
            return;
        };
        let (dir, chat, parent_row) = if let Some(parent_id) = row.parent.clone() {
            let parent_row = self.orch.borrow().lane_or_archived(&parent_id).map(|parent| parent.into_owned());
            let transcript = parent_row.as_ref().and_then(|parent| parent.transcript.clone());
            let Some(transcript) = transcript else {
                eprintln!(
                    "frank-daemon: lane {} child {child_id} revived without parent ledger: parent lane {parent_id} has no transcript",
                    row.id
                );
                return;
            };
            let chat = self
                .live
                .borrow()
                .get(&parent_id)
                .and_then(|live| live.chat.clone());
            (transcript.with_extension(""), chat, parent_row)
        } else {
            let Some(session_id) = row.session.clone() else {
                return;
            };
            let registered = self
                .sessions
                .get()
                .and_then(std::rc::Weak::upgrade)
                .and_then(|registry| registry.session(&session_id))
                .and_then(|entry| {
                    let file = entry.descriptor().session_file.clone();
                    let chat = entry.chat();
                    file.map(|file| (file, chat))
                });
            if let Some((file, chat)) = registered {
                (file.with_extension(""), chat, None)
            } else {
                let plain = format!("{session_id}.jsonl");
                let compressed = format!("{session_id}.jsonl.zst");
                let file = row
                    .transcript
                    .as_deref()
                    .and_then(Path::parent)
                    .into_iter()
                    .flat_map(|dir| dir.ancestors().take(3))
                    .find_map(|dir| {
                        fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path()).find(|path| {
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| {
                                    name.split_once('_')
                                        .is_some_and(|(_, rest)| rest == plain || rest == compressed)
                                })
                        })
                    });
                let Some(file) = file else {
                    eprintln!(
                        "frank-daemon: lane {} child {child_id} revived without parent ledger: no session file for session {session_id}",
                        row.id
                    );
                    return;
                };
                let dir = if file.extension().is_some_and(|ext| ext == "zst") {
                    file.with_extension("").with_extension("")
                } else {
                    file.with_extension("")
                };
                (dir, None, None)
            }
        };
        let current = frank_archive::child_ledger::read(&dir)
            .into_iter()
            .find(|entry| entry.id == child_id);
        let model = current.as_ref().and_then(|entry| entry.named_model.clone());
        let label = current.as_ref().and_then(|entry| entry.label.clone());
        let start = frank_archive::child_ledger::Record::Start {
            id: child_id.clone(),
            lane: row.id.clone(),
            seat: row.seat.clone(),
            model,
            label,
            at: frank_tools_lanes::tools::task::agents::now_ms(),
        };
        if let Err(error) = frank_tools_lanes::tools::task::agents::append(&dir, &start) {
            eprintln!(
                "frank-daemon: lane {} child {child_id} children ledger start not written: {error:#}",
                row.id
            );
            return;
        }
        if let Some(chat) = chat {
            if let Err(error) = chat.readopt_children() {
                eprintln!(
                    "frank-daemon: lane {} parent readopt for child {child_id} failed: {error:#}",
                    row.id
                );
            }
        } else if let Some(parent_row) = parent_row {
            let parent_not_live = !self.live.borrow().contains_key(&parent_row.id);
            if parent_row.state == LaneState::Completed
                && parent_not_live
                && row.started_at <= parent_row.settled_at
                && self.orch.borrow().successor_anywhere(&parent_row.id).is_none()
            {
                if self.orch.borrow().lane(&parent_row.id).is_none() {
                    self.orch.borrow_mut().restore(&parent_row.id);
                }
                self.hold_after_restart(&parent_row);
            }
        }
    }

    /// The reason a listed lane cannot be continued in place, or `None` when it can. The roster row
    /// and the archived row of a lane pass the same check.
    pub(in crate::lanes) fn revive_refusal(&self, row: &Lane) -> Option<String> {
        if row.remote.is_some() {
            return Some("it ran on another machine, so it cannot be revived here".to_owned());
        }
        if !row.stopped_by_restart() {
            return Some("a daemon restart did not stop it".to_owned());
        }
        if let Some(successor) = self.orch.borrow().successor_anywhere(&row.id) {
            return Some(format!("{successor} already resumes this session"));
        }
        self.resume_blocker(row)
    }

    /// The workspace a restart left a lane: its worktree when one stands, else its parent's
    /// checkout (or outside-repo directory) with the scratch dir under its own id.
    fn reopen_workspace(&self, row: &Lane, cwd: &Path) -> Option<LaneWorkspace> {
        let owner = workspace_owner(&self.orch.borrow(), row);
        let workspace = LaneWorkspace::reopen(
            &self.lane_root(&owner, row),
            &owner,
            cwd.to_path_buf(),
            &crate::lane_workspace::Settle::of(self.settings.get::<LanesSettings>()),
            row.start_head.clone(),
        )
        .or_else(|| {
            LaneWorkspace::reopen_checkout(
                &self.workspace_root,
                &row.id,
                cwd.to_path_buf(),
                if row.write {
                    LaneCapability::Write
                } else {
                    LaneCapability::ReadOnly
                },
            )
        });
        workspace
    }

    /// Where a lane with no workspace from [`Self::reopen_workspace`] runs. A shared writer's launch
    /// resolved its path (`allocate_request`), and the directory is part of its stored prompt's key.
    /// A reader gets here only outside a repository, where its launch kept the path the row names.
    fn unreopened_cwd(row: &Lane, cwd: &Path) -> PathBuf {
        let resolved = row.write.then(|| cwd.canonicalize().ok()).flatten();
        resolved.unwrap_or_else(|| cwd.to_path_buf())
    }

    /// Builds the chat of a lane a restart stopped, on the session file it was writing, and runs
    /// `task` in it. A lane that was still queued has no such file and starts from its saved brief
    /// instead of `task`. The caller has checked [`Self::resume_blocker`] and holds the lane's permit.
    /// `revived` is a `revive --batch`, which takes a new place in its group; a restart's resume
    /// already holds the one `restore_places` took.
    fn launch_resumed(self: &Rc<Self>, row: &Lane, task: &str, revived: bool) -> Started {
        let lane = row.id.clone();
        let queued = self.queued_local(row);
        let session = row.transcript.clone();
        let Some(cwd) = row.cwd.clone() else {
            unreachable!("resume_blocker checks the working directory first");
        };
        // A write lane's worktree is where its uncommitted work is. A read-only lane shares the
        // checkout and left only its scratch dir; a pinned read-only lane keeps the worktree its
        // base was checked out into.
        let workspace = self.reopen_workspace(row, &cwd);
        let run_cwd = workspace.as_ref().map_or_else(
            || Self::unreopened_cwd(row, &cwd),
            |workspace| workspace.cwd().to_path_buf(),
        );
        // Only a worktree's cwd goes in `worktrees`: a shared writer's checkout cwd would
        // mislabel the parent checkout as this lane's branch worktree in `record_head`.
        if let Some(workspace) = workspace
            .as_ref()
            .filter(|workspace| workspace.has_worktree())
        {
            self.worktrees
                .borrow_mut()
                .insert(lane.clone(), workspace.cwd().to_path_buf());
            self.record_head(&lane);
        }
        let shell = self.lane_shell(
            &lane,
            workspace.as_ref(),
            row.write,
            &row.seat,
            row.priority.as_deref(),
        );
        let (agent, parent) = mail_identity(row);
        // A resumed `task` child's hub row is its child id, not the lane id its shell carries, so the
        // map a fresh spawn fills must hold it again for the shell's `frank msg root` to speak as it.
        if let Some(agent) = &agent {
            self.task_born.borrow_mut().insert(lane.clone(), agent.clone());
        }
        let mail = self
            .mail_for(
                &lane,
                &row.seat,
                row.model.as_deref(),
                &cwd,
                agent,
                parent,
                "",
            )
            .map(|mail| Self::report_sink(mail, row.report_to.as_deref()));
        let concurrency = self
            .restored_places
            .borrow()
            .contains_key(&lane)
            .then(|| self.queued_group(&lane))
            .flatten();
        let cancel = CancellationToken::new();
        let (ready, started) = tokio::sync::oneshot::channel();
        let (report, _) = watch::channel::<Option<LaneReport>>(None);
        self.live.borrow_mut().insert(
            lane.clone(),
            Live {
                cancel: cancel.clone(),
                chat: None,
                pending: Vec::new(),
                steer_host: Some((run_cwd.clone(), row.profile.clone(), row.trust)),
                report,
                held: false,
                hold: None,
                step: None,
            },
        );
        self.counts
            .borrow_mut()
            .insert(lane.clone(), Counts::default());
        let transcripts = session
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(|| cwd.clone(), Path::to_path_buf);
        let task = queued.as_ref().map_or(task, |queued| queued.task.as_str());
        // A rebuilt replay that conflicted left its note in the lane dir (`reopen` picked it up):
        // the resumed lane reads it first, so the conflict is never only on the daemon's stderr.
        let task = match workspace.as_ref().and_then(|workspace| workspace.wip_note()) {
            Some(note) => format!("{note}\n\n{task}"),
            None => task.to_owned(),
        };
        let lane_folder = workspace
            .as_ref()
            .and_then(|workspace| workspace.lane_dir())
            .map(|dir| dir.to_path_buf());
        let context = durable_context(&self.orch.borrow(), &lane, workspace.as_ref());
        let mut job = Job {
            lane: lane.clone(),
            task,
            lane_folder,
            seat: row.seat.clone(),
            // A seat-resolved lane resumes with no model, so its chat re-resolves the seat's full
            // chain; a lane the spawn named a model for resumes pinned to it.
            model: row.launch_model.clone(),
            chain: row.chain.clone(),
            thinking: None,
            approval_mode: row.approval_mode,
            approval_target: row.approval_target.clone(),
            // A resumed lane keeps the queue instant its session header already carries:
            // the archive reads it from the header, so None here records no new one and the
            // original queue wait survives the resume.
            queued_at_ms: None,
            cwd: run_cwd,
            workspace,
            cancel,
            shell,
            mail,
            concurrency,
            lane_index: None,
            board_parent: row
                .session
                .clone()
                .or_else(|| row.parent.clone())
                .unwrap_or_else(|| lane.clone()),
            transcripts,
            resume: session,
            // A lane still queued for a slot starts from its saved text, which a revive may have given it.
            rerun_waits: !revived && queued.is_none(),
            tools: row.tool_ceiling.clone(),
            profile: row.profile.clone(),
            trust: row.trust,
            context,
            jobs_journal: Some(self.journal_path(&lane)),
            budget: lane_caps(row.budget),
            // The resumed lane's own level was capped at admission, so it re-enters uncapped, as a
            // revive does.
            delegation: None,
            ready: Some(ready),
        };
        if let Some(queued) = queued {
            // A row that has not run holds a level only when `frank lane model` set one.
            job.thinking = row
                .thinking
                .as_deref()
                .and_then(ThinkingLevel::from_name)
                .or(queued.thinking);
            job.queued_at_ms = queued.queued_at_ms;
            job.transcripts = queued.transcripts;
            job.resume = queued.resume;
            job.board_parent = queued.board_parent;
            job.context = queued.context;
            job.delegation = queued.delegation;
            job.lane_index = queued.lane_index;
        }
        if revived && let Some(session) = row.session.clone() {
            job.concurrency = self.rejoin_group(session, &job);
        }
        let on_disk = lane_files::written();
        // Past every refusal (permit, tree capacity, resume blocker): the lane is admitted in
        // this checkout, so a rebuilt replay's source wip ref -- recorded in the lane dir and
        // reopened onto the workspace -- can be consumed now. job.wip_note is delivered with
        // the rebuilt task below; a wake/run that never starts leaves both for the retry.
        let consumed = job.workspace.as_mut().and_then(LaneWorkspace::consume_applied_wip);
        let lane_run = job.lane.clone();
        let scope = self.lane_scope();
        self.first_resumed_turns.borrow_mut().insert(lane.clone());
        let me = Rc::clone(self);
        crate::slow_step::spawn_named("resume_launched_lane", frank_proc::process_groups::owned(scope, lane_run, async move {
            // A panic or a cancel would otherwise leave the slot taken for the daemon's life.
            let _leave = BudgetLeave {
                rt: Rc::clone(&me),
                lane,
            };
            // Before the run, so the delete is over before this lane's own save reads the ref.
            if let Some(consumed) = consumed {
                let _ = consumed.await;
            }
            // The start `rejoin_group` saved is on disk before the run.
            on_disk.await;
            Rc::clone(&me).run(job).await;
        }));
        started
    }

    /// Settle a listed row the restart cannot continue, naming the reason, so `frank lane list` stops
    /// showing it as running.
    fn give_up(&self, lane: &str, reason: &str) {
        eprintln!("frank-daemon: lane {lane} not resumed: {reason}");
        // Stamped as a casualty before the settle, as `settle_lane` does, so the settle's prune keeps
        // the lane's settled children (`Orch::retirable`) while the held row is their parent.
        let failure = format!("{NOT_RESUMED}: {reason}");
        {
            let mut orch = self.orch.borrow_mut();
            orch.mark_casualty(lane);
            orch.settle(lane, LaneOutcome::Failed(failure.clone()), None);
            orch.set_error_full(lane, failure);
        }
        self.record_job_labels(lane, None);
        self.forget_queued(lane);
        release_claims(lane);
        let grace = Duration::from_millis(
            self.settings.get::<frank_settings::bash::BashSettings>().kill_grace_ms,
        );
        crate::lanes::settle::spawn_stop_lane(self.lane_scope(), lane.to_owned(), grace);
        discard_journal(&self.journal_path(lane), self.agent_dir());
    }

    /// Runs a held lane once more on the chat its hold kept, so the completions its children
    /// queued reach the model and a steer between runs is read. The hold gives the run the
    /// lane's own hub mail and worktree. The error answers the sender, so a wake the daemon
    /// cannot start is not reported as a delivered steer.
    pub(super) fn wake_lane(self: &Rc<Self>, lane: &str) -> Result<(), String> {
        self.wake_restored_lane(lane, false)
    }

    /// [`Self::wake_lane`] for a caller that may have checked the lane's worktree out again itself,
    /// which `restored` says, so the run is told of the new tree.
    pub(super) fn wake_restored_lane(self: &Rc<Self>, lane: &str, restored: bool) -> Result<(), String> {
        if let Some(refusal) = pause_refusal(&self.daemon_dir) {
            return Err(refusal);
        }
        // Everything that can fail runs before `rearm`, so a wake that does not start leaves the
        // lane's row, hold, permit and tree slot untouched.
        let Some(row) = self.orch.borrow().lane(lane).cloned() else {
            return Err(format!("{}{lane}", frank_types::LANE_UNKNOWN));
        };
        let Some(cwd) = row.cwd.clone() else {
            return Err(format!(
                "lane {lane} has no working directory to continue in"
            ));
        };
        let Some((cancel, chatless)) = ({
            let live = self.live.borrow();
            live.get(lane).and_then(|lane_live| {
                // Only a hold that has not been woken takes the run. `held` stays set until the
                // run's `converse` takes the chat, so the wake continues the held chat and not
                // a fresh build; a second wake reads the hold gone and reports not running.
                if !lane_live.held {
                    return None;
                }
                Some((lane_live.cancel.clone(), lane_live.chat.is_none()))
            })
        }) else {
            return Err(format!("lane {lane} {}", frank_types::LANE_NOT_RUNNING));
        };
        let rebuilt = self
            .restore_for_wake(&row)
            .map_err(|reason| format!("lane {lane} not woken: {reason}"))?
            || restored;
        // A held lane's row settles terminal before the hold, so a wake takes a slot again like a revive: it stops at the non-root line, and the hold retries it on the next poll.
        if let Some(message) = non_root_rerun_refusal(self, &row) {
            return Err(message);
        }
        match self.orch.borrow_mut().rearm(lane) {
            crate::orch::registry::Rearm::Rearmed => {}
            // A run is already on the lane: the steer sits in its steering buffer.
            crate::orch::registry::Rearm::Busy | crate::orch::registry::Rearm::NotTerminal => {
                return Ok(());
            }
            crate::orch::registry::Rearm::Unknown => {
                return Err(format!("{}{lane}", frank_types::LANE_UNKNOWN));
            }
            crate::orch::registry::Rearm::AtCapacity => {
                return Err(format!(
                    "lane {lane} waits for a daemon lane permit; steer it again once one frees"
                ));
            }
            crate::orch::registry::Rearm::TreeRefused(err) => return Err(err.to_string()),
        }
        // The hold leaves its live entry only once the lane is re-armed, so a refused wake keeps the hold and its workspace.
        // Taking it transfers ownership at this instant: the old hold task reads the entry's
        // hold identity, so from here it owns nothing and will neither sweep nor remove the
        // entry, even though this run's converse has not yet cleared `held`.
        let hold = self
            .live
            .borrow_mut()
            .get_mut(lane)
            .and_then(|lane_live| lane_live.hold.take());
        // The run's own report is the one a follower waits for; run one's report would answer a
        // new follow at once with stale output.
        if let Some(live) = self.live.borrow().get(lane) {
            live.report.send_replace(None);
        }
        let mut hold = hold;
        let mut workspace = hold.as_mut().and_then(|hold| hold.workspace.take());
        if workspace.is_none() {
            workspace = self.reopen_workspace(&row, &cwd);
        }
        if let Some(workspace) = workspace
            .as_ref()
            .filter(|workspace| workspace.has_worktree())
        {
            self.worktrees
                .borrow_mut()
                .insert(lane.to_owned(), workspace.cwd().to_path_buf());
            // The woken row needs the branch too, or a restarted unit reads as an other lane.
            self.record_head(lane);
        }
        let shell = self.lane_shell(
            lane,
            workspace.as_ref(),
            row.write,
            &row.seat,
            row.priority.as_deref(),
        );
        let mail = hold.and_then(|hold| hold.mail).or_else(|| {
            let (agent, parent) = mail_identity(&row);
            self.mail_for(
                lane,
                &row.seat,
                row.model.as_deref(),
                &cwd,
                agent,
                parent,
                "",
            )
            .map(|mail| Self::report_sink(mail, row.report_to.as_deref()))
        });
        // The hold kept the hub agent, parked when run one ended; the wake run speaks as it
        // again, so it is bound and running before the run's tools send or the tail posts.
        if let Some(mail) = &mail {
            mail.hub.bind_agent(
                &mail.agent,
                &row.seat,
                row.model.as_deref().unwrap_or_default(),
            );
            mail.hub.set_state(&mail.agent, AgentState::Running);
        }
        // The wake run reports its own tallies; the lane's yield and settled output carry over, so a
        // wake run that ends without a new yield keeps the result already delivered.
        self.counts
            .borrow_mut()
            .entry(lane.to_owned())
            .and_modify(Counts::next_run)
            .or_default();
        let transcripts = row.transcript.clone().map_or_else(
            || cwd.clone(),
            |path| path.parent().map_or_else(|| cwd.clone(), Path::to_path_buf),
        );
        let gone = if row.write { GONE_WORKTREE } else { GONE_READER_WORKTREE };
        let task = if rebuilt { format!("{WAKE}\n\n{gone}") } else { WAKE.to_owned() };
        let task = match workspace.as_ref().and_then(|workspace| workspace.wip_note()) {
            Some(note) => format!("{note}\n\n{task}"),
            None => task,
        };
        let lane_folder = workspace
            .as_ref()
            .and_then(|workspace| workspace.lane_dir())
            .map(|dir| dir.to_path_buf());
        let context = durable_context(&self.orch.borrow(), lane, workspace.as_ref());
        let job = Job {
            lane: lane.to_owned(),
            lane_folder,
            task,
            seat: row.seat.clone(),
            // Same rule as a resume: the seat's chain unless the spawn pinned a model.
            model: row.launch_model.clone(),
            chain: row.chain.clone(),
            thinking: None,
            approval_mode: row.approval_mode,
            approval_target: row.approval_target.clone(),
            // A wake runs a lane whose header is written fresh here, so it carries no queue
            // instant; the archive then records queued_at_ms = started_ms and the wait reads 0.
            queued_at_ms: None,
            cwd: workspace.as_ref().map_or_else(
                || Self::unreopened_cwd(&row, &cwd),
                |workspace| workspace.cwd().to_path_buf(),
            ),
            workspace,
            cancel,
            shell,
            mail,
            concurrency: None,
            lane_index: None,
            board_parent: row
                .session
                .clone()
                .or_else(|| row.parent.clone())
                .unwrap_or_else(|| lane.to_owned()),
            transcripts,
            // A hold made again after a restart has no chat, so the run continues the saved session.
            resume: row.transcript.clone().filter(|_| chatless),
            rerun_waits: false,
            tools: row.tool_ceiling.clone(),
            profile: row.profile,
            trust: row.trust,
            context,
            jobs_journal: Some(self.journal_path(lane)),
            budget: lane_caps(row.budget),
            delegation: None,
            ready: None,
        };
        // Past `rearm`: the wake is admitted, so a rebuilt replay's source wip ref is consumed.
        let mut job = job;
        let consumed = job.workspace.as_mut().and_then(LaneWorkspace::consume_applied_wip);
        let lane_run = lane.to_owned();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("resume_woken_lane", frank_proc::process_groups::owned(
            self.lane_scope(),
            lane_run,
            async move {
                // Before the run, so the delete is over before this lane's own save reads the ref.
                if let Some(consumed) = consumed {
                    let _ = consumed.await;
                }
                runtime.run(job).await;
            },
        ));
        Ok(())
    }
}

/// The clock skew a stamp may lead the boot's reading by before it stops counting as fresh. Lifted
/// from a reference harness's revival gate (crates/pa-daemon/src/revival_gate.rs:17, REVIVAL_CLOCK_SKEW_MS).
const RESTART_CLOCK_SKEW: Duration = Duration::from_secs(60);

/// The least time between two sweeps of settled lanes' cargo output on the retire timer.
const TARGET_SWEEP_EVERY_SECS: u64 = 60;
const TARGET_SWEEP_EVERY: Duration = Duration::from_secs(TARGET_SWEEP_EVERY_SECS);

/// The least time between two retire maintenance sweeps on the retire timer.
const RETIRE_SWEEP_EVERY: Duration = TARGET_SWEEP_EVERY;

/// Load a lane's durable context and resolve any repo-root markers against its worktree root.
fn durable_context(orch: &crate::orch::Orch, lane: &str, workspace: Option<&LaneWorkspace>) -> Option<String> {
    let context = orch.context(lane)?;
    let Some(tree) = workspace.and_then(LaneWorkspace::worktree) else {
        return Some(context);
    };
    let cwd = workspace.map(LaneWorkspace::cwd).unwrap_or(tree.as_path());
    let resolved = super::remote::from_repo_root(context.clone(), &tree, cwd);
    if resolved != context {
        orch.record_context(lane, Some(&resolved));
    }
    Some(resolved)
}

/// The same question `resume_blocker` asks, for a write lane with its own checkout: it keeps a
/// worktree still on disk, otherwise it requires the lane's ref to resolve exactly as the blocker
/// resolves it with `lane_tip`. It asks the shared prechecks first, so the rows the handover restores
/// the branch of are the rows the restart resumes.
fn restorable_worktree(row: &Lane, owner: &str, workspace_root: &Path) -> bool {
    if !row.write
        || row.shares_checkout
        || (row.branch.is_none() && row.start_head.is_none())
        || LaneRuntime::resume_precheck(row, false).is_some()
    {
        return false;
    }
    let Some(cwd) = row.cwd.as_deref() else {
        return false;
    };
    worktree_kept(&workspace_root.join(owner), true)
        || crate::lane_workspace::lane_tip(cwd, owner, row.branch.as_deref()).is_ok()
}

/// Whether a settled row's session file is still there, so it is revivable: `settle_lane` says so,
/// and `frank lane revive` re-adopts the journal such a row keeps.
fn saves_session(row: &Lane) -> bool {
    row.transcript.as_ref().is_some_and(|path| path.exists())
}

/// Whether a lane was mid-tool when the daemon died: the newest assistant message on its branch holds a
/// tool call that no tool result answers. A non-bash tool or a wait on children writes nothing while it
/// runs, so the transcript's age says nothing about idleness. Read-only; a transcript that cannot be
/// read is not open.
fn tool_call_open(path: &Path) -> bool {
    let Ok(manager) = SessionManager::open_read_only(path) else {
        return false;
    };
    let mut answered = HashSet::new();
    for message in manager.branch_messages_newest_first() {
        match message {
            Ok(Message::ToolResult(result)) => {
                answered.insert(result.tool_call_id);
            }
            Ok(Message::Assistant(assistant)) => {
                return assistant.content.iter().any(|block| {
                    matches!(block, AssistantContent::ToolCall(call) if !answered.contains(&call.id))
                });
            }
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Whether a lane whose transcript was last written at `at` resumes on a crash start. `max_age_secs`
/// is `daemon.restartResumeMaxAgeSecs`; 0 turns the age check off. A missing time is not fresh: a
/// stamp that cannot be read proves nothing, so uncertainty never resumes a lane.
fn fresh(at: Option<SystemTime>, now: SystemTime, max_age_secs: u64) -> bool {
    if max_age_secs == 0 {
        return true;
    }
    at.is_some_and(|at| {
        at <= now + RESTART_CLOCK_SKEW
            && now.duration_since(at).unwrap_or(Duration::ZERO) <= Duration::from_secs(max_age_secs)
    })
}

/// Splits the rows a crash left `Running` into the lanes to resume and the lanes to settle, and
/// counts the stale rows among the settled ones. A fresh row, or one `kept` holds, resumes shallowest
/// first, up to `budget`; a stale row settles without spending the budget, and so does a row past it.
fn split_crash_rows(
    rows: Vec<Lane>,
    now: SystemTime,
    max_age_secs: u64,
    budget: usize,
    kept: impl Fn(&Lane) -> bool,
) -> (Vec<Lane>, Vec<Lane>, usize) {
    let (mut fresh_rows, stale): (Vec<Lane>, Vec<Lane>) = rows
        .into_iter()
        .partition(|row| fresh(transcript_mtime(row), now, max_age_secs) || kept(row));
    let stale_count = stale.len();
    fresh_rows.sort_by_key(|row| row.depth);
    let mut settle = fresh_rows.split_off(budget.min(fresh_rows.len()));
    settle.extend(stale);
    (fresh_rows, settle, stale_count)
}

/// A short disk's line: the free space against the floor, then the caller's `hold` account of
/// the lanes it holds (what settles, what stays revivable, what resumes).
pub fn floor_hold_line(disk: &frank_loadbalance::disk::DiskFloor, hold: &str) -> String {
    let free = disk
        .free_bytes
        .map_or(0.0, |free| free as f64 / frank_loadbalance::disk::GIB as f64);
    format!(
        "disk under the floor: {free:.1} GiB free on {}, below gate.diskFloorGb = {}; {hold}",
        disk.dir.display(),
        disk.floor_gb
    )
}
