//! Store and git reads behind the Units board. IO only: called from the background refresh.
//! A missing file, row or line is skipped; nothing here panics on malformed input.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;

use crate::ui::config;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitRow {
    pub unit: String,
    pub head: Option<String>,
    /// units.tsv state. A row whose track column holds `--state` takes the playbook column.
    pub status: String,
    /// Always None: units.tsv has no batch column.
    pub batch: Option<String>,
    /// units.tsv brief_path column when it names a directory under a `-wt/` tree.
    pub worktree: Option<String>,
    /// The lane that claimed the board task; None when no lane has, and always None from units.tsv.
    pub lane: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateReceipt {
    pub sha: String,
    pub host: String,
    pub crates: String,
    pub started: SystemTime,
    pub queue_secs: Option<u64>,
    /// None = no exit line yet.
    pub exit: Option<i32>,
}

/// One landing attempt from `frank-land-event` lines, grouped by attempt id.
#[derive(Clone, Debug)]
pub struct LandAttempt {
    /// Unit field of the queue events (a LAND-BATCH id).
    pub batch: String,
    pub sha: String,
    pub started: Option<SystemTime>,
    pub ended: Option<SystemTime>,
    pub exit: Option<i32>,
}

/// A `build-slot.sh <holder>` process that holds no slot yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotWait {
    pub holder: String,
    /// `lane-N` from the waiter's command or an ancestor's.
    pub lane: Option<String>,
    /// The holder starts with `gate-`.
    pub gate: bool,
    pub secs: u64,
}

#[derive(Clone, Debug, Default)]
pub struct StageInputs {
    pub units: Vec<UnitRow>,
    pub gate_receipts: Vec<GateReceipt>,
    pub land_attempts: Vec<LandAttempt>,
    /// Build-slot and gate waits from the last snapshot (see `live_slot_waits`).
    pub live_waits: Vec<SlotWait>,
    /// Gate runs holding a build slot from the last snapshot (see `live_gate_runs`).
    pub live_gates: Vec<SlotWait>,
    /// Unit -> (sha, date) of its newest `land/<unit>` tag in the repo.
    pub landed_tags: HashMap<String, (String, SystemTime)>,
    /// Heads with a `REVIEW: CLEAN <head40>` line in reports/<UNIT>.md.
    pub clean_review: HashSet<String>,
    /// (unit, head40) pairs with a live/<UNIT>-<head40>.txt frame record.
    pub frame_heads: HashSet<(String, String)>,
    /// Heads whose diff touches UI paths (frank-land.sh live_frame_check predicate).
    pub ui_heads: HashSet<String>,
    /// Units whose worktree status is clean (ignoring *.log and .DS_Store).
    pub clean_trees: HashSet<String>,
    /// Unit -> recorded text, from the latest inbox row per unit when that row is blocked.
    pub blocked: HashMap<String, String>,
    /// units.tsv rows that needed a repair (track column held `--state`) or had the wrong width.
    pub malformed: usize,
}

/// The chat's unit rows and the landing attempts behind their Landed stages, as its feed published them.
#[derive(Clone, Debug, Default)]
struct Published {
    units: Vec<UnitRow>,
    attempts: Vec<LandAttempt>,
}

static PUBLISHED: LazyLock<Mutex<Option<Published>>> = LazyLock::new(|| Mutex::new(None));

/// Replaces the rows the Units tab reads with the chat's own, and the attempts the pipeline row counts from.
/// The chat's feed calls it on each publish.
pub fn publish_units(rows: Vec<UnitRow>, attempts: Vec<LandAttempt>) {
    if let Ok(mut published) = PUBLISHED.lock() {
        *published = Some(Published { units: rows, attempts });
    }
}

/// The stage inputs the published rows give on their own, with no filesystem or ps read: `None` until a chat
/// publishes. The slot and gate waits, receipts, reviews, git tags and inbox facts stay in `load`.
pub(crate) fn published_inputs() -> Option<StageInputs> {
    let published = PUBLISHED.lock().ok()?.as_ref()?.clone();
    Some(StageInputs {
        units: published.units,
        land_attempts: published.attempts,
        ..StageInputs::default()
    })
}

