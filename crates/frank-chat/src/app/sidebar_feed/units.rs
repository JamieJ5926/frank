//! v2's task board as old Frank's Units tab rows.
//!
//! Old Frank's Units tab reads the orchestrator's `units.tsv`, which v2 never writes. The panel
//! document carries the daemon's board tasks instead, so each task is published as a row the tab's
//! stage derivation already draws: `Claimed` as running and `Done` as landed. A `Pending` task is not
//! in flight, so it has no row. The panel document lists only the open tasks (a claimed task whose claimant
//! is no live agent is left out upstream), so every listed task gets a row.
//! The derivation omits a landed unit with no landing today, so a finished task leaves the tab.
//! The pipeline row under the strip counts the same rows and attempts (`publish_units`), with no file read.
//!
//! A landed row also needs a landing attempt with its head, ended today, or the derivation drops
//! it. The board records no landing time, so this adapter writes those attempts itself: one per
//! today's `landings.tsv` row and one per Done task, into `units-store/units/landings.log`, and
//! hands that store to the column's Units reader.
//!
//! The landings file and the attempts log are cached: a change is seen by mtime and length.
//! A Done id already in the cached text is not re-read; a missing id re-reads the log when that
//! stamp changed, so another chat's first-seen time is kept.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeDelta, TimeZone};
use frank_sidebar::{LandAttempt, UnitRow, land_attempts_in, publish_units};
use frank_panel_wire::{UnitInfo, UnitState};
use serde::Deserialize;

use super::super::Ui;
use crate::state::footer::note_draw_io;

/// Under the agent directory: the store the attempts file lives in.
const STORE_DIR: &str = "units-store";

/// The attempts file, under the store, that the reader's `units/*.log` scan picks up.
const LOG_FILE: &str = "units/landings.log";

/// The store path and attempts text last written, and when each Done task was first seen.
static STORE: Mutex<Option<Store>> = Mutex::new(None);

/// The chat's settings are read once at start, so the trunk is handed to the column once.
static TRUNK: Once = Once::new();

#[derive(Default)]
struct Store {
    /// The store dir last handed to the column with `set_orch_store`.
    env: PathBuf,
    events: String,
    /// The `land_end` stamps in `events`, by attempt. Rebuilt wherever `events` is assigned.
    events_done: HashMap<String, String>,
    /// The landing attempts `events` holds, read back as the Units tab reads its file. Rebuilt wherever `events` is assigned.
    attempts: Vec<LandAttempt>,
    /// The inputs `events` was last written from. Unchanged inputs mean nothing to write.
    inputs: Option<Inputs>,
    done_seen: HashMap<String, String>,
    /// The mtime and length of `landings.tsv` when `landings` was read; `None` when missing or unknown.
    landings_key: Option<(std::time::SystemTime, u64)>,
    landings: Vec<Landing>,
    /// The mtime and length of the attempts log at the last read. A missing file is `None`.
    log_key: Option<(std::time::SystemTime, u64)>,
    /// The attempts log body from that read, so every missing id in one publish sees the same file.
    log_body: String,
    /// The `land_end` stamps in `log_body`, by attempt. Rebuilt when `log_body` is read.
    log_done: HashMap<String, String>,
}

/// What `events` is derived from. A publish with equal inputs writes nothing.
#[derive(PartialEq)]
struct Inputs {
    day: NaiveDate,
    offset: FixedOffset,
    landings: Vec<Landing>,
    /// The Done units' ids and titles, in board order.
    done: Vec<(String, String)>,
}

/// The fields of a `frank-land-event` line the Done index reads. Borrowed unless the text has escapes.
#[derive(Deserialize)]
struct LandEvent<'a> {
    #[serde(borrow)]
    attempt: Cow<'a, str>,
    #[serde(borrow)]
    event: Cow<'a, str>,
    #[serde(borrow)]
    ts: Cow<'a, str>,
}

/// One landing from `landings.tsv` (`time unit sha seconds`), dated today.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Landing {
    unit: String,
    sha: String,
    started: NaiveDateTime,
    secs: u64,
}

/// Rows publish regardless of the store write: a failed write leaves the attempts out, not the board.
pub(super) fn publish(ui: &Ui<'_>) {
    TRUNK.call_once(|| frank_sidebar::set_trunk(frank_settings::land::trunk_ref(&ui.settings)));
    let Some(document) = ui.document.as_ref() else {
        return;
    };
    publish_rows(document, ui.agent_dir, &ui.gate.landings_file);
}

