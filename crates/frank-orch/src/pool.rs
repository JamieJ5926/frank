// The lane pool's view of the orch store: the `units.tsv` rows and the state flips the pool
// makes. The store side is `store.rs`, the byte-exact port of the orchestrate scripts; this module is
// only the narrow public surface the daemon's refill drives, so the port keeps its contract
// untouched. Both flips are compare-and-set under the store lock (`unit_set_state_if`): a racing
// `frank orch unit set` wins, and the caller reads `false` instead of overwriting it.
//
// The flips do not wait for the lock: the CLI takes it for one command's length, so a claim that
// meets a held lock comes back as an error and the caller re-arms, and a release whose lock call
// fails is retried by the caller, off its event loop, because the unit it frees has no lane to
// settle after it.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};

use super::store::{OrchError, Store, UNIT_AUDIT, read_unit_owners};
pub use super::store::{Unit, UnitOwner, resolve_brief};

mod refusal_hold;
pub use refusal_hold::{held, hold, release_hold};

/// The state a unit waits in before the pool launches it.
pub const PENDING: &str = "pending";

/// The state the pool leaves a unit in once its lane is admitted.
pub const RUNNING: &str = "running";

/// The state a running unit moves to when its lane completes.
pub const DONE: &str = "done";

/// The state a running unit moves to when its lane fails, is cut, or runs out of budget.
pub const FAILED: &str = "failed";

/// The state a running unit moves to when its lane's head landed on master.
pub const LANDED: &str = "landed";

/// The state the refill gate sets on a pending unit whose origin branch is ahead of master (tools/refill-classify.py).
pub const IN_FLIGHT: &str = "in-flight";

/// The state `frank orch unit reconcile` moves an in-flight unit to when its lane settled without its head on master.
pub const ENDED_NO_RESULT: &str = "ended-no-result";

/// The state `frank orch unit reconcile` moves an in-flight unit to when no lane is left for it.
pub const ORPHANED: &str = "orphaned";

/// What the reconcile reads of an in-flight unit's lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneState {
    Running,
    Settled,
    Absent,
}

/// The state an in-flight unit moves to, or `None` to leave it alone. Landed is decided by `head_on_main` alone.
pub fn decide_in_flight(lane: LaneState, head_on_main: bool) -> Option<&'static str> {
    match lane {
        LaneState::Running => None,
        _ if head_on_main => Some(LANDED),
        LaneState::Settled => Some(ENDED_NO_RESULT),
        LaneState::Absent => Some(ORPHANED),
    }
}

/// Written by the refill gate when an issue's commit is already on master.
pub const NEEDS_VERIFY: &str = "needs-verify";

/// The state the pool leaves a unit in while its verifier runs.
pub const VERIFYING: &str = "verifying";

/// Set by hand with frank orch unit set, or by the pool when the landing of the unit's READY head refused it (Close::Refused). The pool and the refill feed never offer a blocked unit.
pub const BLOCKED: &str = "blocked";

/// How a running unit closes: the state it moves to, and the cells that go with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Close {
    /// The lane completed. Closes by lane outcome, like `FAILED` closes by lane outcome.
    Done,
    /// The lane failed, was cut, or ran out of budget. Closes by lane outcome.
    Failed,
    /// The lane's head is on master at this sha.
    Landed(String),
    /// The landing refused: the unit is blocked with the reason in its note, held until a person re-offers it.
    Refused(String),
}

/// The sidecar that counts each unit's failed launches: one `id TAB count` row per unit.
const ATTEMPTS: &str = "refill-attempts.tsv";

/// The daemon that runs a lane pool: its daemon directory and its process id. The store names its
/// pool's owner this way, so a dead owner's pool can be taken over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// The daemon directory, as the daemon names it.
    pub dir: String,
    /// The daemon's process id.
    pub pid: u32,
}

impl Owner {
    /// False once the owner's pid is gone.
    pub fn alive(&self) -> bool {
        !super::store::holder_is_dead(&self.pid.to_string())
    }
}

/// The sidecar that names the daemon owning this store's lane pool, one `dir TAB pid` line.
const OWNER: &str = "refill-owner";

/// The store's `pending` units, in file order. Reads take no lock: the store writes are whole-file
/// replaces, so a read sees the old table or the new one whole.
pub fn pending(store_dir: &Path) -> Result<Vec<Unit>, String> {
    store(store_dir)?
        .unit_list(Some(PENDING), None)
        .map_err(message)
}