/// Gate receipts are read from `frank_remote_receipts_script`; with the key unset there are none. Errs when paths.toml
/// is malformed or the key's value is blank or not a string; the caller shows it. `trunk` is the ref a head's UI diff is
/// read against.
pub fn load(store: &Path, trunk: &str) -> Result<StageInputs, String> {
    let receipt_dir = crate::panel_assets::path_value_opt("frank_remote_receipts_script")?;
    let (units, malformed) = match PUBLISHED.lock().ok().and_then(|published| published.clone()) {
        Some(published) => (published.units, 0),
        None => read_units(&store.join("units.tsv")),
    };
    let heads: HashSet<String> = units.iter().filter_map(|u| u.head.clone()).collect();
    let gate_receipts = receipt_dir.map(|dir| read_receipts(&dir, &heads)).unwrap_or_default();
    let land_attempts = read_land_attempts(&store.join("units"));
    let clean_review = read_reviews(store, &units);
    let gated: HashSet<String> = gate_receipts
        .iter()
        .filter(|r| r.exit == Some(0))
        .map(|r| r.sha.clone())
        .collect();
    let frame_heads = read_frames(&store.join("live"));
    let ui_heads = ui_heads(&units, &clean_review, &gated, trunk);
    let clean_trees = clean_trees(&units, &clean_review);
    let blocked = read_blocked(&store.join("inbox.tsv"));
    let live_waits = live_slot_waits(config::waiting_secs());
    let live_gates = live_gate_runs();
    let unit_ids: HashSet<&str> = units.iter().map(|u| bare_id(&u.unit)).collect();
    // Pool units' Landed today reads the tags only with the Waiting view on: off, no unit is landed by tag.
    let landed_tags = if config::waiting_view() {
        read_landed_tags(&unit_ids)
    } else {
        HashMap::new()
    };
    Ok(StageInputs {
        units,
        gate_receipts,
        land_attempts,
        live_waits,
        live_gates,
        landed_tags,
        clean_review,
        frame_heads,
        ui_heads,
        clean_trees,
        blocked,
        malformed,
    })
}

/// The unit id a board or store unit name carries: the text before its first space. A board row's
/// name is `<id> <title>`; a units.tsv name is the id alone.
pub fn bare_id(unit: &str) -> &str {
    unit.split(' ').next().unwrap_or(unit)
}

/// The name the device strip's running list draws: a board row's title, the text after its first space, or the
/// whole name when it has none. The id stays in the stored name, because the wait match reads it (`waits_on_unit`).
pub fn row_title(unit: &str) -> &str {
    unit.split_once(' ').map_or(unit, |(_, title)| title)
}

/// The build-slot directory `tools/build-slot.sh` writes, whose slot pids sit at `<dir>/N/pid`.
/// `BUILD_SLOT_DIR` is read first, as build-slot.sh reads it (`${BUILD_SLOT_DIR:-...}`). Without it,
/// the chat hands the column `<gate.slotDir>/.local-slots` (gates.rs), so the directory is that path's
/// parent. None when neither is set.
fn build_slot_dir() -> Option<PathBuf> {
    std::env::var_os("BUILD_SLOT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            config::gate_slot_dir().and_then(|records| Path::new(&records).parent().map(Path::to_path_buf))
        })
}

/// Pids of the holders named by `<slot>/pid` in each numeric slot directory.
fn slot_pids(dir: &Path) -> HashSet<u32> {
    let Ok(entries) = fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            name.to_str()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| fs::read_to_string(e.path().join("pid")).ok()?.trim().parse().ok())
        .collect()
}

static LANE_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"lanes/(lane-\d+)/wt").expect("lane regex"));

/// How long a ps snapshot and a process's cwd lane stay cached. Only the Units and Work boards read them.
/// A new wait or gate run shows within this, plus the OrchStore worker's 3 s sleep and one redraw: under 30 s.
const SNAPSHOT_TTL: Duration = Duration::from_secs(24);

/// The cwd lane of each waiter and slot holder, by pid, as the last `refresh_snapshots` read it. A
/// pid that had no lane is kept as None.
static CWD_LANES: LazyLock<Mutex<HashMap<u32, Option<String>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The lane of the process `pid` as the last refresh read it. It reads no process here, so the UI
/// thread never waits on one.
fn cwd_lane(pid: u32) -> Option<String> {
    CWD_LANES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&pid)
        .cloned()
        .flatten()
}

