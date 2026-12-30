//! The where-it-runs line of `frank lane list`: how many lanes ran on each machine, and where each
//! build step ran. The steps come from the `wait.log` that `tools/build-slot.sh` appends to in the
//! build slot directory (`gate.slotDir`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use frank_runtime::runtime::setup::Setup;
use frank_settings::remote::{LOCAL, host_glyph, is_this_machine};
use frank_settings::{Settings, gate};
use frank_types::LaneState;
use frank_panel_wire::{HostCount, HostSteps, LaneInfo, WhereRuns};

/// The build steps one host ran, by command. `fallback` counts the local steps a refused remote
/// spawn fell back to; those are also in `clippy`, `test` or `other`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Steps {
    pub clippy: usize,
    pub test: usize,
    pub other: usize,
    pub fallback: usize,
}

/// Adds the build steps in a `wait.log` to `hosts`, keyed by host: `local` for a step with
/// `remote=-`, else the machine named after `remote=`. A step row carries `class=` and `remote=`
/// before its `cmd=`. The `load=`, `remote-check=` and `remote-prune=` rows carry neither, so they
/// are not steps.
fn add_steps(hosts: &mut BTreeMap<String, Steps>, log: &str) {
    for line in log.lines() {
        let Some((head, cmd)) = line.split_once(" cmd=") else {
            continue;
        };
        let fields: Vec<&str> = head.split_whitespace().collect();
        let Some(remote) = fields
            .iter()
            .find_map(|field| field.strip_prefix("remote="))
        else {
            continue;
        };
        if !fields.iter().any(|field| field.starts_with("class=")) {
            continue;
        }
        let host = if remote == "-" { LOCAL } else { remote };
        let steps = hosts.entry(host.to_owned()).or_default();
        if fields.contains(&"fallback=local") {
            steps.fallback += 1;
        }
        let words: Vec<&str> = cmd.split_whitespace().collect();
        if words.contains(&"clippy") {
            steps.clippy += 1;
        } else if words.contains(&"test") {
            steps.test += 1;
        } else {
            steps.other += 1;
        }
    }
}

/// The where-it-runs counts: lanes per machine, and build steps per machine. `lane_hosts` holds one
/// host per lane row, `local` for this machine; `glyph` names each machine's glyph. Rows are `local`
/// first, then by name. Both the lane list line and the Agents tab draw these counts.
pub fn summary(
    lane_hosts: &[&str],
    steps: &BTreeMap<String, Steps>,
    glyph: impl Fn(&str) -> String,
) -> WhereRuns {
    let mut lanes: BTreeMap<&str, usize> = BTreeMap::new();
    for &host in lane_hosts {
        *lanes.entry(host).or_default() += 1;
    }
    let lanes = local_first(lanes.into_iter())
        .map(|(host, count)| HostCount {
            host: host.to_owned(),
            glyph: glyph(host),
            count,
        })
        .collect();
    let mut builds: Vec<HostSteps> = steps
        .iter()
        .filter(|(host, _)| host.as_str() != LOCAL)
        .map(|(host, counts)| host_steps(host, counts, &glyph))
        .collect();
    if let Some(counts) = steps.get(LOCAL) {
        builds.push(host_steps(LOCAL, counts, &glyph));
    }
    WhereRuns { lanes, builds }
}

/// The where-it-runs counts the chat and the Agents tab draw: lanes per machine from the daemon's
/// lane hosts, and build steps per machine from `wait.log`. `settings` is the set the caller read at
/// start; the machine names, glyphs and `gate.slotDir` apply at a new process, so a feed reads only
/// `wait.log`, and of that only the bytes appended since the last call (see `build_steps`). `None`
/// when no lane runs on a machine.
pub fn of_lanes(settings: &Settings, agent_dir: &Path, lanes: &[LaneInfo]) -> Option<WhereRuns> {
    let hosts: Vec<&str> = lanes
        .iter()
        .filter(|lane| !lane.host.is_empty() && matches!(lane.state, LaneState::Running | LaneState::Unknown))
        .map(|lane| {
            if is_this_machine(settings, &lane.host) {
                LOCAL
            } else {
                lane.host.as_str()
            }
        })
        .collect();
    if hosts.is_empty() {
        return None;
    }
    let steps = build_steps(settings, agent_dir).unwrap_or_default();
    Some(summary(&hosts, &steps, |host| host_glyph(settings, host)))
}

