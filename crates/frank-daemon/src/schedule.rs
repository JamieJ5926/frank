//! Recurring schedules: the JSON store, the 1 s tick that fires each due row, and the cron arithmetic.
//! A row with a `spawn` fires a lane through the lane spawn path. A row with a `command` runs that plain
//! command on a thread of its own, keeps its last output and exit code, and starts its `spawn` agent (when
//! it names one) only when the run fails: a run fails on an exit code other than 0 or one of its `okExit` codes,
//! a time limit, or a line of its output that contains `FAILED` as a whole word (or as `FAILED:`).
//!
//! Source: old Frank `crates/frank_daemon/src/schedule.rs` (earlier Frank release 362917b0), lifted with the
//! delivery sinks removed (v2 has none): a fire spawns a lane, and the lane's result reaches its
//! owner the way any lane's does. The one-waiting-fire rule follows the reference harness
//! `crates/pa-daemon/src/scheduled_jobs.rs:153-167`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use frank_panel_wire::{LaneActivity, ScheduleResultView, ScheduleView};
use frank_proc::process_groups::{Pgid, kill_group};
use frank_rpc::commands::schedule::{CommandResult, CommandSpec, Schedule, ScheduleAction, Spec};
use frank_rpc::commands::spawn_lane::SpawnLaneRequest;
use frank_rpc::protocol::LaneTarget;
use frank_settings::gate::GateSettings;
use frank_types::{LaneTrigger, now_ms};

use crate::lanes::activity::{self, Slots};
use crate::lanes::runtime::{Counts, LaneRuntime, SpawnFailure};
use crate::orch::registry::Lane;
use crate::refill_feed::{last_line, read_pipe, wait_bounded};

/// The file under the daemon directory that holds the schedules.
pub(crate) const FILE: &str = "schedules.json";

/// A run fails when an output line contains this word as a whole word, or as `FAILED:`, even with exit code 0.
/// The reclaim scripts print `FAILED to remove ...` behind a size column, and `FAILED land state: ...`, so a run
/// that could not reclaim something fails.
pub(crate) const FAIL_MARKER: &str = "FAILED";

/// The last bytes of a command run's output kept on its row.
const COMMAND_OUTPUT_BYTES: usize = 65536;

/// One finished command run, sent from its thread to the tick.
struct CommandDone {
    id: String,
    result: CommandResult,
    /// A line of the full output contained FAIL_MARKER as a whole word or as `FAILED:`.
    marked_failed: bool,
}

/// Clears `firing` when the fire ends, also when its start unwinds.
struct Firing<'a>(&'a RefCell<Option<String>>);
impl Drop for Firing<'_> {
    fn drop(&mut self) {
        *self.0.borrow_mut() = None;
    }
}

/// Why a due row did not fire.
enum Miss {
    /// `Starter::hold` put the fire off. The row stays due.
    Held,
    /// Admission refused the start, so the fire is put off to this time.
    Refused(u64),
    /// The start failed, so this fire is skipped and the row is next due at this time.
    Failed(u64),
}

/// The schedule rows, held in memory with one owner. Each change is saved with `durable_write`. A save
/// re-reads the file and merges: user-owned fields (`spec`, `spawn`, `command`) come from disk, runtime
/// fields (`last_result` included) from memory, and a file it cannot parse is never overwritten. A command
/// row runs its command on a thread of its own (`start_command`); its result comes back through `completions`.
pub(crate) struct Schedules {
    path: PathBuf,
    rows: RefCell<Vec<Schedule>>,
    /// The rows as of the last successful save, or the loaded rows. A save compares memory with this to tell
    /// a row the daemon added or removed from one an external edit changed.
    saved: RefCell<Vec<Schedule>>,
    firing: RefCell<Option<String>>,
    /// Why the file could not be read or parsed. Every op answers with it, the tick fires nothing,
    /// and the file is never overwritten.
    unreadable: Option<String>,
    /// Serialises mutators across the save's await, so two saves never snapshot the same rows and interleave.
    lock: tokio::sync::Mutex<()>,
    /// The rows' last lanes that are idle now, each with when `cut_idle` first found it so. A lane found
    /// busy leaves, so a wait that emits no event restarts the clock when it ends.
    idle: RefCell<BTreeMap<String, u64>>,
    /// The rows whose command thread runs now. In memory only: a fire is saved before its run starts.
    running_commands: RefCell<BTreeSet<String>>,
    /// Results sent back from the command threads, drained by `tick`.
    completions: Arc<Mutex<Vec<CommandDone>>>,
    /// The process group of each command run now going, by row id. A stop kills them (`kill_commands`).
    command_pgids: Arc<Mutex<BTreeMap<String, Pgid>>>,
}