/// The lane of the process `pid` from its working directory. macOS reads it with libproc
/// (`PROC_PIDVNODEPATHINFO`); elsewhere it is `/proc/<pid>/cwd`. No process is spawned.
fn process_cwd_lane(pid: u32) -> Option<String> {
    LANE_PATH
        .captures(&process_cwd(pid)?)
        .map(|c| c[1].to_owned())
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: u32) -> Option<String> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo fills at most `size` bytes of `info` and reports how many it wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call wrote the whole struct.
    let info = unsafe { info.assume_init() };
    let bytes: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .as_flattened()
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8(bytes).ok()
}

#[cfg(not(target_os = "macos"))]
fn process_cwd(pid: u32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/cwd")).ok()?.into_os_string().into_string().ok()
}

/// One `ps -axo pid,ppid,etime,command` row. The command keeps its inner spaces.
fn ps_row(line: &str) -> Option<(u32, u32, &str, &str)> {
    fn field(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace)?;
        Some((&s[..end], s[end..].trim_start()))
    }
    let (pid, rest) = field(line)?;
    let (ppid, rest) = field(rest)?;
    let (etime, command) = field(rest)?;
    Some((pid.parse().ok()?, ppid.parse().ok()?, etime, command))
}

/// `[[dd-]hh:]mm:ss`, as `ps` prints elapsed time.
fn etime_secs(s: &str) -> Option<u64> {
    let (days, clock) = match s.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, s),
    };
    let parts = clock
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    let (hours, mins, secs) = match parts[..] {
        [m, s] => (0, m, s),
        [h, m, s] => (h, m, s),
        _ => return None,
    };
    Some(((days * 24 + hours) * 60 + mins) * 60 + secs)
}

/// The holder a `build-slot.sh <holder> ...` command names: the word after the script, which is
/// the first or second word (`bash tools/build-slot.sh`). A policy copy, `bash <dir>/policy/<sha>.sh
/// <holder> ...`, which build-slot.sh execs, is a script word too.
fn build_slot_holder(command: &str) -> Option<&str> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let at = words.iter().take(2).position(|w| {
        w.ends_with("build-slot.sh")
            || (w.ends_with(".sh")
                && Path::new(w).parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) == Some("policy"))
    })?;
    words.get(at + 1).copied()
}

/// The `ps` rows by pid: parent pid, elapsed time and command.
fn ps_rows(ps_text: &str) -> BTreeMap<u32, (u32, &str, &str)> {
    ps_text
        .lines()
        .filter_map(ps_row)
        .map(|(pid, ppid, etime, command)| (pid, (ppid, etime, command)))
        .collect()
}

/// The lane of process `pid` whose parent is `ppid`: its command's `lanes/lane-N/wt`, else its
/// working directory's (`cwd_lane`), else the nearest ancestor's (`ps` walk, 50 steps at most). The
/// ancestor comes last: a daemon started from a lane's worktree would hand every child that lane.
fn lane_of_row(rows: &BTreeMap<u32, (u32, &str, &str)>, pid: u32, ppid: u32, command: &str) -> Option<String> {
    let lane_in = |command: &str| LANE_PATH.captures(command).map(|c| c[1].to_owned());
    if let Some(lane) = lane_in(command) {
        return Some(lane);
    }
    if let Some(lane) = cwd_lane(pid) {
        return Some(lane);
    }
    let mut up = ppid;
    for _ in 0..50 {
        let &(parent, _, parent_command) = rows.get(&up)?;
        if let Some(lane) = lane_in(parent_command) {
            return Some(lane);
        }
        up = parent;
    }
    None
}

