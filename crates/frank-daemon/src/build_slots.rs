//! The build-slot directory's records, read by the daemon: the tickets waiting in `queue/`, the
//! slots a live process holds, and the lane a working directory belongs to.
//!
//! The writer is `tools/build-slot.sh`. A ticket is `queue/{prio}-{stamp}-{pid}` whose line 1 is the
//! holder and line 2 the cwd. A slot is the numbered dir `{n}/` with `pid`, `holder`, `cwd`, `step`,
//! `cmd` and `remote` files, live while its `.local-slots/slot-{n}` link targets `{pid}:{epoch}`.

use std::borrow::Cow;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use frank_loadbalance::slots;
use frank_panel_wire::BuildStep;

/// The build-slot directory's own live-record folder, one `slot-N` link per claim
/// (`tools/build-slot.sh`'s `.local-slots`).
pub const SLOT_RECORDS: &str = ".local-slots";

/// A build waiting in `tools/build-slot.sh`'s queue.
#[derive(Debug, Clone)]
pub struct Ticket {
    /// The ticket's file name, `{prio}-{stamp}-{pid}`.
    pub name: String,
    /// The holder the ticket names on line 1.
    pub holder: String,
    /// The working directory the ticket names on line 2, when it names one.
    pub cwd: Option<String>,
    /// When the ticket was taken, in epoch milliseconds.
    pub since_ms: u64,
    /// When the build was asked for a slot, from the ticket's `asked=` line (epoch seconds), in epoch milliseconds.
    pub asked_ms: Option<u64>,
    /// Plain words why the ticket waits, from its `reason=` line.
    pub reason: Option<String>,
    /// The command the build waits to run, from its `cmd=` line, read as [`Hold::cmd`] is.
    pub cmd: Option<String>,
    /// No execute bit: a claim that holds the execute bit is not counted by [`ahead`].
    pub runnable: bool,
}

/// A build slot a live process holds.
#[derive(Debug, Clone)]
pub struct Hold {
    pub holder: String,
    /// The working directory the claim wrote, when it wrote one.
    pub cwd: Option<String>,
    /// The command class the claim wrote to its `step` file; `Other` when the file is missing.
    pub step: BuildStep,
    /// The first two words of the command, from the claim's `cmd` file, which joins them by `_`: a
    /// `cargo_` record reads as its two words (`cargo check`), every other record stays as written.
    pub cmd: Option<String>,
    /// The build.remote machine the claim runs on, when it runs remote.
    pub remote: Option<String>,
    /// The claim is routed to a remote machine and has no build slot there yet: its `remote-wait`
    /// file exists. True while it waits; false once the remote runner has its slot and for a local run.
    pub waiting: bool,
    /// When the claim took its slot, in epoch milliseconds.
    pub since_ms: u64,
    /// When the build was asked for a slot, from the claim's `asked` file (epoch seconds), in epoch milliseconds.
    pub asked_ms: Option<u64>,
    /// Plain words why the claim waits, from its `reason` file; the file exists only while it waits.
    pub reason: Option<String>,
    /// The claim is a gate coordinator (class coord): its `coord` file exists. Its command runs on this machine.
    pub coord: bool,
    /// The machine a coordinator's compile runs on, the name in its `compiling/` folder; `None` while none runs.
    pub compiling_on: Option<String>,
}

/// A command record as words: `cargo_check` reads `cargo check`, every other record stays as written.
fn command_words(record: String) -> String {
    match record.strip_prefix("cargo_") {
        Some(sub) => format!("cargo {sub}"),
        None => record,
    }
}

/// The waiting builds in `dir`, oldest first. A ticket whose pid is gone, or whose name does not
/// parse, is skipped. A missing directory holds no tickets.
pub fn live_tickets(dir: &Path) -> Vec<Ticket> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = read
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            // A ticket from a build-slot.sh before the priority prefix is `{stamp}-{pid}`, which ranks as priority 1.
            // A BUILD_PRIORITY=skip ticket is `0-0skip-{stamp}-{pid}`.
            let parts: Vec<&str> = name.split('-').collect();
            let (stamp, pid) = match parts.as_slice() {
                ["0", "0skip", stamp, pid] | [_, stamp, pid] | [stamp, pid] => (*stamp, *pid),
                _ => return None,
            };
            let stamp: u64 = stamp.parse().ok()?;
            let pid: i32 = pid.parse().ok()?;
            if !frank_proc::process_groups::process_alive(pid) {
                return None;
            }
            let text = fs::read_to_string(&path).ok()?;
            let mut lines = text.lines();
            let holder = lines.next().unwrap_or_default().trim().to_owned();
            let cwd = non_empty(lines.next().unwrap_or_default());
            let mut asked_ms = None;
            let mut reason = None;
            let mut cmd = None;
            for line in lines {
                if let Some(secs) = line.strip_prefix("asked=") {
                    asked_ms = secs.trim().parse::<u64>().ok().map(|secs| secs.saturating_mul(1000));
                } else if let Some(words) = line.strip_prefix("reason=") {
                    reason = non_empty(words);
                } else if let Some(record) = line.strip_prefix("cmd=") {
                    cmd = non_empty(record).map(command_words);
                }
            }
            let runnable = fs::metadata(&path).ok()?.permissions().mode() & 0o111 == 0;
            Some(Ticket {
                name,
                holder,
                cwd,
                since_ms: stamp_ms(stamp),
                asked_ms,
                reason,
                cmd,
                runnable,
            })
        })
        .collect()
}