impl Schedules {
    /// The schedules at `path`, each interval row raised to `min_interval_ms` (see `clamp_row`).
    /// A missing file is an empty list.
    pub(crate) fn load(path: PathBuf, min_interval_ms: u64) -> Schedules {
        let (mut rows, unreadable) = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<Schedule>>(&bytes) {
                Ok(rows) => (rows, None),
                Err(error) => (
                    Vec::new(),
                    Some(format!("{} cannot be parsed: {error}", path.display())),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(error) => (
                Vec::new(),
                Some(format!("{} cannot be read: {error}", path.display())),
            ),
        };
        for row in &mut rows {
            clamp_row(row, min_interval_ms);
        }
        if let Some(text) = &unreadable {
            eprintln!("frank-daemon: schedules: {text}");
        }
        Schedules {
            path,
            saved: RefCell::new(rows.clone()),
            rows: RefCell::new(rows),
            firing: RefCell::new(None),
            unreadable,
            lock: tokio::sync::Mutex::new(()),
            idle: RefCell::new(BTreeMap::new()),
            running_commands: RefCell::new(BTreeSet::new()),
            completions: Arc::new(Mutex::new(Vec::new())),
            command_pgids: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Applies one op. Add returns the added row, List every row, Remove the removed row.
    pub(crate) async fn apply(
        &self,
        action: ScheduleAction,
        now_ms: u64,
        min_interval_ms: u64,
    ) -> Result<Vec<Schedule>, String> {
        let _guard = self.lock.lock().await;
        if let Some(text) = &self.unreadable {
            return Err(text.clone());
        }
        match action {
            ScheduleAction::List => Ok(self.rows.borrow().clone()),
            ScheduleAction::Remove { id } => {
                if self.firing.borrow().as_deref() == Some(id.as_str()) {
                    return Err(format!(
                        "schedule {id} is firing; remove it once its lane has started"
                    ));
                }
                let mut next = self.rows.borrow().clone();
                let Some(at) = next.iter().position(|row| row.id == id) else {
                    return Err(format!("no schedule {id}"));
                };
                let removed = next.remove(at);
                self.save(&mut next, min_interval_ms).await?;
                *self.rows.borrow_mut() = next;
                Ok(vec![removed])
            }
            ScheduleAction::Add {
                id,
                spec,
                spawn,
                command,
            } => {
                validate(&spec, min_interval_ms)?;
                if spawn.is_none() && command.is_none() {
                    return Err("a schedule needs a task or a command".to_owned());
                }
                let mut next = self.rows.borrow().clone();
                let id = match id {
                    Some(id) => {
                        if next.iter().any(|row| row.id == id) {
                            return Err(format!("duplicate id {id}"));
                        }
                        id
                    }
                    None => mint_id(&next)?,
                };
                if let Some(spawn) = &spawn {
                    validate_spawn(spawn)?;
                }
                if let Some(command) = &command {
                    validate_command(command)?;
                }
                let next_due_ms = next_due(&spec, now_ms)?;
                let schedule = Schedule {
                    id,
                    spec,
                    spawn: spawn.map(|spawn| *spawn),
                    command,
                    next_due_ms,
                    last_fired_ms: None,
                    last_lane: None,
                    last_error: None,
                    consecutive_failures: 0,
                    clamped_from_ms: None,
                    last_result: None,
                };
                next.push(schedule.clone());
                self.save(&mut next, min_interval_ms).await?;
                *self.rows.borrow_mut() = next;
                Ok(vec![schedule])
            }
        }
    }

    /// The rows as the panel document lists them, the next due first.
    pub(crate) fn panel_views(&self) -> Vec<ScheduleView> {
        let mut views: Vec<ScheduleView> = self
            .rows
            .borrow()
            .iter()
            .map(|row| {
                let (every_ms, cron) = match &row.spec {
                    Spec::Interval { every_ms } => (Some(*every_ms), None),
                    Spec::Cron { expression } => (None, Some(expression.clone())),
                };
                ScheduleView {
                    id: row.id.clone(),
                    label: row.spawn.as_ref().and_then(|spawn| spawn.label.clone()),
                    every_ms,
                    cron,
                    next_due_ms: row.next_due_ms,
                    last_fired_ms: row.last_fired_ms,
                    last_lane: row.last_lane.clone(),
                    last_error: row.last_error.clone(),
                    last_result: row.last_result.as_ref().map(|result| ScheduleResultView {
                        exit_code: result.exit_code,
                        timed_out: result.timed_out,
                        output: result.output.clone(),
                        at_ms: result.at_ms,
                    }),
                }
            })
            .collect();
        views.sort_by_key(|view| view.next_due_ms);
        views
    }

    /// Whether `lane` is the `last_lane` of any schedule row.
    pub(crate) fn is_last_lane(&self, lane: &str) -> bool {
        self.rows
            .borrow()
            .iter()
            .any(|row| row.last_lane.as_deref() == Some(lane))
    }

    /// Counts the result of a scheduled run on its row: a failed run raises `consecutive_failures` and names
    /// `failure`, a completed run clears both. Only the row's last lane counts. A command row is left as it is:
    /// its command run owns `last_error` and `consecutive_failures`, and the failure agent's outcome stays on its lane.
    pub(crate) async fn settle_run(&self, lane: &str, failure: Option<&str>, min_interval_ms: u64) {
        let Some(id) = self.row_of_last_lane(lane) else {
            return;
        };
        if self.find(&id).is_some_and(|row| row.command.is_some()) {
            return;
        }
        self.update(&id, min_interval_ms, |row| match failure {
            Some(error) => {
                row.last_error = Some(error.to_owned());
                row.consecutive_failures = row.consecutive_failures.saturating_add(1);
            }
            None => {
                row.last_error = None;
                row.consecutive_failures = 0;
            }
        })
        .await;
    }

    /// Hands a row's last lane from `from` to `to`, the restart that replaces it, so the restart's result is the one counted.
    pub(crate) async fn retarget(&self, from: &str, to: &str, min_interval_ms: u64) {
        let Some(id) = self.row_of_last_lane(from) else {
            return;
        };
        self.update(&id, min_interval_ms, |row| row.last_lane = Some(to.to_owned()))
            .await;
    }

    fn row_of_last_lane(&self, lane: &str) -> Option<String> {
        self.rows
            .borrow()
            .iter()
            .find(|row| row.last_lane.as_deref() == Some(lane))
            .map(|row| row.id.clone())
    }

    /// Whether the daemon holds a schedule open: one readable row exists, so it does not idle-exit.
    pub(crate) fn holds_daemon(&self) -> bool {
        self.unreadable.is_none() && !self.rows.borrow().is_empty()
    }

    /// Fires every row due at `now_ms`, one at a time. A row is never borrowed across the start. A row stored below
    /// `min_interval_ms` is raised to it first, and a refused fire retries after it. A command row's run is
    /// started on its own thread, and the results that came back since the last tick are recorded first.
    pub(crate) async fn tick<S: Starter>(
        &self,
        now_ms: u64,
        min_interval_ms: u64,
        clock: &dyn Fn() -> u64,
        starter: &S,
    ) {
        if self.unreadable.is_some() {
            return;
        }
        let done = std::mem::take(&mut *self.completions.lock().unwrap_or_else(|e| e.into_inner()));
        for done in done {
            self.apply_command_done(done, starter, min_interval_ms)
                .await;
        }
        for row in self.rows.borrow_mut().iter_mut() {
            clamp_row(row, min_interval_ms);
        }
        let due: Vec<String> = self
            .rows
            .borrow()
            .iter()
            .filter(|row| row.next_due_ms <= now_ms)
            .map(|row| row.id.clone())
            .collect();
        for id in due {
            let Some(row) = self.find(&id) else {
                continue;
            };
            // A row added under a due row's id during an earlier fire's await is not due yet.
            if row.next_due_ms > now_ms {
                continue;
            }
            let command = row.command.clone();
            if command.is_none()
                && let Some(reason) = starter.hold(&row)
            {
                self.set_error(
                    &id,
                    row.last_error.as_deref(),
                    &reason,
                    Miss::Held,
                    min_interval_ms,
                )
                .await;
                continue;
            }
            // A held command row stays due and does not count a failure.
            if command.is_some()
                && let Some(reason) = starter.hold_command()
            {
                self.set_error(
                    &id,
                    row.last_error.as_deref(),
                    &reason,
                    Miss::Held,
                    min_interval_ms,
                )
                .await;
                continue;
            }
            let (fire_next, fire_error) = next_or_never(&row.spec, now_ms);
            if let Some(error) = &fire_error {
                eprintln!("frank-daemon: schedule {id}: {error}");
            }
            if let Err(error) = self
                .record(&id, min_interval_ms, |r| r.next_due_ms = fire_next)
                .await
            {
                if row.last_error.as_deref() != Some(error.as_str()) {
                    eprintln!("frank-daemon: schedule {id}: {error}");
                    self.note_error(&id, &error);
                }
                continue;
            }
            if let Some(command) = command {
                // A run still going, or the row's last lane still running, skips this fire.
                let busy = self.running_commands.borrow().contains(&id)
                    || row
                        .last_lane
                        .as_deref()
                        .is_some_and(|lane| starter.lane_running(lane));
                if !busy {
                    self.running_commands.borrow_mut().insert(id.clone());
                    self.start_command(&id, &command);
                }
                continue;
            }
            let Some(mut spawn) = row.spawn.clone() else {
                continue;
            };
            if spawn.label.as_deref().is_none_or(str::is_empty) {
                spawn.label = Some(id.clone());
            }
            *self.firing.borrow_mut() = Some(id.clone());
            let result = {
                let _firing = Firing(&self.firing);
                starter.start(&id, spawn).await
            };
            match result {
                Ok(lane) => {
                    self.update(&id, min_interval_ms, |row| {
                        row.last_fired_ms = Some(now_ms);
                        row.last_lane = Some(lane);
                    })
                    .await;
                }
                // A refusal from admission retries once per min_interval_ms.
                Err(failure) if failure.refused => {
                    self.set_error(
                        &id,
                        row.last_error.as_deref(),
                        &failure.message,
                        Miss::Refused(clock().saturating_add(min_interval_ms)),
                        min_interval_ms,
                    )
                    .await;
                }
                // Any other failure skips this fire, so a broken row does not retry every second.
                Err(failure) => {
                    self.set_error(
                        &id,
                        row.last_error.as_deref(),
                        &failure.message,
                        Miss::Failed(fire_next),
                        min_interval_ms,
                    )
                    .await;
                }
            }
        }
    }

    /// Records a finished command run on its row. A failed run leaves its error and counts a failure; when the
    /// row names an agent, the agent starts with the run's output in its task. A row without one only stays failed.
    async fn apply_command_done<S: Starter>(
        &self,
        done: CommandDone,
        starter: &S,
        min_interval_ms: u64,
    ) {
        self.running_commands.borrow_mut().remove(&done.id);
        let Some(row) = self.find(&done.id) else {
            return;
        };
        // A run that exits with one of the row's `okExit` codes succeeds; a signal (no code) fails.
        let ok_exit = row
            .command
            .as_ref()
            .map(|c| c.ok_exit.as_slice())
            .unwrap_or(&[]);
        let exit_ok =
            matches!(done.result.exit_code, Some(code) if code == 0 || ok_exit.contains(&code));
        let failed = done.marked_failed || done.result.timed_out || !exit_ok;
        let error = failed.then(|| failure_summary(&done.result));
        self.update(&done.id, min_interval_ms, |row| {
            row.last_fired_ms = Some(done.result.at_ms);
            row.last_result = Some(done.result.clone());
            row.last_error.clone_from(&error);
            row.consecutive_failures = if failed {
                row.consecutive_failures.saturating_add(1)
            } else {
                0
            };
        })
        .await;
        if !failed {
            return;
        }
        let Some(mut request) = row.spawn.clone() else {
            return;
        };
        if let Some(reason) = starter.hold(&row) {
            self.update(&done.id, min_interval_ms, |row| {
                row.last_error = Some(reason)
            })
            .await;
            return;
        }
        if let Some(reason) = starter.hold_command() {
            self.update(&done.id, min_interval_ms, |row| {
                row.last_error = Some(format!("{reason}; the failure agent was not started"));
            })
            .await;
            return;
        }
        let argv = row
            .command
            .as_ref()
            .map(|command| command.argv.join(" "))
            .unwrap_or_default();
        let exit = done
            .result
            .exit_code
            .map_or_else(|| "none".to_owned(), |code| code.to_string());
        let timeout = if done.result.timed_out { "yes" } else { "no" };
        let task = format!(
            "{}\n\nThe scheduled command `{argv}` failed (exit {exit}, timeout {timeout}). Output:\n{}",
            request.task, done.result.output
        );
        request.task = task.clone();
        // The spawn renders `goal` when present, so both must carry the appended output.
        if request.goal.is_some() {
            request.goal = Some(task);
        }
        match starter.start(&done.id, request).await {
            Ok(lane) => {
                self.update(&done.id, min_interval_ms, |row| row.last_lane = Some(lane))
                    .await;
            }
            Err(failure) => {
                self.update(&done.id, min_interval_ms, |row| {
                    row.last_error = Some(format!(
                        "could not start the failure agent: {}",
                        failure.message
                    ));
                })
                .await;
            }
        }
    }

    /// Runs `command` on a thread of its own, so the tick never waits on it. Its result is pushed to
    /// `completions` for the next tick. A thread that cannot start leaves the row's error.
    fn start_command(&self, id: &str, command: &CommandSpec) {
        let done_id = id.to_owned();
        let completions = Arc::clone(&self.completions);
        let pgids = Arc::clone(&self.command_pgids);
        let command = command.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("schedule-cmd-{id}"))
            .spawn(move || {
                let (result, marked_failed) = run_command(&command, &done_id, &pgids);
                pgids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&done_id);
                completions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(CommandDone {
                        id: done_id,
                        result,
                        marked_failed,
                    });
            });
        if let Err(error) = spawned {
            self.running_commands.borrow_mut().remove(id);
            self.note_error(id, &format!("cannot start the command thread: {error}"));
        }
    }

    /// Kills the process group of every command run now going. Called when the daemon stops or reloads.
    pub(crate) fn kill_commands(&self) {
        let pgids =
            std::mem::take(&mut *self.command_pgids.lock().unwrap_or_else(|e| e.into_inner()));
        for pgid in pgids.into_values() {
            kill_group(pgid);
        }
    }

    /// Cancels each row's last lane once it has been idle for `limit_ms`, with an error that names the
    /// limit and its setting. 0 is no limit. A row does not fire while its last lane runs, so the last
    /// lane is the only one of a row's lanes that can be running.
    pub(crate) async fn cut_idle<L: IdleLanes>(
        &self,
        limit_ms: u64,
        clock: &dyn Fn() -> u64,
        lanes: &L,
    ) {
        if limit_ms == 0 {
            return;
        }
        let any_idle = self.rows.borrow().iter().any(|row| {
            row.last_lane
                .as_deref()
                .is_some_and(|lane| lanes.idle_since(lane, &Slots::default()).is_some())
        });
        // The slot files are read only while a lane looks idle: one that holds or waits for a slot is busy.
        let slots = if any_idle {
            lanes.slots().await
        } else {
            Slots::default()
        };
        for lane in self.past_idle(limit_ms, clock(), lanes, &slots) {
            let reason = format!(
                "Cancelled: the scheduled lane did nothing for {} s (daemon.scheduleIdleSecs).",
                limit_ms / 1000
            );
            eprintln!("frank-daemon: lane {lane}: {reason}");
            lanes.cut(&lane, &reason);
        }
    }

    /// The rows' last lanes that have been idle for `limit_ms` at `now_ms`, counted from the later of the
    /// lane's last event and the first check that found it idle.
    fn past_idle<L: IdleLanes>(
        &self,
        limit_ms: u64,
        now_ms: u64,
        lanes: &L,
        slots: &Slots,
    ) -> Vec<String> {
        let mut idle = BTreeMap::new();
        let mut past = Vec::new();
        for row in self.rows.borrow().iter() {
            let Some(lane) = &row.last_lane else {
                continue;
            };
            let Some(last_event) = lanes.idle_since(lane, slots) else {
                continue;
            };
            let found = self.idle.borrow().get(lane).copied().unwrap_or(now_ms);
            if now_ms.saturating_sub(found.max(last_event)) >= limit_ms {
                past.push(lane.clone());
            }
            idle.insert(lane.clone(), found);
        }
        *self.idle.borrow_mut() = idle;
        past
    }

    fn find(&self, id: &str) -> Option<Schedule> {
        self.rows.borrow().iter().find(|row| row.id == id).cloned()
    }

    fn note_error(&self, id: &str, message: &str) {
        if let Some(row) = self.rows.borrow_mut().iter_mut().find(|row| row.id == id) {
            row.last_error = Some(message.to_owned());
        }
    }

    /// Records a change before a spawn. On save failure in-memory rows remain unchanged.
    async fn record(
        &self,
        id: &str,
        min_interval_ms: u64,
        change: impl FnOnce(&mut Schedule),
    ) -> Result<(), String> {
        let _guard = self.lock.lock().await;
        let mut clone = self.rows.borrow().clone();
        let Some(row) = clone.iter_mut().find(|row| row.id == id) else {
            return Err(format!("no schedule {id}"));
        };
        change(row);
        self.save(&mut clone, min_interval_ms).await?;
        *self.rows.borrow_mut() = clone;
        Ok(())
    }

    /// Records a refusal or failure on a row. The text is logged only when it differs from the stored one
    /// in more than its digits. Only a failed start raises `consecutive_failures`; a held or refused
    /// fire is put off and leaves it.
    async fn set_error(
        &self,
        id: &str,
        stored: Option<&str>,
        message: &str,
        miss: Miss,
        min_interval_ms: u64,
    ) {
        let failed = matches!(miss, Miss::Failed(_));
        let next_due_ms = match miss {
            Miss::Held => None,
            Miss::Refused(at) | Miss::Failed(at) => Some(at),
        };
        let changed =
            stored.is_none_or(|stored| !without_digits(stored).eq(without_digits(message)));
        if changed {
            eprintln!("frank-daemon: schedule {id}: {message}");
        }
        if changed || next_due_ms.is_some() {
            self.update(id, min_interval_ms, |row| {
                row.last_error = Some(message.to_owned());
                if failed {
                    row.consecutive_failures = row.consecutive_failures.saturating_add(1);
                }
                if let Some(next) = next_due_ms {
                    row.next_due_ms = next;
                }
            })
            .await;
        }
    }

    /// Changes one row in memory and saves the rows. A save failure is logged: the change stands,
    /// because a lane the fire started is already running.
    async fn update(&self, id: &str, min_interval_ms: u64, change: impl FnOnce(&mut Schedule)) {
        let _guard = self.lock.lock().await;
        let mut rows = {
            let mut rows = self.rows.borrow_mut();
            let Some(row) = rows.iter_mut().find(|row| row.id == id) else {
                return;
            };
            change(row);
            rows.clone()
        };
        match self.save(&mut rows, min_interval_ms).await {
            Ok(()) => *self.rows.borrow_mut() = rows,
            Err(error) => eprintln!("frank-daemon: schedule store: {error}"),
        }
    }

    /// Re-reads the file and writes the merge of it with `rows`, then sets `rows` and `saved` to the merge.
    /// Disk owns `spec`, `spawn` and `command`, memory owns the runtime fields. A file that cannot be read or parsed is
    /// an error and is left as it is.
    async fn save(&self, rows: &mut Vec<Schedule>, min_interval_ms: u64) -> Result<(), String> {
        let path = self.path.clone();
        let saved = self.saved.borrow().clone();
        let snapshot = rows.clone();
        let merged = tokio::task::spawn_blocking(move || {
            merge_and_write(path, saved, snapshot, min_interval_ms)
        })
        .await
        .map_err(|error| format!("schedule store: {error}"))??;
        *rows = merged.clone();
        *self.saved.borrow_mut() = merged;
        Ok(())
    }
}

/// The characters of `text` without its ASCII digits, so a live reading in an error does not change it.
fn without_digits(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|c| !c.is_ascii_digit())
}