/// The same rows as [`publish`], from a daemon feed document. `frank panel` and `frank --tab` have
/// no chat `Ui`, and the Units tab stays empty until this runs on each feed document.
pub(crate) fn publish_document(
    document: &frank_panel_wire::PanelState,
    agent_dir: &Path,
    landings_file: &str,
) {
    publish_rows(document, agent_dir, landings_file);
}

fn publish_rows(document: &frank_panel_wire::PanelState, agent_dir: &Path, landings_file: &str) {
    let now = Local::now().fixed_offset();
    let units = document.units.as_deref().unwrap_or_default();
    let done: Vec<&UnitInfo> = units
        .iter()
        .filter(|unit| unit.state == UnitState::Done)
        .collect();
    let mut guard = STORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let store = guard.get_or_insert_with(Store::default);
    let landings = cached_landings(store, agent_dir, landings_file, now.date_naive());
    let mut rows: Vec<UnitRow> = units.iter().map(row).collect();
    rows.extend(landings.iter().map(landing_row));
    write_events(store, agent_dir, &landings, &done, now);
    let attempts = store.attempts.clone();
    drop(guard);
    publish_units(rows, attempts);
}

/// Today's rows of `landings.tsv`, from the cache when its mtime and length still match the last read.
/// A missing file clears the cache, so a later create is read.
fn cached_landings(
    store: &mut Store,
    agent_dir: &Path,
    landings_file: &str,
    today: NaiveDate,
) -> Vec<Landing> {
    let file = super::gates::resolve(agent_dir, landings_file)
        .and_then(|file| std::fs::metadata(&file).ok().map(|meta| (file, meta)));
    let Some((file, meta)) = file else {
        store.landings_key = None;
        store.landings.clear();
        return Vec::new();
    };
    let stamp = meta.modified().ok().map(|modified| (modified, meta.len()));
    if stamp.is_none() || stamp != store.landings_key {
        note_draw_io();
        match std::fs::read_to_string(&file) {
            Ok(text) => {
                store.landings = read_landings(&text);
                store.landings_key = stamp;
            }
            Err(_) => {
                store.landings.clear();
                store.landings_key = None;
            }
        }
    }
    store
        .landings
        .iter()
        .filter(|landing| landing.started.date() == today)
        .cloned()
        .collect()
}

/// The Units tab row for a board task. A pending task has no claimant and no commit: it reads `pending`,
/// which the Units tab puts under Waiting as unclaimed.
fn row(unit: &UnitInfo) -> UnitRow {
    let (status, head) = match unit.state {
        UnitState::Pending => ("pending", None),
        UnitState::Claimed => ("running", None),
        UnitState::Done => ("landed", Some(unit.id.to_owned())),
    };
    // The name keeps the task id: the Units tab draws it, and the wait match reads it. The head is the same id,
    // the key of the landed record (write_events), and the Units tab draws no head for a board task.
    UnitRow {
        unit: format!("{} {}", unit.id, unit.title),
        head,
        status: status.to_owned(),
        batch: None,
        worktree: None,
        // A `lane-` claimant is named, also on the board that lane owns. A root chat claiming on its own board is
        // a session uuid equal to the parent, which is not a lane.
        lane: unit
            .claimant
            .clone()
            .filter(|claimant| claimant.starts_with("lane-") || *claimant != unit.parent),
    }
}

fn landing_row(landing: &Landing) -> UnitRow {
    UnitRow {
        unit: landing.unit.clone(),
        head: Some(landing.sha.clone()),
        status: "landed".to_owned(),
        batch: None,
        worktree: None,
        lane: None,
    }
}

/// Every row of `landings.tsv`. A row with a field that does not parse is skipped.
fn read_landings(text: &str) -> Vec<Landing> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let (time, unit, sha, secs) = (cols.next()?, cols.next()?, cols.next()?, cols.next()?);
            let started = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?;
            let secs = secs.strip_suffix('s')?.parse().ok()?;
            Some(Landing {
                unit: unit.to_owned(),
                sha: sha.to_owned(),
                started,
                secs,
            })
        })
        .collect()
}