fn host_steps(host: &str, counts: &Steps, glyph: &impl Fn(&str) -> String) -> HostSteps {
    HostSteps {
        host: host.to_owned(),
        glyph: glyph(host),
        clippy: counts.clippy,
        test: counts.test,
        other: counts.other,
        fallback: counts.fallback,
    }
}

/// The one-line summary for `lane list`, `where it runs: lanes <local> 2, <remote> 1 · builds
/// <remote> clippy 3 test 1, <local> 2 (fallback 1)`, with each host drawn under its glyph. `None`
/// when no lane is listed.
pub fn line(runs: &WhereRuns) -> Option<String> {
    if runs.lanes.is_empty() {
        return None;
    }
    let lanes: Vec<String> = runs
        .lanes
        .iter()
        .map(|row| format!("{} {}", row.host, row.count))
        .collect();
    let mut builds: Vec<String> = Vec::new();
    for row in &runs.builds {
        if row.host == LOCAL {
            let total = row.clippy + row.test + row.other;
            let mut entry = format!("{LOCAL} {total}");
            if row.fallback > 0 {
                entry.push_str(&format!(" (fallback {})", row.fallback));
            }
            builds.push(entry);
        } else {
            let mut entry = format!("{} clippy {} test {}", row.host, row.clippy, row.test);
            if row.other > 0 {
                entry.push_str(&format!(" other {}", row.other));
            }
            builds.push(entry);
        }
    }
    let builds = if builds.is_empty() {
        "none".to_owned()
    } else {
        builds.join(", ")
    };
    Some(format!(
        "where it runs: lanes {} · builds (all time) {builds}",
        lanes.join(", ")
    ))
}

/// The parse of the `wait.log` last read, and the file identity it was read at. `consumed` is the
/// byte offset of the end of its last complete line; a partial trailing line is read once its
/// newline is written.
static WAIT_LOG: Mutex<Option<WaitLogCache>> = Mutex::new(None);

struct WaitLogCache {
    path: PathBuf,
    inode: u64,
    mtime: SystemTime,
    size: u64,
    consumed: u64,
    hosts: BTreeMap<String, Steps>,
}

/// The build steps `wait.log` holds, by host, from the build slot directory (`gate.slotDir`). A
/// missing log holds none.
pub fn build_steps(
    settings: &Settings,
    agent_dir: &Path,
) -> Result<BTreeMap<String, Steps>, String> {
    let dir =
        gate::slot_dir(settings, agent_dir).map_err(|error| format!("gate.slotDir: {error:#}"))?;
    wait_log_steps(&dir.join("wait.log"))
}

/// The build steps in the `wait.log` at `log`, reusing the parse of the last call. An unchanged file
/// (same path, inode, mtime and size) returns the held steps without opening it. A file that only
/// grew from the same inode is read from the last complete line on. A replaced, shrunk or different
/// file is parsed from the start, and a missing one drops the cache.
fn wait_log_steps(log: &Path) -> Result<BTreeMap<String, Steps>, String> {
    let fail = |error: io::Error| format!("{}: {error}", log.display());
    let mut cache = WAIT_LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let meta = match std::fs::metadata(log) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            *cache = None;
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(fail(error)),
    };
    let mtime = meta.modified().map_err(fail)?;
    if let Some(held) = cache.as_ref().filter(|held| {
        held.path.as_path() == log
            && held.inode == meta.ino()
            && held.mtime == mtime
            && held.size == meta.len()
    }) {
        return Ok(held.hosts.clone());
    }
    let mut file = match File::open(log) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            *cache = None;
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(fail(error)),
    };
    let (start, mut hosts) = match cache.as_ref() {
        Some(held)
            if held.path.as_path() == log && held.inode == meta.ino() && meta.len() >= held.consumed =>
        {
            (held.consumed, held.hosts.clone())
        }
        _ => (0, BTreeMap::new()),
    };
    file.seek(SeekFrom::Start(start)).map_err(fail)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(fail)?;
    let complete = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |last| last + 1);
    let text = std::str::from_utf8(&bytes[..complete]).map_err(|_| {
        fail(io::Error::new(
            ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        ))
    })?;
    add_steps(&mut hosts, text);
    *cache = Some(WaitLogCache {
        path: log.to_owned(),
        inode: meta.ino(),
        mtime,
        size: meta.len(),
        consumed: start + complete as u64,
        hosts: hosts.clone(),
    });
    Ok(hosts)
}