/// The `(pid, holder, grant)` triples the numeric slot directories record: `<slot>/pid` and `<slot>/holder`,
/// and the grant epoch in seconds, read from the `<dir>/.local-slots/slot-N` link whose target is `{pid}:{epoch}`.
/// A slot without a readable pid is left out; a slot without a holder name gets an empty one; a slot
/// without a grant link, or whose link names another pid (a reused slot's previous owner), gets None.
fn slot_holders(dir: &Path) -> Vec<(u32, String, Option<u64>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            name.to_str()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| {
            let pid: u32 = fs::read_to_string(e.path().join("pid")).ok()?.trim().parse().ok()?;
            let holder = fs::read_to_string(e.path().join("holder")).unwrap_or_default().trim().to_owned();
            let link = dir
                .join(".local-slots")
                .join(format!("slot-{}", e.file_name().to_string_lossy()));
            let grant = fs::read_link(link).ok().and_then(|target| {
                let target = target.to_string_lossy();
                let (owner, epoch) = target.rsplit_once(':')?;
                (owner.parse::<u32>().ok()? == pid).then_some(epoch.parse::<u64>().ok()?)
            });
            Some((pid, holder, grant))
        })
        .collect()
}

/// The waiters among the `ps` rows: each `build-slot.sh` process whose pid no slot file holds,
/// that has waited at least `min_secs`. The lane comes from the argv, else the waiter's cwd (`cwd_lane`,
/// as the last refresh read it), else its ancestors (`lane_of_row`). The cwd is read from the process, not the arguments.
pub fn parse_slot_waits(ps_text: &str, slot_pids: &HashSet<u32>, min_secs: u64) -> Vec<SlotWait> {
    let rows = ps_rows(ps_text);
    rows.iter()
        .filter(|(pid, (ppid, _, _))| !slot_pids.contains(*pid) && !slot_pids.contains(ppid))
        .filter_map(|(&pid, &(ppid, etime, command))| {
            let holder = build_slot_holder(command)?;
            let secs = etime_secs(etime)?;
            (secs >= min_secs).then(|| SlotWait {
                holder: holder.to_owned(),
                lane: lane_of_row(&rows, pid, ppid, command),
                gate: holder.starts_with("gate-"),
                secs,
            })
        })
        .collect()
}

/// The gate runs holding a slot, from the slot dirs' `holder` names (`<slot>/holder`, written by
/// tools/build-slot.sh). A holder that is a policy copy (`exec bash policy/<sha>.sh <holder> ...`) has no
/// build-slot argv, so its name is read from the slot, not from its command. A holder with no grant
/// has not been granted a slot yet, so it is left out, as is a gate holder whose pid `ps` no longer lists.
/// Its secs run from its grant to `taken` (the snapshot's epoch seconds), not from its process age, which
/// includes the time it queued. Reads each holder's cwd as `parse_slot_waits` does.
pub fn parse_slot_holds(ps_text: &str, holders: &[(u32, String, Option<u64>)], taken: u64) -> Vec<SlotWait> {
    let rows = ps_rows(ps_text);
    holders
        .iter()
        .filter(|(_, holder, _)| holder.starts_with("gate-"))
        .filter_map(|(pid, holder, grant)| {
            let &(ppid, _, command) = rows.get(pid)?;
            Some(SlotWait {
                holder: holder.clone(),
                lane: lane_of_row(&rows, *pid, ppid, command),
                gate: true,
                secs: taken.saturating_sub((*grant)?),
            })
        })
        .collect()
}

/// The `ps` table and slot pids, read at most once per `SNAPSHOT_TTL`: a board refresh asks more than once.
struct PsSnapshot {
    taken: SystemTime,
    ps: String,
    slot_pids: HashSet<u32>,
    slot_holders: Vec<(u32, String, Option<u64>)>,
}

static PS_SNAPSHOT: LazyLock<Mutex<Option<PsSnapshot>>> = LazyLock::new(|| Mutex::new(None));