/// Every unit row in file order, whatever its state. Like [`pending`], it takes no lock.
pub fn units(store_dir: &Path) -> Result<Vec<Unit>, String> {
    store(store_dir)?.unit_list(None, None).map_err(message)
}

/// Flip one unit from `pending` to `running`, keeping its other cells. `Ok(false)` when another
/// writer moved the unit first; its state is left as that writer made it.
pub fn claim(store_dir: &Path, id: &str) -> Result<bool, String> {
    claim_for(store_dir, id, "")
}

/// Claim `id` for `lane`: flip `pending` to `running` and, on success, record `lane` launched by
/// this pid as its owner. Lane `""` records no row (the pool tick claims before the lane is minted;
/// the launch writes the row after). Already `running` with a live owner naming `lane` — or no lane
/// and this pid — answers `Ok(true)`: the replay guard for a retried claim. A live owner naming a
/// different lane answers `Err` naming it. No live owner answers `Ok(false)` (a lost race): safe
/// for `adopt_live_lane`, whose live lane a later owner sync re-stamps and whose unit the tick
/// never launches twice because it offers only `pending` units. Ownership reads reuse
/// `live_unit_owner`: a dead-pid row is no owner.
pub fn claim_for(store_dir: &Path, id: &str, lane: &str) -> Result<bool, String> {
    // One store session under its lock: a second session could meet a held lock after the flip
    // and leave a running unit with no owner row.
    let mut writer = store(store_dir)?;
    writer.begin_write().map_err(message)?;
    let owner = live_owner(store_dir, id)?;
    // A live row naming another lane refuses before the flip could overwrite it, for every caller
    // lane including `""`: the tick's anonymous claim must not take a unit a live lane carries
    // (the adopt path owns it, and the tick offers the next ready unit). Empty-lane and dead-pid
    // rows are no foreign owner, so the failed-launch rollback path stays free to run.
    if let Some(row) = &owner
        && !row.lane.is_empty()
        && row.lane != lane
    {
        return Err(foreign_owner(id, row, "refusing a competing claim"));
    }
    let claimed = writer
        .unit_set_state_if(id, PENDING, RUNNING, None, "")
        .map_err(message)?;
    match claimed {
        Some(_) => {
            if !lane.is_empty() {
                writer.unit_owner_set(id, lane, std::process::id()).map_err(message)?;
            }
            Ok(true)
        }
        None => match owner {
            _ if lane.is_empty() => Ok(false),
            Some(row) if row.lane == lane || (row.lane.is_empty() && row.pid == std::process::id()) => {
                // Replay only while the unit still reads running: its owner row lingers until the
                // sync after a settle, so a settled unit naming this lane must not answer `true`.
                match writer.unit_get(id) {
                    Ok(unit) if unit.state == RUNNING => Ok(true),
                    Ok(unit) => Err(format!("unit {id} is owned by lane {} (daemon pid {}); refusing a competing claim: unit is {} not running", row.lane, row.pid, unit.state)),
                    Err(error) => Err(message(error)),
                }
            }
            Some(row) => Err(foreign_owner(id, &row, "refusing a competing claim")),
            None => Ok(false),
        },
    }
}

/// The live owner row of `id`, if any: a row whose daemon pid is dead reads as none.
fn live_owner(store_dir: &Path, id: &str) -> Result<Option<UnitOwner>, String> {
    super::store::live_unit_owner(store_dir, id).map_err(message)
}

/// The refusal naming a live foreign owner: the unit, its lane and daemon pid, and what was refused.
fn foreign_owner(id: &str, row: &UnitOwner, action: &str) -> String {
    format!("unit {id} is owned by lane {} (daemon pid {}); {action}", row.lane, row.pid)
}

/// Record `lane`, launched by the daemon `pid`, as the owner of the running unit `id`. A `frank
/// orch unit set` that changes the unit's state is refused while the owner is alive.
pub fn set_unit_owner(store_dir: &Path, id: &str, lane: &str, pid: u32) -> Result<(), String> {
    store(store_dir)?
        .unit_owner_set(id, lane, pid)
        .map_err(message)
}

/// Rewrite the owner rows to the live lanes `(lane, label)`: one row per live lane whose label is a
/// unit a lane runs of the store, held by `pid` (this daemon). Reads `units.tsv` once.
pub fn sync_unit_owners(
    store_dir: &Path,
    live: &[(String, String)],
    pid: u32,
) -> Result<(), String> {
    let units = units(store_dir)?;
    sync_unit_owners_from(store_dir, &units, live, pid)
}