/// Re-reads the file and writes the merge of it with `rows`. Disk owns `spec`, `spawn` and `command`, memory
/// owns the runtime fields, `last_result` included. A file that cannot be read or parsed is an error and is left as it is.
fn merge_and_write(
    path: PathBuf,
    saved: Vec<Schedule>,
    rows: Vec<Schedule>,
    min_interval_ms: u64,
) -> Result<Vec<Schedule>, String> {
    let disk = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Vec<Schedule>>(&bytes).map_err(|error| {
            format!("{} cannot be parsed: {error}", path.display())
        })?,
        // A missing file is recreated from memory, so the last saved rows are the disk state.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => saved.clone(),
        Err(error) => {
            return Err(format!("{} cannot be read: {error}", path.display()));
        }
    };
    let was_saved = |id: &str| saved.iter().any(|row| row.id == id);
    let mut merged = Vec::with_capacity(disk.len().max(rows.len()));
    for mut row in disk {
        match rows.iter().find(|mine| mine.id == row.id) {
            // Kept by the daemon: the disk's user-owned fields, the memory's runtime fields.
            Some(mine) if was_saved(&row.id) => {
                row.next_due_ms = mine.next_due_ms;
                row.last_fired_ms = mine.last_fired_ms;
                row.last_lane.clone_from(&mine.last_lane);
                row.last_error.clone_from(&mine.last_error);
                row.last_result.clone_from(&mine.last_result);
                row.consecutive_failures = mine.consecutive_failures;
                row.clamped_from_ms = mine.clamped_from_ms;
                merged.push(row);
            }
            // Added by the daemon and already on disk: the disk row wins.
            Some(_) => merged.push(row),
            // Removed by the daemon.
            None if was_saved(&row.id) => {}
            // Added by an external edit.
            None => merged.push(row),
        }
    }
    // Added by the daemon, and not on disk. A row the daemon kept but disk lost is an external deletion.
    for mine in rows.iter() {
        if !was_saved(&mine.id) && !merged.iter().any(|row| row.id == mine.id) {
            merged.push(mine.clone());
        }
    }
    for row in &mut merged {
        clamp_row(row, min_interval_ms);
    }
    let bytes = serde_json::to_vec_pretty(&merged)
        .map_err(|error| format!("schedule data: {error}"))?;
    frank_fs::durable_write::durable_write(&path, &bytes)
        .map_err(|error| format!("schedule store: {error:#}"))?;
    Ok(merged)
}