/// Takes a new `ps` snapshot, with the cwd lane of each waiter and slot holder, when the cached one
/// is older than `SNAPSHOT_TTL`. It spawns `ps` and reads libproc, so only the OrchStore worker
/// calls it (`ui/orch.rs`); the readers below never do. The snapshot is built before its lock is
/// taken, so a reader never waits on the spawn.
pub fn refresh_snapshots() {
    let fresh = PS_SNAPSHOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|c| c.taken.elapsed().is_ok_and(|age| age < SNAPSHOT_TTL));
    if fresh {
        return;
    }
    let ps = Command::new("ps")
        .args(["-axo", "pid,ppid,etime,command"])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let slot_pids = build_slot_dir().map(|dir| slot_pids(&dir)).unwrap_or_default();
    let slot_holders = build_slot_dir().map(|dir| slot_holders(&dir)).unwrap_or_default();
    let lane_pids: Vec<u32> = ps_rows(&ps)
        .iter()
        .filter(|(_, (_, _, command))| build_slot_holder(command).is_some())
        .map(|(&pid, _)| pid)
        .chain(slot_holders.iter().map(|(pid, _, _)| *pid))
        .collect();
    let lanes: HashMap<u32, Option<String>> = lane_pids
        .into_iter()
        .map(|pid| (pid, process_cwd_lane(pid)))
        .collect();
    *CWD_LANES.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = lanes;
    *PS_SNAPSHOT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PsSnapshot {
        taken: SystemTime::now(),
        ps,
        slot_pids,
        slot_holders,
    });
}

/// Reads `read` over the last snapshot the worker took. Reads no process.
fn read_snapshot<T: Default>(read: impl FnOnce(&PsSnapshot) -> T) -> T {
    PS_SNAPSHOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(read)
        .unwrap_or_default()
}

/// Build-slot and gate waiters in the last snapshot that have waited at least `min_secs`. None while
/// `panel.waitingView` is off, so no view or label reads a wait.
pub fn live_slot_waits(min_secs: u64) -> Vec<SlotWait> {
    if !config::waiting_view() {
        return Vec::new();
    }
    crate::ui::orch::start_refresher();
    read_snapshot(|c| parse_slot_waits(&c.ps, &c.slot_pids, min_secs))
}

/// The gate runs holding a build slot in the last snapshot. Read whatever `panel.waitingView` is, so a
/// gate run shows as Gating with the view off too; `live_slot_waits` stays behind the view.
pub fn live_gate_runs() -> Vec<SlotWait> {
    crate::ui::orch::start_refresher();
    read_snapshot(|c| {
        let taken = c.taken.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        parse_slot_holds(&c.ps, &c.slot_holders, taken)
    })
}

/// `379-prompt-reload-2` -> `379-prompt-reload`: the `-N` a re-tag of the same unit adds. The strip
/// happens only when the base is a unit id, so `anthropic-first-token-494` keeps its name.
fn tag_unit<'a>(name: &'a str, unit_ids: &HashSet<&str>) -> &'a str {
    match name.rsplit_once('-') {
        Some((unit, n))
            if unit_ids.contains(unit) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) =>
        {
            unit
        }
        _ => name,
    }
}

/// The `land/<unit>[-N]` tags, from the repo the chat runs in. The newest tag of a unit wins. The
/// sha is the commit the tag peels to (`%(*objectname)`), else the tag's own object.
fn read_landed_tags(unit_ids: &HashSet<&str>) -> HashMap<String, (String, SystemTime)> {
    let Ok(out) = Command::new("git")
        .args([
            "for-each-ref",
            "refs/tags/land/",
            "--format=%(refname:short)%09%(if)%(*objectname)%(then)%(*objectname)%(else)%(objectname)%(end)%09%(creatordate:unix)",
        ])
        .output()
    else {
        return HashMap::new();
    };
    if !out.status.success() {
        return HashMap::new();
    }
    let mut tags: HashMap<String, (String, SystemTime)> = HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        let &[name, sha, unix] = cols.as_slice() else {
            continue;
        };
        let Some(unit) = name.strip_prefix("land/").map(|n| tag_unit(n, unit_ids)) else {
            continue;
        };
        let Ok(secs) = unix.parse::<u64>() else {
            continue;
        };
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        if tags.get(unit).is_none_or(|(_, prev)| *prev < at) {
            tags.insert(unit.to_owned(), (sha.to_owned(), at));
        }
    }
    tags
}

fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}