/// Same as [`sync_unit_owners`], using a unit list the caller already read this tick. A unit a lane
/// runs gets a row: a `running` unit, or a `pending` unit a live lane already carries (the pool's
/// adoption case, until the pass marks it running). A settled unit has no owner, even while a lane
/// revived from its settled lane still carries its label.
pub fn sync_unit_owners_from(
    store_dir: &Path,
    units: &[Unit],
    live: &[(String, String)],
    pid: u32,
) -> Result<(), String> {
    let ids: Vec<&str> = units
        .iter()
        .filter(|unit| {
            unit.state == RUNNING
                || unit.state == VERIFYING
                || (unit.state == PENDING && live.iter().any(|(_, label)| label == &unit.id))
        })
        .map(|unit| unit.id.as_str())
        .collect();
    store(store_dir)?
        .unit_owners_sync(&ids, live, pid)
        .map_err(message)
}

/// The store's `running` units, in file order, the same shape as [`pending`].
pub fn running(store_dir: &Path) -> Result<Vec<Unit>, String> {
    store(store_dir)?
        .unit_list(Some(RUNNING), None)
        .map_err(message)
}

/// Move a unit from `running` to the state `close` names (`DONE`, `FAILED`, `BLOCKED` or `LANDED`),
/// writing the sha and note that go with it. A refusal closes the unit `blocked`, not `failed`. The
/// unit's completion pointer for `lane` (an earlier issue) is written in the same store session, before the
/// close, so a failed pointer leaves the unit `running` for a retry. `Ok(false)` when the unit is not
/// running any more; another writer moved it first.
pub fn finish(store_dir: &Path, id: &str, close: Close, lane: &str) -> Result<bool, String> {
    let (state, sha, note) = match &close {
        Close::Done => (DONE, None, ""),
        Close::Failed => (FAILED, None, ""),
        Close::Landed(sha) => (LANDED, Some(sha.as_str()), ""),
        Close::Refused(reason) => (BLOCKED, None, reason.as_str()),
    };
    // Owner check and close in one store session under its lock, so no owner sync can slip
    // between the check and the CAS. `unit_finish_pointed` stays the authority on state.
    let mut writer = store(store_dir)?;
    if let Some(row) = writer.live_foreign_owner(id, lane).map_err(message)? {
        return Err(foreign_owner(id, &row, "refusing to finish another lane's unit"));
    }
    writer
        .unit_finish_pointed(id, state, sha, note, lane, None)
        .map(|finished| finished.is_some())
        .map_err(message)
}

/// Every failed-launch row, read once. A missing sidecar is an empty list.
pub fn attempts_rows(store_dir: &Path) -> Result<Vec<(String, u32)>, String> {
    read_attempts(store_dir)
}

/// The count for `id` in a table [`attempts_rows`] already read. A missing id counts zero.
pub fn attempt_count(rows: &[(String, u32)], id: &str) -> u32 {
    rows.iter()
        .find(|(row, _)| row == id)
        .map_or(0, |(_, count)| *count)
}

/// The owner of the store's lane pool. The first refill-on daemon to act on a store claims it.
/// `Ok(None)` while no daemon has claimed the store (no sidecar, or an empty one); a sidecar that
/// does not parse is an error, so a corrupt file is never taken as a free pool.
pub fn owner(store_dir: &Path) -> Result<Option<Owner>, String> {
    parse_owner_text(&owner_text(store_dir)?)
}

/// The owner named by a sidecar text: `Ok(None)` for an empty text, an error for a text that does
/// not parse.
pub fn parse_owner_text(text: &str) -> Result<Option<Owner>, String> {
    let text = text.trim_end();
    if text.is_empty() {
        return Ok(None);
    }
    parse_owner(text)
        .map(Some)
        .ok_or_else(|| format!("{OWNER}: malformed owner {text:?}"))
}

/// The raw owner sidecar text, empty while no daemon has claimed the store. The text is what
/// `set_owner_if` compares against, so a claim names the owner it read.
pub fn owner_text(store_dir: &Path) -> Result<String, String> {
    match std::fs::read_to_string(store_dir.join(OWNER)) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("reading {OWNER}: {error}")),
    }
}

fn parse_owner(text: &str) -> Option<Owner> {
    let (dir, pid) = text.split_once('\t')?;
    if dir.is_empty() {
        return None;
    }
    Some(Owner {
        dir: dir.to_owned(),
        pid: pid.parse().ok()?,
    })
}