/// How many runnable tickets sort before `own` in the queue. A ticket's key is its name when the
/// name starts with `0-` or `1-`, else `1-` followed by the name; keys compare as strings.
/// A `0-0skip-` ticket is never counted, as in the script's `queue_rank`.
pub fn ahead(tickets: &[Ticket], own: &str) -> u32 {
    let own = queue_key(own);
    let count = tickets
        .iter()
        .filter(|ticket| {
            ticket.runnable
                && !ticket.name.starts_with("0-0skip-")
                && queue_key(&ticket.name) < own
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

pub fn queue_key(name: &str) -> Cow<'_, str> {
    if name.starts_with("0-") || name.starts_with("1-") {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("1-{name}"))
    }
}

/// The build slots in `dir` a live process holds, by slot number. The claims are those
/// [`slots::live_slots`] reads whose `.local-slots/slot-{n}` link names the claim's start as
/// `{pid}:{epoch}`. A claim between its mkdir and its link has no link yet and is not listed.
/// A missing directory holds none.
pub fn live_holds(dir: &Path) -> Vec<Hold> {
    let records = dir.join(SLOT_RECORDS);
    slots::live_slots(dir, &frank_proc::process_groups::process_alive)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|used| {
            let path = dir.join(used.slot.to_string());
            let since_ms = fs::read_link(records.join(format!("slot-{}", used.slot)))
                .ok()
                .and_then(|target| {
                    let target = target.to_string_lossy();
                    let (owner, epoch) = target.rsplit_once(':')?;
                    (owner.parse::<i32>().ok()? == used.pid).then_some(epoch.parse::<u64>().ok()?)
                })?
                .saturating_mul(1000);
            let cwd = fs::read_to_string(path.join("cwd"))
                .ok()
                .and_then(|cwd| non_empty(&cwd));
            let waiting = path.join("remote-wait").exists();
            let asked_ms = fs::read_to_string(path.join("asked"))
                .ok()
                .and_then(|secs| secs.trim().parse::<u64>().ok())
                .map(|secs| secs.saturating_mul(1000));
            let reason = fs::read_to_string(path.join("reason"))
                .ok()
                .and_then(|words| non_empty(&words));
            let coord = path.join("coord").exists();
            let compiling_on = compiling_on(&path.join("compiling"));
            let cmd = fs::read_to_string(path.join("cmd"))
                .ok()
                .and_then(|cmd| non_empty(&cmd))
                .map(command_words);
            let step = match fs::read_to_string(path.join("step"))
                .unwrap_or_default()
                .trim()
            {
                "build" => BuildStep::Build,
                "check" => BuildStep::Check,
                "clippy" => BuildStep::Clippy,
                "test" => BuildStep::Test,
                _ => BuildStep::Other,
            };
            Some(Hold {
                holder: used.holder,
                cwd,
                step,
                cmd,
                remote: used.host,
                waiting,
                since_ms,
                asked_ms,
                reason,
                coord,
                compiling_on,
            })
        })
        .collect()
}

/// The machine a gate coordinator's nested claim compiles on: the first non-empty file in its `compiling/`
/// folder, which holds that machine's name. `None` when the folder is missing or empty.
fn compiling_on(dir: &Path) -> Option<String> {
    let mut files: Vec<_> = fs::read_dir(dir).ok()?.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
    files.sort();
    files.iter().find_map(|file| non_empty(&fs::read_to_string(file).ok()?))
}

/// The lane a working directory belongs to: the `lane-N` after its last `/lanes/` part (`/x/lanes/lane-example/wt`
/// is `lane-example`), the rule `frank-lane-commands::where_runs::lane_of` reads too, so a scratch or nested checkout under another
/// lane's directory counts for the innermost lane. `None` when no such part names a lane.
pub fn lane_of(cwd: &str) -> Option<&str> {
    cwd.rmatch_indices("/lanes/").find_map(|(at, matched)| {
        let lane = cwd[at + matched.len()..].split('/').next()?;
        (lane.starts_with("lane-") && lane.len() > "lane-".len()).then_some(lane)
    })
}

/// A ticket stamp in epoch milliseconds: `date +%s%N` nanoseconds above 1e15, milliseconds above
/// 1e12, else seconds.
pub fn stamp_ms(stamp: u64) -> u64 {
    if stamp > 1_000_000_000_000_000 {
        stamp / 1_000_000
    } else if stamp > 1_000_000_000_000 {
        stamp
    } else {
        stamp * 1000
    }
}

/// The trimmed text, or `None` when nothing is left of it.
pub fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

// Source: crates/frank-daemon/src/build_slots.rs at cd5a1377ec8