/// The starter a fire goes through. The daemon's runtime implements it: the spawn is the lane spawn
/// path, so admission, caps and budget apply to a fire as to any spawn.
pub(crate) trait Starter {
    /// Why a fire of `schedule` waits now, or `None` when it may start.
    fn hold(&self, schedule: &Schedule) -> Option<String>;
    /// Whether `lane` is running now.
    fn lane_running(&self, lane: &str) -> bool;
    /// Why a plain command row may not run now, or None when it may.
    fn hold_command(&self) -> Option<String>;
    /// Starts the fire's lane and returns its id.
    async fn start(&self, id: &str, request: SpawnLaneRequest) -> Result<String, SpawnFailure>;
}

fn disk_floor_exempt(runtime: &LaneRuntime, id: &str) -> bool {
    runtime
        .settings()
        .get::<GateSettings>()
        .disk_floor_exempt_schedules
        .iter()
        .any(|exempt| exempt == id)
}

impl Starter for Rc<LaneRuntime> {
    fn hold(&self, schedule: &Schedule) -> Option<String> {
        let spawn = schedule.spawn.as_ref()?;
        if let Some(lane) = schedule.last_lane.as_deref()
            && self.is_running(lane)
        {
            return Some(format!("lane {lane} from its last fire is still running"));
        }
        if let LaneTarget::Machine { machine, .. } = &spawn.target {
            return self.machine_slot_hold(machine);
        }
        if matches!(spawn.target, LaneTarget::Local { .. }) {
            let seat = spawn.role.as_deref().unwrap_or("task");
            if let Err(refusal) = self.local_refusal(
                None,
                spawn.model.as_deref(),
                &spawn.chain,
                seat,
                disk_floor_exempt(self, &schedule.id),
            )
                && refusal.refused
            {
                return Some(refusal.message);
            }
        }
        None
    }