/// Record `owner` as the store's lane pool owner, but only while the sidecar still reads `from`
/// (the text `owner_text` returned). `Ok(false)` when another daemon wrote first.
pub fn set_owner_if(store_dir: &Path, from: &str, owner: &Owner) -> Result<bool, String> {
    store(store_dir)?
        .sidecar_set_if(OWNER, from, &format!("{}\t{}\n", owner.dir, owner.pid))
        .map_err(message)
}

/// Count one failed launch of `id` into the sidecar and return the new count.
pub fn record_failed_launch(store_dir: &Path, id: &str) -> Result<u32, String> {
    let mut writer = store(store_dir)?;
    writer.begin_write().map_err(message)?;
    let mut rows = read_attempts(store_dir)?;
    let count = match rows.iter_mut().find(|(row, _)| row == id) {
        Some((_, count)) => {
            *count = count.saturating_add(1);
            *count
        }
        None => {
            rows.push((id.to_owned(), 1));
            1
        }
    };
    let text: String = rows
        .iter()
        .map(|(row, count)| format!("{row}\t{count}\n"))
        .collect();
    frank_fs::durable_write::durable_write(&store_dir.join(ATTEMPTS), text.as_bytes())
        .map_err(|error| format!("writing {ATTEMPTS}: {error:#}"))?;
    Ok(count)
}

fn read_attempts(store_dir: &Path) -> Result<Vec<(String, u32)>, String> {
    let text = match std::fs::read_to_string(store_dir.join(ATTEMPTS)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("reading {ATTEMPTS}: {error}")),
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (id, count) = line
                .split_once('\t')
                .ok_or_else(|| format!("{ATTEMPTS}: malformed row {line:?}"))?;
            let count = count
                .parse::<u32>()
                .map_err(|error| format!("{ATTEMPTS}: unit {id}: {error}"))?;
            Ok((id.to_owned(), count))
        })
        .collect()
}

/// Put a unit that still reads `running` back to `pending`, after the spawn it reserved failed.
/// `Ok(false)` when another writer moved the unit first. One attempt: the caller retries, off
/// its own event loop, because a release whose lock call fails leaves the unit `running` with no
/// lane after it.
pub fn release(store_dir: &Path, id: &str) -> Result<bool, String> {
    store(store_dir)?
        .unit_set_state_if(id, RUNNING, PENDING, None, "")
        .map(|released| released.is_some())
        .map_err(message)
}

/// [`release`] as `lane`: a live owner naming a different non-empty lane refuses it, naming the
/// owner. Lane `""` is the internal caller (failed-launch rollback, which runs before any owner
/// row exists): allowed only when the owner lane is empty or no live owner stands, so the
/// rollback still succeeds. Plain [`release`] stays ungated for the orphan reclaim.
pub fn release_for(store_dir: &Path, id: &str, lane: &str) -> Result<bool, String> {
    // Owner check and CAS in one store session under its lock. A `""` caller (the failed-launch
    // rollback, before any owner row exists) bypasses only an empty-lane or dead-pid row: the
    // helper filters both, so the rollback still succeeds with no live named owner.
    let mut writer = store(store_dir)?;
    if let Some(row) = writer.live_foreign_owner(id, lane).map_err(message)? {
        return Err(foreign_owner(id, &row, "refusing to release another lane's unit"));
    }
    writer
        .unit_set_state_if(id, RUNNING, PENDING, None, "")
        .map(|released| released.is_some())
        .map_err(message)
}

/// Move a unit in state `from` (failed or blocked) whose refused head has landed to `landed`, with the
/// sha, clearing its note. `Ok(false)` when the unit is no longer in that state.
pub fn land_from(store_dir: &Path, id: &str, from: &str, sha: &str) -> Result<bool, String> {
    store(store_dir)?
        .unit_set_state_if(id, from, LANDED, Some(sha), "")
        .map(|landed| landed.is_some())
        .map_err(message)
}

/// Moves an in-flight unit to failed with the note; Ok(false) when another writer already moved it.
/// Passing `None` for `sha` keeps the stored sha untouched (store.rs line 2105: `if let Some(sha) = sha { rows[index].sha = sha; }`).
pub fn fail_in_flight(store_dir: &Path, id: &str, note: &str) -> Result<bool, String> {
    store(store_dir)?
        .unit_set_state_if(id, IN_FLIGHT, FAILED, None, note)
        .map(|failed| failed.is_some())
        .map_err(message)
}

/// The facts the reconcile reads of one in-flight unit: its lane's state and whether its head is on main.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlightFacts {
    pub lane: LaneState,
    pub head_on_main: bool,
}

/// What the reconcile did to one in-flight row. `to` is `None` when the row is left alone; `applied` is
/// true only when the compare-and-set wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileLine {
    pub unit: String,
    pub from: &'static str,
    pub to: Option<&'static str>,
    pub applied: bool,
}