/// The build each lane holds or queues, keyed by lane id, from the slot directory (`gate.slotDir`).
/// A held slot `<n>/` names `holder`, `pid`, `started`, `waited` and `cwd`; a queued ticket
/// `queue/<prio>-<ns>-<pid>` names its holder, cwd and creation time on lines 1 to 3. A build
/// belongs to the lane whose `/lanes/<lane>/` segment its cwd holds. A slot or ticket whose pid is
/// dead is not listed, and a held slot wins over a queued ticket. A missing file is `null`.
pub fn lane_builds(setup: &Setup, now: i64) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let dir = gate::slot_dir(&setup.global_only.settings, &setup.agent_dir)
        .map_err(|error| format!("gate.slotDir: {error:#}"))?;
    let mut builds = BTreeMap::new();
    let held = held_builds(&dir, now)?;
    let queued = queued_builds(&dir, now)?;
    for (lane, build) in held.into_iter().chain(queued) {
        builds.entry(lane).or_insert(build);
    }
    Ok(builds)
}

/// The held slots under `dir`, in slot order, each with the lane its cwd names.
fn held_builds(dir: &Path, now: i64) -> Result<Vec<(String, serde_json::Value)>, String> {
    let Some(entries) = read_dir_or_none(dir)? else {
        return Ok(Vec::new());
    };
    let mut slots: Vec<(u32, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let number = entry.file_name().to_str()?.parse::<u32>().ok()?;
            Some((number, entry.path()))
        })
        .collect();
    slots.sort();
    Ok(slots
        .into_iter()
        .filter_map(|(number, path)| {
            let pid = field(&path.join("pid"))?.parse::<i32>().ok()?;
            if !frank_proc::process_groups::process_alive(pid) {
                return None;
            }
            let cwd = field(&path.join("cwd"))?;
            let lane = lane_of(&cwd)?;
            let started = field(&path.join("started")).and_then(|text| text.parse::<i64>().ok());
            let waited = field(&path.join("waited")).and_then(|text| text.parse::<i64>().ok());
            let build = serde_json::json!({
                "state": "held",
                "holder": field(&path.join("holder")),
                "slot": number,
                "waitSecs": waited,
                "heldSecs": started.map(|started| now - started),
                "cwd": cwd,
            });
            Some((lane, build))
        })
        .collect())
}

/// The queued tickets under `dir/queue`, in ticket order, each with the lane its cwd names.
fn queued_builds(dir: &Path, now: i64) -> Result<Vec<(String, serde_json::Value)>, String> {
    let Some(entries) = read_dir_or_none(&dir.join("queue"))? else {
        return Ok(Vec::new());
    };
    let mut tickets: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    tickets.sort();
    Ok(tickets
        .into_iter()
        .filter_map(|path| {
            let pid = path
                .file_name()?
                .to_str()?
                .rsplit('-')
                .next()?
                .parse::<i32>()
                .ok()?;
            if !frank_proc::process_groups::process_alive(pid) {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            let mut lines = text.lines();
            let holder = lines.next()?.trim().to_owned();
            let cwd = lines.next()?.trim().to_owned();
            let lane = lane_of(&cwd)?;
            let created = lines
                .next()
                .and_then(|line| line.trim().parse::<i64>().ok());
            let build = serde_json::json!({
                "state": "queued",
                "holder": holder,
                "waitSecs": created.map(|created| now - created),
                "cwd": cwd,
            });
            Some((lane, build))
        })
        .collect())
}

/// The entries of `dir`, or `None` when the directory does not exist yet.
fn read_dir_or_none(dir: &Path) -> Result<Option<std::fs::ReadDir>, String> {
    match std::fs::read_dir(dir) {
        Ok(read) => Ok(Some(read)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", dir.display())),
    }
}

/// The trimmed text of one slot or ticket file, `None` when the file is missing or unreadable.
fn field(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// The lane a cwd belongs to: the `lane-N` segment of its last `/lanes/lane-N` part. The last one
/// wins because a scratch or nested checkout can sit under another lane's directory.
fn lane_of(cwd: &str) -> Option<String> {
    cwd.rmatch_indices("/lanes/").find_map(|(at, _)| {
        let lane = cwd[at + "/lanes/".len()..].split('/').next()?;
        (lane.starts_with("lane-") && lane.len() > "lane-".len()).then(|| lane.to_owned())
    })
}

/// The entries with `LOCAL` first, then the rest in name order.
fn local_first<'a>(
    entries: impl Iterator<Item = (&'a str, usize)>,
) -> impl Iterator<Item = (&'a str, usize)> {
    let mut entries: Vec<(&str, usize)> = entries.collect();
    entries.sort_by_key(|(host, _)| (*host != LOCAL, *host));
    entries.into_iter()
}