    fn lane_running(&self, lane: &str) -> bool {
        LaneRuntime::is_running(self, lane)
    }

    fn hold_command(&self) -> Option<String> {
        if self.is_stopping() {
            return Some("the daemon is stopping".to_owned());
        }
        crate::admission::pause_refusal(self.daemon_dir())
    }

    async fn start(&self, id: &str, request: SpawnLaneRequest) -> Result<String, SpawnFailure> {
        // A fire runs scripts from its cwd with nobody watching, so a read-only one starts at the landed
        // tip as docs/daemon.md promises, not in a checkout that may be behind.
        let request = SpawnLaneRequest {
            isolated: request.isolated || !request.write,
            trigger: Some(LaneTrigger::Schedule),
            ..request
        };
        self.spawn_request(request, disk_floor_exempt(self, id))
            .await
            .map(|row| row.lane)
    }
}

/// The lanes the idle cut reads and cancels. The daemon's runtime implements it.
pub(crate) trait IdleLanes {
    /// [`idle_since`] for `lane`, `None` for a lane it cannot read.
    fn idle_since(&self, lane: &str, slots: &Slots) -> Option<u64>;
    /// The build slots held and waited for now.
    async fn slots(&self) -> Slots;
    /// Cancels `lane` with `reason` as its error.
    fn cut(&self, lane: &str, reason: &str);
}