/// Decides each in-flight row from its supplied facts and, unless `dry_run`, moves it with a compare-and-set
/// from `in-flight`. A row a concurrent writer moved first reports `applied: false`.
pub fn reconcile_in_flight(
    store_dir: &Path,
    rows: &[(String, InFlightFacts)],
    dry_run: bool,
) -> Result<Vec<ReconcileLine>, String> {
    let mut store = store(store_dir)?;
    rows.iter()
        .map(|(id, facts)| {
            let to = decide_in_flight(facts.lane, facts.head_on_main);
            let applied = match to {
                Some(new) if !dry_run => {
                    let lane = format!("{:?}", facts.lane).to_lowercase();
                    let note = format!("reconcile: lane {lane}, head on main {}", facts.head_on_main);
                    store
                        .unit_set_state_if(id, IN_FLIGHT, new, None, &note)
                        .map(|moved| moved.is_some())
                        .map_err(message)?
                }
                _ => false,
            };
            Ok(ReconcileLine { unit: id.clone(), from: IN_FLIGHT, to, applied })
        })
        .collect()
}

/// The (unit id, lane id) pair of every row in the owners sidecar, in file order. A missing file reads as none.
pub fn unit_owner_lanes(store_dir: &Path) -> Result<Vec<(String, String)>, String> {
    Ok(read_unit_owners(store_dir)
        .map_err(message)?
        .into_iter()
        .map(|(unit, owner)| (unit, owner.lane))
        .collect())
}

/// `unit-audit.tsv`, read on the first lookup and kept: a refill pass builds one and looks every unit up in it.
pub struct Audit {
    path: PathBuf,
    text: OnceCell<Result<String, String>>,
}

impl Audit {
    pub fn new(store_dir: &Path) -> Self {
        Self {
            path: store_dir.join(UNIT_AUDIT),
            text: OnceCell::new(),
        }
    }

    /// The timestamp (UTC, as the store writes it) of the last transition of unit `id` into `state`.
    /// `Ok(None)` when the audit holds no such row; a missing file reads as holding none.
    pub fn entered_at(&self, id: &str, state: &str) -> Result<Option<&str>, String> {
        let text = self.text.get_or_init(|| match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(format!("reading {UNIT_AUDIT}: {error}")),
        });
        let text = text.as_ref().map_err(String::clone)?;
        Ok(text.lines().rev().find_map(|line| {
            let mut cols = line.split('\t');
            let ts = cols.next()?;
            // `nth(1)` skips the `from` column.
            (cols.next()? == id && cols.nth(1)? == state).then_some(ts)
        }))
    }

    /// Millis until unit `id` has been `running` for `secs`, by its last `running` audit row; 0 when
    /// no such row or it is unreadable (fail-open). The refill arms this long.
    pub fn claim_grace_ms(&self, id: &str, secs: i64) -> i64 {
        let Ok(Some(entered)) = self.entered_at(id, RUNNING) else { return 0 };
        let Some(then) = parse_iso_millis(entered) else { return 0 };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        (secs.saturating_mul(1_000) - (now - then)).max(0)
    }
}

/// Epoch millis of a store audit timestamp (the UTC `...T..:..:..Z` shape `now_iso` writes, with
/// an optional `.mmm`); `None` off-shape.
fn parse_iso_millis(text: &str) -> Option<i64> {
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || sec > 60
    {
        return None;
    }
    // The store writes exactly three fraction digits (`store.rs` `format_iso_millis`); any other
    // fraction width is off-shape and reads as no audit time (fail-open).
    let millis = match text.get(19..) {
        Some(rest) => {
            let rest = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')).unwrap_or(rest);
            if rest.is_empty() {
                0
            } else if rest.len() == 4
                && rest.starts_with('.')
                && rest[1..].bytes().all(|b| b.is_ascii_digit())
            {
                rest[1..].parse::<i64>().ok()?
            } else {
                return None;
            }
        }
        None => 0,
    };
    // Days from civil (Howard Hinnant), epoch 1970-01-01.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((((days * 24 + hour) * 60 + minute) * 60 + sec) * 1_000 + millis)
}

fn store(store_dir: &Path) -> Result<Store, String> {
    Store::open(&store_dir.to_string_lossy(), false).map_err(message)
}

fn message(error: OrchError) -> String {
    match error {
        OrchError::Usage(text) => text,
        OrchError::User(text) => text,
        OrchError::NotFound(text, _) => text,
    }
}