/// Columns: id, track, state, branch, pr, head_sha, brief_path, playbook (8 per row).
/// orch.ts misordered rows put the literal `--state` in track; their real state is the
/// playbook column, so those rows are counted in `malformed` and parsed from column 8.
fn read_units(path: &Path) -> (Vec<UnitRow>, usize) {
    let Ok(text) = fs::read_to_string(path) else {
        return (Vec::new(), 0);
    };
    let mut malformed = 0;
    let rows = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() != 8 || cols[0].is_empty() {
                malformed += 1;
                return None;
            }
            let status = if cols[1] == "--state" {
                malformed += 1;
                cols[7]
            } else {
                cols[2]
            };
            let worktree = non_empty(cols[6])
                .filter(|p| p.contains("-wt/") && Path::new(p).is_dir());
            Some(UnitRow {
                unit: cols[0].to_owned(),
                head: non_empty(cols[5]),
                status: status.to_owned(),
                batch: None,
                worktree,
                lane: None,
            })
        })
        .collect();
    (rows, malformed)
}

/// `frank-gate-<sha40>-<host>-<crates>-<ts>.log`; legacy names without a host are not matched.
fn receipt_sha(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("frank-gate-")?;
    let sha = rest.get(..40)?;
    let ok = rest.as_bytes().get(40) == Some(&b'-') && is_hex40(sha);
    ok.then_some(sha)
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn line_value(text: &str, prefix: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix(prefix))
        .next_back()
        .map(|v| v.trim().to_owned())
}

/// Reads only receipts whose sha is a unit head. A receipt with no host line is skipped.
fn read_receipts(receipt_dir: &Path, heads: &HashSet<String>) -> Vec<GateReceipt> {
    let Ok(entries) = fs::read_dir(receipt_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(sha) = name.to_str().and_then(receipt_sha) else {
            continue;
        };
        if !heads.contains(sha) {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Some(host) = line_value(&text, "frank-gate: host ") else {
            continue;
        };
        out.push(GateReceipt {
            sha: sha.to_owned(),
            host,
            crates: line_value(&text, "frank-gate-remote: scope ").unwrap_or_default(),
            started: entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            queue_secs: line_value(&text, "frank-gate: queue ")
                .and_then(|v| v.trim_end_matches('s').parse().ok()),
            exit: line_value(&text, "frank-gate: exit ").and_then(|v| v.parse().ok()),
        });
    }
    out
}

fn parse_ts(s: &str) -> Option<SystemTime> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    Some(SystemTime::from(dt.with_timezone(&Utc)))
}

/// Groups `frank-land-event {json}` lines from store/units/*.log by attempt id.
fn read_land_attempts(dir: &Path) -> Vec<LandAttempt> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut by_attempt: HashMap<String, LandAttempt> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        add_land_events(&text, &mut by_attempt);
    }
    finish_land_attempts(by_attempt)
}

/// The landing attempts in one text of `frank-land-event` lines, grouped by attempt id. The chat's feed passes
/// the attempts log it writes, the text the Units tab reads back from that file.
pub fn land_attempts_in(text: &str) -> Vec<LandAttempt> {
    let mut by_attempt = HashMap::new();
    add_land_events(text, &mut by_attempt);
    finish_land_attempts(by_attempt)
}

fn add_land_events(text: &str, by_attempt: &mut HashMap<String, LandAttempt>) {
    for line in text.lines() {
        let Some(json) = line.strip_prefix("frank-land-event ") else {
            continue;
        };
        let Ok(ev) = serde_json::from_str::<Value>(json) else {
            continue;
        };
        let Some(attempt) = ev["attempt"].as_str() else {
            continue;
        };
        let att = by_attempt.entry(attempt.to_owned()).or_insert_with(|| LandAttempt {
            batch: String::new(),
            sha: String::new(),
            started: None,
            ended: None,
            exit: None,
        });
        let sha = ev["sha"].as_str().unwrap_or("-");
        if sha != "-" && att.sha.is_empty() {
            att.sha = sha.to_owned();
        }
        let unit = ev["unit"].as_str().unwrap_or("");
        if !unit.is_empty() && att.batch.is_empty() {
            att.batch = unit.to_owned();
        }
        let ts = ev["ts"].as_str().and_then(parse_ts);
        match ev["event"].as_str() {
            Some("land_start") => att.started = ts,
            Some("land_end") => {
                att.ended = ts;
                att.exit = ev["exit_code"].as_i64().map(|c| c as i32);
            }
            _ => {}
        }
    }
}

fn finish_land_attempts(by_attempt: HashMap<String, LandAttempt>) -> Vec<LandAttempt> {
    by_attempt
        .into_values()
        .filter(|a| !a.sha.is_empty())
        .collect()
}