/// Rewrites the attempts file from today's landings and the Done tasks, and points the reader at it.
/// The text is derived only when its inputs differ from the last write. A Done task's first record
/// is kept in the file itself, so two chats on one agent dir converge instead of flapping.
fn write_events(
    store: &mut Store,
    agent_dir: &Path,
    landings: &[Landing],
    done: &[&UnitInfo],
    now: DateTime<FixedOffset>,
) {
    let dir = agent_dir.join(STORE_DIR);
    let inputs = Inputs {
        day: now.date_naive(),
        offset: *now.offset(),
        landings: landings.to_vec(),
        done: done
            .iter()
            .map(|unit| (unit.id.clone(), unit.title.clone()))
            .collect(),
    };
    if store.inputs.as_ref() != Some(&inputs) {
        let log = dir.join(LOG_FILE);
        let mut text = String::new();
        for landing in landings {
            if let Some(pair) = landing_pair(landing, inputs.offset) {
                text.push_str(&pair);
            }
        }
        for unit in done {
            let first = done_first(store, &log, &unit.id, now);
            text.push_str(&pair(
                &format!("done-{}", unit.id),
                &unit.id,
                &format!("{} {}", unit.id, unit.title),
                &first,
                &first,
            ));
        }
        if text != store.events {
            // No fsync: this runs on the chat UI loop.
            note_draw_io();
            if frank_fs::durable_write::atomic_replace(&log, text.as_bytes()).is_err() {
                return;
            }
            store.attempts = land_attempts_in(&text);
            store.events_done = done_index(&text);
            store.events = text;
        }
        store.inputs = Some(inputs);
    }
    if store.env != dir {
        frank_sidebar::set_orch_store(dir.clone());
        store.env = dir;
    }
}

/// When the task was first recorded Done: the store file's own record, else this publish's time.
fn done_first(store: &mut Store, log: &Path, id: &str, now: DateTime<FixedOffset>) -> String {
    let attempt = format!("done-{id}");
    if let Some(first) = store.events_done.get(&attempt) {
        return first.clone();
    }
    // Another chat on this agent dir may have written this id since the last read. A known id
    // never reaches here, so a publish of the same Done set does not touch the log. The body is
    // kept for the rest of the publish: the first missing id moves the stamp, and a later missing
    // id must still see the record that read found.
    if log_changed(store, log) {
        note_draw_io();
        store.log_body = std::fs::read_to_string(log).unwrap_or_default();
        store.log_done = done_index(&store.log_body);
        if store.events.is_empty() {
            store.events = store.log_body.clone();
            store.events_done = store.log_done.clone();
            store.attempts = land_attempts_in(&store.events);
        }
    }
    if let Some(first) = store.log_done.get(&attempt) {
        return first.clone();
    }
    store
        .done_seen
        .entry(id.to_owned())
        .or_insert_with(|| now.to_rfc3339())
        .clone()
}

/// True when the attempts log's mtime or length differs from the last read, and records the new stamp.
fn log_changed(store: &mut Store, log: &Path) -> bool {
    let stamp = std::fs::metadata(log)
        .ok()
        .and_then(|meta| meta.modified().ok().map(|modified| (modified, meta.len())));
    if stamp == store.log_key {
        return false;
    }
    store.log_key = stamp;
    true
}

/// The `land_end` timestamp of each attempt in an attempts text, by attempt. The first line wins.
fn done_index(text: &str) -> HashMap<String, String> {
    let ends = text
        .lines()
        .filter_map(|line| line.strip_prefix("frank-land-event "))
        .filter_map(|json| serde_json::from_str::<LandEvent>(json).ok())
        .filter(|event| event.event == "land_end");
    let mut index = HashMap::new();
    for event in ends {
        index
            .entry(event.attempt.into_owned())
            .or_insert_with(|| event.ts.into_owned());
    }
    index
}

/// The start and end lines of one landing. The end is `secs` after the start, both at the local offset.
fn landing_pair(landing: &Landing, offset: FixedOffset) -> Option<String> {
    let ended = landing
        .started
        .checked_add_signed(TimeDelta::try_seconds(i64::try_from(landing.secs).ok()?)?)?;
    let started = offset.from_local_datetime(&landing.started).single()?;
    let ended = offset.from_local_datetime(&ended).single()?;
    let attempt = format!("land-{}-{}", landing.unit, landing.started.format("%H%M%S"));
    Some(pair(
        &attempt,
        &landing.sha,
        &landing.unit,
        &started.to_rfc3339(),
        &ended.to_rfc3339(),
    ))
}

/// One `land_start` line and one `land_end` line, in the `frank-land-event` shape the reader parses.
fn pair(attempt: &str, sha: &str, unit: &str, started: &str, ended: &str) -> String {
    let start = serde_json::json!({
        "attempt": attempt, "sha": sha, "unit": unit, "ts": started, "event": "land_start",
    });
    let end = serde_json::json!({
        "attempt": attempt, "sha": sha, "unit": unit, "ts": ended,
        "event": "land_end", "exit_code": 0,
    });
    format!("frank-land-event {start}\nfrank-land-event {end}\n")
}