impl IdleLanes for Rc<LaneRuntime> {
    fn idle_since(&self, lane: &str, slots: &Slots) -> Option<u64> {
        LaneRuntime::idle_since(self, lane, slots)
    }

    async fn slots(&self) -> Slots {
        LaneRuntime::slots(self).await
    }

    fn cut(&self, lane: &str, reason: &str) {
        if let Err(error) = self.cancel(lane, reason, None) {
            eprintln!("frank-daemon: lane {lane} not cancelled: {error}");
        }
    }
}

/// When an idle lane last had an event, 0 when it has had none in this daemon's run. `None` while it is
/// busy: it is not in a send (it starts, waits for children or jobs, or settles), a tool call or model
/// call is open, or it waits out a provider retry or a build slot. `waiting` says what the counts do not:
/// a child or background job runs, or the lane waits for a permit or for an unreachable provider.
/// `agent_tree::is_own_stalled` does not fit: it is true during a permit wait, a compaction and a settle.
pub(crate) fn idle_since(
    lane: &Lane,
    counts: &Counts,
    waiting: bool,
    slots: &Slots,
) -> Option<u64> {
    let idle = counts.sending
        && !counts.compacting
        && !waiting
        && counts.tools_in_flight() == 0
        && counts.inflight.snapshot().is_none()
        && matches!(
            activity::derive(&lane.id, lane.state, Some(counts), slots),
            Some(LaneActivity::Working { job: None })
        );
    idle.then(|| counts.last_event_at.unwrap_or(0))
}