/// Reads reports/<UNIT>.md; returns heads whose own head has a `REVIEW: CLEAN` line.
fn read_reviews(store: &Path, units: &[UnitRow]) -> HashSet<String> {
    let mut clean = HashSet::new();
    for u in units {
        let Some(head) = u.head.as_deref() else {
            continue;
        };
        if matches!(u.status.as_str(), "landed" | "absorbed" | "dropped") {
            continue;
        }
        let Ok(text) = fs::read_to_string(store.join("reports").join(format!("{}.md", u.unit)))
        else {
            continue;
        };
        for line in text.lines() {
            let Some(at) = line.find("REVIEW: ") else {
                continue;
            };
            let mut parts = line[at + "REVIEW: ".len()..].split_whitespace();
            let (Some(verdict), Some(sha)) = (parts.next(), parts.next()) else {
                continue;
            };
            if sha != head || !is_hex40(sha) {
                continue;
            }
            if verdict == "CLEAN" {
                clean.insert(head.to_owned());
            }
        }
    }
    clean
}

/// live/<UNIT>-<head40>.txt
fn read_frames(dir: &Path) -> HashSet<(String, String)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let stem = name.to_str()?.strip_suffix(".txt")?;
            let split = stem.len().checked_sub(41)?;
            let (unit, dash_sha) = (stem.get(..split)?, stem.get(split..)?);
            let sha = dash_sha.strip_prefix('-')?;
            (is_hex40(sha) && !unit.is_empty()).then(|| (unit.to_owned(), sha.to_owned()))
        })
        .collect()
}

/// Units whose head is clean-reviewed and gated; only these pay for a git diff.
/// A failed diff counts as UI, so the frame record is required (the stricter reading).
fn ui_heads(units: &[UnitRow], clean: &HashSet<String>, gated: &HashSet<String>, trunk: &str) -> HashSet<String> {
    units
        .iter()
        .filter_map(|u| {
            let head = u.head.as_deref()?;
            if !(clean.contains(head) && gated.contains(head)) {
                return None;
            }
            let wt = u.worktree.as_deref()?;
            touches_ui(Path::new(wt), trunk).then(|| head.to_owned())
        })
        .collect()
}

fn touches_ui(wt: &Path, trunk: &str) -> bool {
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["diff", "--name-only", trunk, "HEAD"])
        .output()
    else {
        return true;
    };
    if !out.status.success() {
        return true;
    }
    String::from_utf8_lossy(&out.stdout).lines().any(|f| {
        f.starts_with("crates/frank_chat/src/ui/")
            || f.starts_with("crates/frank_tui/")
            || f == "crates/frank_chat/src/panel_wire.rs"
    })
}

/// Units with a clean-reviewed head whose worktree has no changes.
fn clean_trees(units: &[UnitRow], clean: &HashSet<String>) -> HashSet<String> {
    units
        .iter()
        .filter(|u| u.head.as_ref().is_some_and(|h| clean.contains(h)))
        .filter(|u| u.worktree.as_deref().and_then(|wt| dirty_count(Path::new(wt))) == Some(0))
        .map(|u| u.unit.clone())
        .collect()
}

fn dirty_count(wt: &Path) -> Option<usize> {
    let out = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["status", "--porcelain"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(
        text.lines()
            .filter(|l| !l.ends_with(".log") && !l.ends_with(".DS_Store"))
            .count(),
    )
}

/// inbox.tsv: ts, agent, unit, status, report_path. The latest row per unit decides; the
/// status is case-folded, and the recorded text is report_path.
fn read_blocked(path: &Path) -> HashMap<String, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut latest: HashMap<String, String> = HashMap::new();
    let mut blocked: HashSet<String> = HashSet::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 5 || cols[2].is_empty() {
            continue;
        }
        if cols[3].eq_ignore_ascii_case("blocked") {
            let reason = if cols[4].is_empty() { "blocked" } else { cols[4] };
            latest.insert(cols[2].to_owned(), reason.to_owned());
            blocked.insert(cols[2].to_owned());
        } else {
            blocked.remove(cols[2]);
        }
    }
    latest.retain(|unit, _| blocked.contains(unit));
    latest
}