/// Starts the 1 s tick after the restart resume. Each pass fires what is due and cuts the lanes past the
/// idle limit, until the drain begins.
pub(crate) fn start(runtime: &Rc<LaneRuntime>) {
    let runtime = Rc::clone(runtime);
    crate::slow_step::spawn_named("schedule_tick", async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            if runtime.is_stopping() {
                runtime.schedules().kill_commands();
                break;
            }
            runtime
                .schedules()
                .tick(
                    now_ms(),
                    runtime.schedule_min_interval_ms(),
                    &now_ms,
                    &runtime,
                )
                .await;
            runtime
                .schedules()
                .cut_idle(runtime.schedule_idle_ms(), &now_ms, &runtime)
                .await;
        }
    });
}

/// The next time a spec is due after `now_ms`: an interval is `every_ms` on, a cron is its next match in UTC.
pub(crate) fn next_due(spec: &Spec, now_ms: u64) -> Result<u64, String> {
    match spec {
        Spec::Interval { every_ms } => now_ms
            .checked_add(*every_ms)
            .ok_or_else(|| "interval is too long".to_owned()),
        Spec::Cron { expression } => next_cron(expression, now_ms),
    }
}

/// [`next_due`], where a spec with no later time parks its row at `u64::MAX` and returns the error.
/// `add` computes the first due time and refuses a spec with none, so a stored row reaches this only
/// when the clock runs past the last match of its cron.
fn next_or_never(spec: &Spec, now_ms: u64) -> (u64, Option<String>) {
    match next_due(spec, now_ms) {
        Ok(next) => (next, None),
        Err(error) => (u64::MAX, Some(error)),
    }
}

/// Raises an interval row stored below the floor to the floor. The first stored value is kept in `clamped_from_ms`,
/// so `frank schedule list` can show the clamp.
fn clamp_row(row: &mut Schedule, min_interval_ms: u64) {
    if let Spec::Interval { every_ms } = &mut row.spec
        && *every_ms < min_interval_ms
    {
        row.clamped_from_ms.get_or_insert(*every_ms);
        *every_ms = min_interval_ms;
    }
}

fn validate(spec: &Spec, min_interval_ms: u64) -> Result<(), String> {
    match spec {
        Spec::Interval { every_ms } if *every_ms == 0 || *every_ms < min_interval_ms => Err(format!(
            "interval must be at least {} s",
            min_interval_ms / 1000
        )),
        Spec::Interval { .. } => Ok(()),
        Spec::Cron { expression } => cron_fields(expression).map(|_| ()),
    }
}

/// A command must have a program, an absolute folder and a time limit above zero.
fn validate_command(command: &CommandSpec) -> Result<(), String> {
    if command
        .argv
        .first()
        .is_none_or(|program| program.trim().is_empty())
    {
        return Err("command needs a program".to_owned());
    }
    if !Path::new(&command.cwd).is_absolute() {
        return Err("command cwd is not absolute".to_owned());
    }
    if command.timeout_ms == 0 {
        return Err("command timeout must be at least 1 ms".to_owned());
    }
    Ok(())
}

/// The error a failed run leaves on its row: why it failed and the output's last line.
fn failure_summary(result: &CommandResult) -> String {
    let last = last_line(&result.output, "no output");
    if result.timed_out {
        format!("command timed out: {last}")
    } else if let Some(code) = result.exit_code.filter(|code| *code != 0) {
        format!("command exited {code}: {last}")
    } else if result.exit_code.is_none() {
        format!("command killed by a signal: {last}")
    } else {
        format!("command printed a FAILED line: {last}")
    }
}

/// The result of a run that never started: exit 127, the usual code for a program that cannot be run.
fn failed_run(output: String) -> CommandResult {
    CommandResult {
        exit_code: Some(127),
        timed_out: false,
        output,
        at_ms: now_ms(),
    }
}

/// Runs `command` to its end or its time limit, with no shell. Returns its result and whether a line of its
/// full output contains `FAIL_MARKER` as a whole word or as `FAILED:`. The process group is killed at the time limit, and while it runs it is
/// kept in `pgids` under `id` so a stop can kill it.
fn run_command(
    command: &CommandSpec,
    id: &str,
    pgids: &Mutex<BTreeMap<String, Pgid>>,
) -> (CommandResult, bool) {
    let timeout = Duration::from_millis(command.timeout_ms.max(1));
    let Some(program) = command.argv.first() else {
        return (failed_run("command has no program".to_owned()), false);
    };
    let mut child = match Command::new(program)
        .args(&command.argv[1..])
        .current_dir(&command.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return (failed_run(format!("cannot run {program}: {error}")), false),
    };
    if let Some(pgid) = Pgid::new(child.id()) {
        pgids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_owned(), pgid);
    }
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());
    let Some(status) = wait_bounded(child, timeout) else {
        // Each pipe is read for at most 500 ms: a child that forked and holds the pipes would
        // hold the read past the limit.
        let out = stdout
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();
        let err = stderr
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();
        let text = [out.trim_end(), err.trim_end()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let killed = format!(
            "killed: no exit within {} s",
            command.timeout_ms.div_ceil(1000)
        );
        let output = if text.is_empty() {
            killed
        } else {
            format!("{text}\n{killed}")
        };
        let result = CommandResult {
            exit_code: None,
            timed_out: true,
            output: tail_bytes(&output, COMMAND_OUTPUT_BYTES),
            at_ms: now_ms(),
        };
        return (result, false);
    };
    let out = stdout.recv_timeout(timeout).unwrap_or_default();
    let err = stderr.recv_timeout(timeout).unwrap_or_default();
    let full = [out.trim_end(), err.trim_end()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let marked_failed = full.lines().any(|line| {
        line.split_whitespace().any(|word| {
            word == FAIL_MARKER
                || word
                    .strip_prefix(FAIL_MARKER)
                    .is_some_and(|rest| rest.starts_with(':'))
        })
    });
    let result = CommandResult {
        exit_code: status.code(),
        timed_out: false,
        output: tail_bytes(&full, COMMAND_OUTPUT_BYTES),
        at_ms: now_ms(),
    };
    (result, marked_failed)
}

/// The last `max` bytes of `text`, cut at a character boundary and marked with `…` when cut.
fn tail_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut cut = text.len() - max;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    format!("…{}", &text[cut..])
}

/// A spawn that names its own key, agent, revive, parent or a Local/Repo resume is not a fresh lane at each fire.
fn validate_spawn(spawn: &SpawnLaneRequest) -> Result<(), String> {
    let resumes = match &spawn.target {
        LaneTarget::Local { resume, .. } => resume.is_some(),
        LaneTarget::Repo { resume, .. } => resume.is_some(),
        LaneTarget::Machine { .. } => false,
    };
    if spawn.key.is_some()
        || spawn.agent.is_some()
        || spawn.revive.is_some()
        || spawn.parent.is_some()
        || resumes
    {
        return Err("a schedule starts a fresh lane at each fire".to_owned());
    }
    Ok(())
}

/// `schedule-<N>` with N one more than the highest existing `schedule-<N>` number.
fn mint_id(rows: &[Schedule]) -> Result<String, String> {
    let highest = rows
        .iter()
        .filter_map(|row| row.id.strip_prefix("schedule-")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    let mut next = highest;
    loop {
        next = next
            .checked_add(1)
            .ok_or_else(|| "no schedule id is left to mint".to_owned())?;
        let candidate = format!("schedule-{next}");
        if !rows.iter().any(|row| row.id == candidate) {
            return Ok(candidate);
        }
    }
}

fn cron_fields(expression: &str) -> Result<[Option<u32>; 5], String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!("cron needs five fields: {expression:?}"));
    }
    let bounds = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];
    let mut parsed = [None; 5];
    for (index, field) in fields.iter().enumerate() {
        if *field == "*" {
            continue;
        }
        let mut value = field
            .parse::<u32>()
            .map_err(|_| format!("bad cron field {field:?}"))?;
        if !(bounds[index].0..=bounds[index].1).contains(&value) {
            return Err(format!("cron field out of range: {field:?}"));
        }
        if index == 4 && value == 7 {
            value = 0;
        }
        parsed[index] = Some(value);
    }
    Ok(parsed)
}

fn day_matches(fields: &[Option<u32>; 5], day: chrono::NaiveDate) -> bool {
    use chrono::Datelike;
    let month_ok = fields[3].is_none_or(|m| m == day.month());
    let dom_ok = fields[2].is_none_or(|d| d == day.day());
    let dow_ok = fields[4].is_none_or(|w| w == day.weekday().num_days_from_sunday());
    let day_ok = match (fields[2], fields[4]) {
        (Some(_), Some(_)) => dom_ok || dow_ok,
        _ => dom_ok && dow_ok,
    };
    month_ok && day_ok
}

fn next_cron(expression: &str, after_ms: u64) -> Result<u64, String> {
    use chrono::Timelike;
    let fields = cron_fields(expression)?;
    let after = chrono::DateTime::from_timestamp_millis(after_ms as i64)
        .ok_or_else(|| "timestamp out of range".to_owned())?;
    let start_day = after.date_naive();
    for offset in 0..146_097 {
        let Some(day) = start_day.checked_add_days(chrono::Days::new(offset)) else {
            return Err("cron has no matching time".to_owned());
        };
        if !day_matches(&fields, day) {
            continue;
        }
        let start_minute = if offset == 0 {
            after.hour() * 60 + after.minute()
        } else {
            0
        };
        for minute in start_minute..1440 {
            let candidate = day
                .and_hms_opt(minute / 60, minute % 60, 0)
                .unwrap()
                .and_utc();
            if candidate.timestamp_millis() <= after_ms as i64 {
                continue;
            }
            if fields[1].is_none_or(|h| h == candidate.hour())
                && fields[0].is_none_or(|m| m == candidate.minute())
            {
                return Ok(candidate.timestamp_millis() as u64);
            }
        }
    }
    Err("cron has no matching time".to_owned())
}
