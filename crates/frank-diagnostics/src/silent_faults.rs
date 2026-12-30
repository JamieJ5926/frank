//! The silent-fault checks: a fault that makes a build or a machine fail with no error the operator
//! reads. `frank doctor` prints one line per check, and `frank status` counts the failing ones from
//! the same run. Each check is a pure function over the text it is given;
//! the wrappers below read `wait.log`, ssh, `ps`, the scratch dir and the daemon log, and nothing
//! else. Every threshold comes from `doctor.silentFaults` (`frank_coding::settings::silent`).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::ScopedJoinHandle;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local, TimeDelta, Utc};
use frank_loadbalance::disk::GIB;
use frank_rpc::daemon::DaemonPaths;
use frank_settings::Settings;
use frank_settings::build::BuildSettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate;
use frank_settings::remote::{Machine, MachinesSettings};
use frank_settings::silent::{DoctorSettings, SilentFaultSettings};
use frank_tool_api::dispatch::glob_matches;

use crate::ps_table::{bounded, daemon_pids, process_table, ps};

/// KiB in one GiB: `/proc/meminfo` and the `df -k` columns count kilobytes, `GIB` counts bytes.
fn kib_per_gib() -> u64 {
    GIB / 1024
}

/// One check's result. `count` is what the check counts, `worst` names its first failing case
/// (`none` when it passes). `detail` is printed after the verdict, `fix` only when `ok` is false.
pub struct SilentFault {
    pub name: &'static str,
    pub count: u64,
    pub worst: String,
    pub ok: bool,
    pub detail: String,
    pub fix: String,
}

/// Every check, in the order `frank doctor` prints them. `agent_dir` resolves the slot dir and the
/// daemon dir the way the rest of frank does.
pub fn run(settings: &Settings, agent_dir: &Path) -> Vec<SilentFault> {
    let silent = &settings.get::<DoctorSettings>().silent_faults;
    let machines = settings.get::<MachinesSettings>().list();
    let machines = machines.as_slice();
    // Read the shared masters before any check below connects through them: a connecting `ssh`
    // unlinks a dead master's socket, which would hide the fault.
    let masters = ssh_masters(machines, silent);
    std::thread::scope(|scope| {
        let remote = scope.spawn(|| remote_path(settings, agent_dir, silent));
        let ssh = scope.spawn(move || match masters {
            Ok(masters) => ssh(machines, masters, silent),
            Err(fault) => fault,
        });
        let peer = scope.spawn(|| peer_disk(machines, silent));
        let memory = scope.spawn(|| memory(settings, machines, silent));
        let defunct = scope.spawn(|| defunct(settings, agent_dir));
        let retro = scope.spawn(|| lane_retro(silent, settings, agent_dir));
        let scratch = scope.spawn(|| stale_scratch(silent, settings, agent_dir));
        [remote, ssh, peer, memory, defunct, retro, scratch]
            .map(joined)
            .into()
    })
}

/// The thread's result; its panic carries on in the caller.
fn joined<T>(thread: ScopedJoinHandle<'_, T>) -> T {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// `probe` on every machine at once, one thread each. The results are in `machines` order.
fn per_machine<T: Send>(machines: &[Machine], probe: impl Fn(&Machine) -> T + Sync) -> Vec<T> {
    std::thread::scope(|scope| {
        let probe = &probe;
        let threads: Vec<_> = machines
            .iter()
            .map(|machine| scope.spawn(move || probe(machine)))
            .collect();
        threads.into_iter().map(joined).collect()
    })
}

/// The `frank status` line: how many checks fail, and the first failing one in `run`'s order.
pub fn status_line(faults: &[SilentFault]) -> String {
    let failing: Vec<&str> = faults.iter().filter(|f| !f.ok).map(|f| f.name).collect();
    format!(
        "faults: {} worst={}",
        failing.len(),
        failing.first().unwrap_or(&"none")
    )
}

/// A check whose input could not be read. It fails: a fault the tool cannot see is not a pass.
fn unreadable(name: &'static str, detail: String, fix: &str) -> SilentFault {
    SilentFault {
        name,
        count: 1,
        worst: "unreadable".to_owned(),
        ok: false,
        detail,
        fix: fix.to_owned(),
    }
}

/// The text of `path`, or empty when it does not exist yet.
fn read_or_empty(path: &Path) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

/// The stdout of `command` on `host`, or `None` when ssh fails (unreachable, refused, timed out).
/// `ConnectTimeout` bounds the connect, `ServerAliveInterval` a peer that stops answering, and
/// `bounded` the whole call.
fn ssh_read(host: &str, timeout_secs: u64, command: &str) -> Option<String> {
    let output = bounded(
        Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o"])
            .arg(format!("ConnectTimeout={timeout_secs}"))
            .arg("-o")
            .arg(format!("ServerAliveInterval={timeout_secs}"))
            .arg(host)
            .arg(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        timeout_secs,
    )?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The exit status of `command` within `secs`, with its streams closed; `None` when it did not run,
/// timed out or was killed.
fn exit_code(command: &mut Command, secs: u64) -> Option<i32> {
    bounded(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        secs,
    )?
    .status
    .code()
}

// Remote path.

const REMOTE_FIX: &str =
    "read the reasons: grep 'why=' <gate.slotDir>/wait.log; the top reason is the one to fix";

fn remote_path(settings: &Settings, agent_dir: &Path, f: &SilentFaultSettings) -> SilentFault {
    let log = match gate::slot_dir(settings, agent_dir) {
        Ok(dir) => dir.join("wait.log"),
        Err(error) => return unreadable("remote", format!("{error:#}"), REMOTE_FIX),
    };
    let text = match read_or_empty(&log) {
        Ok(text) => text,
        Err(error) => {
            return unreadable(
                "remote",
                format!("{} did not read: {error}", log.display()),
                REMOTE_FIX,
            );
        }
    };
    let cutoff = i64::try_from(f.window_minutes)
        .ok()
        .and_then(TimeDelta::try_minutes)
        .and_then(|window| Local::now().checked_sub_signed(window));
    let Some(cutoff) = cutoff else {
        return unreadable(
            "remote",
            format!("windowMinutes {} is out of range", f.window_minutes),
            REMOTE_FIX,
        );
    };
    // Rows open with a local `%FT%T` stamp, which sorts as text.
    let cutoff = cutoff.format("%Y-%m-%dT%H:%M:%S").to_string();
    let rows: Vec<&str> = text
        .lines()
        .filter(|row| row.get(..19).is_some_and(|stamp| stamp >= cutoff.as_str()))
        .collect();
    remote_path_check(&rows, f.max_fallback_pct)
}

/// The rows in the window. A build claim is a row with a `priority=` token. A `fallback=local` row
/// is a claim that ran on this Mac. Every `why=remote-*` token counts toward its reason, and the most
/// frequent reason is the top one. The check fails when fallbacks are more than `max_fallback_pct`
/// percent of the claims.
fn remote_path_check(rows: &[&str], max_fallback_pct: u64) -> SilentFault {
    let mut claims = 0u64;
    let mut fallback = 0u64;
    let mut reasons: BTreeMap<&str, u64> = BTreeMap::new();
    for &row in rows {
        let tokens: Vec<&str> = row.split_whitespace().collect();
        claims += u64::from(tokens.iter().any(|token| token.starts_with("priority=")));
        fallback += u64::from(tokens.contains(&"fallback=local"));
        for why in tokens
            .iter()
            .filter_map(|token| token.strip_prefix("why="))
            .filter(|why| why.starts_with("remote-"))
        {
            *reasons.entry(why).or_insert(0) += 1;
        }
    }
    let (top, top_count) = reasons
        .iter()
        .max_by_key(|(_, count)| **count)
        .map_or(("none", 0), |(why, count)| (*why, *count));
    let share = if claims == 0 {
        0.0
    } else {
        fallback as f64 * 100.0 / claims as f64
    };
    SilentFault {
        name: "remote",
        count: fallback,
        worst: top.to_owned(),
        ok: fallback * 100 <= max_fallback_pct * claims,
        detail: format!("fallback={fallback} why={top} ({top_count}) mac-share={share:.1}%"),
        fix: REMOTE_FIX.to_owned(),
    }
}

// SSH.

const SSH_FIX: &str = "reopen the shared master: ssh -O exit <host>, then ssh <host> true; \
    remove the stale cm-* sockets it lists";

/// One machine's two probes: `ssh -O check` through the shared ControlPath, and a direct connection.
/// `None` is a probe that did not run or was killed.
pub struct SshProbe {
    pub name: String,
    pub shared: Option<i32>,
    pub direct: Option<i32>,
    /// The host's shared socket exists. Absent means no master is open, which is not a fault.
    pub socket: bool,
}

/// Fails for a machine whose shared master is down while its direct connection works. `stale` are
/// the `cm-*` sockets older than `doctor.silentFaults.controlPersistSecs`; they are listed, not failed.
fn ssh_check(probes: &[SshProbe], stale: &[String]) -> SilentFault {
    let code = |exit: Option<i32>| exit.map_or("-".to_owned(), |code| code.to_string());
    let failing: Vec<&SshProbe> = probes
        .iter()
        .filter(|probe| probe.socket && probe.shared != Some(0) && probe.direct == Some(0))
        .collect();
    let mut parts: Vec<String> = probes
        .iter()
        .map(|probe| {
            format!(
                "{} shared={} direct={}",
                probe.name,
                code(probe.shared),
                code(probe.direct)
            )
        })
        .collect();
    parts.push(if stale.is_empty() {
        "stale=0".to_owned()
    } else {
        format!("stale={}", stale.join(","))
    });
    SilentFault {
        name: "ssh",
        count: failing.len() as u64,
        worst: failing
            .first()
            .map_or("none".to_owned(), |probe| probe.name.clone()),
        ok: failing.is_empty(),
        detail: parts.join("; "),
        fix: SSH_FIX.to_owned(),
    }
}

/// The ControlPath `ssh -G <host>` resolves from the host's own config, expanded. `None` when ssh
/// -G fails within `timeout_secs` or prints no `controlpath` line.
/// The ControlPath `ssh -G <host>` names: `Ok(None)` when the host's config names none, `Err` when
/// `ssh -G` itself did not run, timed out or exited non-zero.
fn control_path(host: &str, timeout_secs: u64) -> Result<Option<String>, ()> {
    let output = bounded(
        Command::new("ssh")
            .args(["-G"])
            .arg(host)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        timeout_secs,
    )
    .ok_or(())?;
    if !output.status.success() {
        return Err(());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("controlpath "))
        .map(|path| path.trim().to_owned()))
}

/// The shared masters as they stood before this run connected to any machine: per machine in
/// order, whether its socket exists and the exit of `ssh -O check`; and the stale sockets.
struct SshMasters {
    sockets: Vec<(bool, Option<i32>)>,
    stale: Vec<String>,
}

/// Reads [`SshMasters`], or the `ssh` row's `unreadable` fault.
fn ssh_masters(machines: &[Machine], f: &SilentFaultSettings) -> Result<SshMasters, SilentFault> {
    let Some(home) = std::env::var_os("HOME") else {
        return Err(unreadable("ssh", "HOME is not set".to_owned(), SSH_FIX));
    };
    let ssh_dir = Path::new(&home).join(".ssh");
    let read = per_machine(machines, |machine| -> Result<(bool, Option<i32>), ()> {
        let socket = control_path(&machine.ssh, f.ssh_timeout_secs)?;
        let present = socket.is_some_and(|path| Path::new(&path).exists());
        let shared = if present {
            exit_code(
                Command::new("ssh").args(["-O", "check"]).arg(&machine.ssh),
                f.ssh_timeout_secs,
            )
        } else {
            None
        };
        Ok((present, shared))
    });
    let mut sockets = Vec::with_capacity(machines.len());
    for (machine, socket) in machines.iter().zip(read) {
        let Ok(socket) = socket else {
            return Err(unreadable(
                "ssh",
                format!("{}: ssh -G did not name a ControlPath", machine.name),
                SSH_FIX,
            ));
        };
        sockets.push(socket);
    }
    match stale_sockets(&ssh_dir, f.control_persist_secs) {
        Ok(stale) => Ok(SshMasters { sockets, stale }),
        Err(error) => Err(unreadable(
            "ssh",
            format!("{} did not read: {error}", ssh_dir.display()),
            SSH_FIX,
        )),
    }
}

fn ssh(machines: &[Machine], masters: SshMasters, f: &SilentFaultSettings) -> SilentFault {
    let timeout = format!("ConnectTimeout={}", f.ssh_timeout_secs);
    let keepalive = format!("ServerAliveInterval={}", f.ssh_timeout_secs);
    let direct = per_machine(machines, |machine| {
        exit_code(
            Command::new("ssh")
                .args([
                    "-o",
                    "ControlMaster=no",
                    "-o",
                    "ControlPath=none",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                ])
                .arg(&timeout)
                .arg("-o")
                .arg(&keepalive)
                .arg(&machine.ssh)
                .arg("true"),
            f.ssh_timeout_secs,
        )
    });
    let probes: Vec<SshProbe> = machines
        .iter()
        .zip(masters.sockets)
        .zip(direct)
        .map(|((machine, (socket, shared)), direct)| SshProbe {
            name: machine.name.clone(),
            shared,
            direct,
            socket,
        })
        .collect();
    ssh_check(&probes, &masters.stale)
}

/// The `cm-*` sockets in `ssh_dir` older than `persist_secs`. A missing directory has none.
fn stale_sockets(ssh_dir: &Path, persist_secs: u64) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(ssh_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut stale = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("cm-") {
            continue;
        }
        let age = entry
            .metadata()?
            .modified()?
            .elapsed()
            .map_err(io::Error::other)?;
        if age.as_secs() > persist_secs {
            stale.push(name);
        }
    }
    Ok(stale)
}

// Peer disk.

const PEER_FIX: &str = "free space on the peer: prune .cargo-target-frank (build.remote.targetMaxGb), \
    or give its btrfs filesystem unallocated space and metadata room";

/// The available kB on the line after `df -k /`'s header.
fn df_free_kb(text: &str) -> Option<u64> {
    text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

/// The number after `key` on `line`, read up to the first non-digit.
fn field_after(line: &str, key: &str) -> Option<u64> {
    line.split(key)
        .nth(1)?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The unallocated bytes, the data used percent and the metadata used percent from
/// `btrfs filesystem usage -b /`. `None` when the output has no `Device unallocated:` line (no
/// btrfs); a percent is `None` when its line is absent.
fn btrfs_usage(text: &str) -> Option<(u64, Option<f64>, Option<f64>)> {
    let unallocated = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Device unallocated:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let used_pct = |prefixes: &[&str]| {
        text.lines()
            .map(str::trim)
            .find(|line| {
                prefixes.iter().any(|prefix| line.starts_with(prefix)) && line.contains("Size:")
            })
            .and_then(|line| {
                let size = field_after(line, "Size:")?;
                let used = field_after(line, "Used:")?;
                (size > 0).then(|| used as f64 * 100.0 / size as f64)
            })
    };
    let data = used_pct(&["Data,", "Data+Metadata,"]);
    let metadata = used_pct(&["Metadata"]);
    Some((unallocated, data, metadata))
}

/// Each peer's reading is the output of `df -k /` then `btrfs filesystem usage -b /`, or `None` when
/// ssh did not answer. A peer fails when it is unreachable, when its metadata used percent is over
/// `max_metadata_pct`, or when its unallocated space is under `min_unallocated_gb` GiB and its data
/// or metadata used percent is over `max_metadata_pct`. A peer with no btrfs is `n/a` and does not
/// fail.
fn peer_disk_check(
    peers: &[(String, Option<String>)],
    min_unallocated_gb: u64,
    max_metadata_pct: u64,
) -> SilentFault {
    let mut parts = Vec::new();
    let mut failing = Vec::new();
    for (name, reading) in peers {
        let Some(text) = reading else {
            parts.push(format!("{name} unreachable"));
            failing.push(format!("{name} unreachable"));
            continue;
        };
        let free = df_free_kb(text).map_or("n/a".to_owned(), |kb| {
            format!("{:.1}", kb as f64 / kib_per_gib() as f64)
        });
        let Some((bytes, data, metadata)) = btrfs_usage(text) else {
            parts.push(format!("{name} free={free}GB btrfs=n/a"));
            continue;
        };
        let pct_text = |pct: Option<f64>| pct.map_or("n/a".to_owned(), |pct| format!("{pct:.1}%"));
        parts.push(format!(
            "{name} free={free}GB unallocated={:.1}GiB data={} metadata={}",
            bytes as f64 / GIB as f64,
            pct_text(data),
            pct_text(metadata)
        ));
        let over = |pct: Option<f64>| pct.is_some_and(|pct| pct > max_metadata_pct as f64);
        if bytes < min_unallocated_gb * GIB && (over(data) || over(metadata)) {
            failing.push(format!("{name} unallocated"));
        }
        if over(metadata) {
            failing.push(format!("{name} metadata"));
        }
    }
    SilentFault {
        name: "peer-disk",
        count: failing.len() as u64,
        worst: failing
            .first()
            .cloned()
            .unwrap_or_else(|| "none".to_owned()),
        ok: failing.is_empty(),
        detail: if parts.is_empty() {
            "no machines".to_owned()
        } else {
            parts.join("; ")
        },
        fix: PEER_FIX.to_owned(),
    }
}

fn peer_disk(machines: &[Machine], f: &SilentFaultSettings) -> SilentFault {
    let peers = per_machine(machines, |machine| {
        let reading = ssh_read(
            &machine.ssh,
            f.ssh_timeout_secs,
            "df -k / ; btrfs filesystem usage -b / 2>/dev/null; true",
        );
        (machine.name.clone(), reading)
    });
    peer_disk_check(&peers, f.min_unallocated_gb, f.max_metadata_pct)
}

// Memory rule.

const MEMORY_FIX: &str = "lower build.remote.memoryMaxGb, testMemoryMaxGb or memoryReserveGb until \
    max(memoryMaxGb, testMemoryMaxGb) + memoryReserveGb fits the \
    build.remote.machine's MemTotal and its MemAvailable";

/// `MemTotal` and `MemAvailable` in kB, from a `/proc/meminfo` text.
fn meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |key: &str| {
        text.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

/// The memory rule, for the one machine `build.remote.machine` names: the largest single remote claim, its cap
/// `max(memoryMaxGb, testMemoryMaxGb)` plus `memoryReserveGb` GiB, must fit under that machine's `MemTotal` and under
/// its current `MemAvailable`. Admission (tools/build-slot.sh remote_admit) starts each claim against its command's
/// measured peak and the live claims, so this is the most one claim can ask for, not a slot count. The Mac's memory is not the budget here: it
/// only bounds builds that fall back to run locally. A reading of `None` is ssh that failed,
/// which fails. A reading with no `/proc/meminfo` (darwin) is `n/a`. The target is read live at
/// each doctor run; no settings row caches its memory.
fn memory_check(
    target: &str,
    readings: &[(String, Option<String>)],
    memory_max_gb: u64,
    test_memory_max_gb: u64,
    memory_reserve_gb: u64,
) -> SilentFault {
    let need_gb = memory_max_gb.max(test_memory_max_gb) + memory_reserve_gb;
    let Some((name, reading)) = readings.iter().find(|(name, _)| name == target) else {
        return SilentFault {
            name: "memory",
            count: 1,
            worst: format!("{target} not a machine"),
            ok: false,
            detail: format!("build.remote.machine {target} has no [machines] row"),
            fix: MEMORY_FIX.to_owned(),
        };
    };
    let Some(text) = reading else {
        return SilentFault {
            name: "memory",
            count: 1,
            worst: format!("{name} unreachable"),
            ok: false,
            detail: format!("{name} unreachable over ssh"),
            fix: MEMORY_FIX.to_owned(),
        };
    };
    let Some((total, available)) = meminfo(text) else {
        return SilentFault {
            name: "memory",
            count: 0,
            worst: "none".to_owned(),
            ok: true,
            detail: format!("{name} n/a (no /proc/meminfo)"),
            fix: MEMORY_FIX.to_owned(),
        };
    };
    let need_kb = need_gb * kib_per_gib();
    let mut failing = Vec::new();
    if need_kb > total {
        failing.push(format!("{name} MemTotal"));
    }
    if need_kb > available {
        failing.push(format!("{name} MemAvailable"));
    }
    SilentFault {
        name: "memory",
        count: failing.len() as u64,
        worst: failing
            .first()
            .cloned()
            .unwrap_or_else(|| "none".to_owned()),
        ok: failing.is_empty(),
        detail: format!(
            "{name} need={need_gb}GiB MemAvailable={:.1}GiB MemTotal={:.1}GiB",
            available as f64 / kib_per_gib() as f64,
            total as f64 / kib_per_gib() as f64
        ),
        fix: MEMORY_FIX.to_owned(),
    }
}

/// The `memory` fault when `build.remote` sends no build to a machine, `None` when the check runs.
fn remote_memory_off(enabled: bool, machine: &str) -> Option<SilentFault> {
    (!enabled || machine.is_empty()).then(|| SilentFault {
        name: "memory",
        count: 0,
        worst: "none".to_owned(),
        ok: true,
        detail: "build.remote off: no remote memory check".to_owned(),
        fix: MEMORY_FIX.to_owned(),
    })
}

fn memory(settings: &Settings, machines: &[Machine], f: &SilentFaultSettings) -> SilentFault {
    let remote = &settings.get::<BuildSettings>().remote;
    if let Some(off) = remote_memory_off(remote.enabled, &remote.machine) {
        return off;
    }
    let target = machines
        .iter()
        .find(|machine| machine.name == remote.machine)
        .map(|machine| {
            (
                machine.name.clone(),
                ssh_read(
                    &machine.ssh,
                    f.ssh_timeout_secs,
                    "cat /proc/meminfo 2>/dev/null; true",
                ),
            )
        })
        .into_iter()
        .collect::<Vec<_>>();
    memory_check(
        &remote.machine,
        &target,
        u64::from(remote.memory_max_gb),
        u64::from(remote.test_memory_max_gb),
        u64::from(remote.memory_reserve_gb),
    )
}

// Defunct children.

const DEFUNCT_FIX: &str = "restart the parent named above: it has not reaped its children";

/// `(command by pid, zombie pid -> parent pid)` from one `ps -A -o pid=,ppid=,stat=,comm=` table,
/// counting only stat-`Z` children of the parents in `daemons`.
fn zombie_snapshot(table: &str, daemons: &[u32]) -> (BTreeMap<u32, String>, BTreeMap<u32, u32>) {
    let mut comm = BTreeMap::new();
    let mut zombies = BTreeMap::new();
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let (Some(Ok(pid)), Some(Ok(ppid)), Some(stat)) = (
            fields.next().map(str::parse::<u32>),
            fields.next().map(str::parse::<u32>),
            fields.next(),
        ) else {
            continue;
        };
        comm.insert(pid, fields.collect::<Vec<_>>().join(" "));
        if stat.starts_with('Z') && daemons.contains(&ppid) {
            zombies.insert(pid, ppid);
        }
    }
    (comm, zombies)
}

/// The defunct children (stat `Z`) per parent, from `ps -A -o pid=,ppid=,stat=,comm=`, counting only
/// the parents in `daemons`: this agent dir's daemon. The row reports the count and never fails: a
/// settled job's leader stays a zombie until the daemon's child reaper takes it on its quiet passes
/// (`crates/frank-daemon/src/child_reaper.rs`), and one read cannot tell that leader from a leak.
fn defunct_check(table: &str, daemons: &[u32]) -> SilentFault {
    let (comm, dead) = zombie_snapshot(table, daemons);
    let mut zombies: BTreeMap<u32, u64> = BTreeMap::new();
    for ppid in dead.values() {
        *zombies.entry(*ppid).or_insert(0) += 1;
    }
    let label = |ppid: &u32, count: &u64| {
        let name = comm.get(ppid).map_or("?", String::as_str);
        format!("pid {ppid} ({name}) x{count}")
    };
    let count: u64 = zombies.values().sum();
    let worst = zombies
        .iter()
        .max_by_key(|(_, count)| **count)
        .map_or("none".to_owned(), |(ppid, count)| label(ppid, count));
    let detail = if count == 0 {
        "0 defunct children of this agent dir's daemon".to_owned()
    } else {
        let parents: Vec<String> = zombies.iter().map(|(ppid, n)| label(ppid, n)).collect();
        format!("{count} defunct children under {}", parents.join("; "))
    };
    SilentFault {
        name: "defunct",
        count,
        worst,
        ok: true,
        detail,
        fix: DEFUNCT_FIX.to_owned(),
    }
}

/// The daemon dir, resolved from `daemon.dir` the way `lane_retro` resolves it.
fn daemon_dir(settings: &Settings, agent_dir: &Path) -> io::Result<PathBuf> {
    Ok(
        DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, agent_dir)?
            .dir()
            .to_path_buf(),
    )
}

fn defunct(settings: &Settings, agent_dir: &Path) -> SilentFault {
    let daemon = match daemon_dir(settings, agent_dir) {
        Ok(dir) => dir,
        Err(error) => {
            return unreadable(
                "defunct",
                format!("daemon dir did not resolve: {error}"),
                DEFUNCT_FIX,
            );
        }
    };
    let secs = settings.get::<DoctorSettings>().silent_faults.ssh_timeout_secs;
    let reads = std::thread::scope(|scope| {
        let table = scope.spawn(|| ps(&["-A", "-o", "pid=,ppid=,stat=,comm="], secs));
        let processes = scope.spawn(|| process_table(secs));
        (joined(table), joined(processes))
    });
    let (Some(table), Some(processes)) = reads else {
        return unreadable(
            "defunct",
            format!("ps failed or timed out after {secs} s"),
            "ps -A -o pid=,ppid=,stat=,comm=",
        );
    };
    let daemons = daemon_pids(&daemon, Some(processes.as_str()));
    defunct_check(&table, &daemons)
}

// Lane-retro warnings.

const LANE_RETRO_FIX: &str =
    "a wait.log row shape the lane-retro reader does not know: its warning is in daemon.log";

/// The `lane-retro: wait.log: unrecognised` lines in the daemon log written after `cutoff`, which
/// `window_minutes` sets back from now. Each daemon.log line opens with its UTC stamp; a line with no
/// readable stamp is not counted. Fails when there is any.
fn lane_retro_check(daemon_log: &str, cutoff: DateTime<Utc>, window_minutes: u64) -> SilentFault {
    let count = daemon_log
        .lines()
        .filter(|line| line.contains("lane-retro: wait.log: unrecognised"))
        .filter(|line| {
            line.split_whitespace()
                .next()
                .and_then(|stamp| stamp.parse::<DateTime<Utc>>().ok())
                .is_some_and(|at| at >= cutoff)
        })
        .count() as u64;
    SilentFault {
        name: "lane-retro",
        count,
        worst: if count == 0 {
            "none".to_owned()
        } else {
            "wait.log: unrecognised".to_owned()
        },
        ok: count == 0,
        detail: format!(
            "{count} lane-retro wait.log unrecognised rows in daemon.log in the last {window_minutes} min"
        ),
        fix: LANE_RETRO_FIX.to_owned(),
    }
}

fn lane_retro(f: &SilentFaultSettings, settings: &Settings, agent_dir: &Path) -> SilentFault {
    let log = match DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, agent_dir) {
        Ok(paths) => paths.dir().join("daemon.log"),
        Err(error) => {
            return unreadable(
                "lane-retro",
                format!("daemon dir did not resolve: {error}"),
                LANE_RETRO_FIX,
            );
        }
    };
    let cutoff = i64::try_from(f.window_minutes)
        .ok()
        .and_then(TimeDelta::try_minutes)
        .and_then(|window| Utc::now().checked_sub_signed(window));
    let Some(cutoff) = cutoff else {
        return unreadable(
            "lane-retro",
            format!("windowMinutes {} is out of range", f.window_minutes),
            LANE_RETRO_FIX,
        );
    };
    match read_or_empty(&log) {
        Ok(text) => lane_retro_check(&text, cutoff, f.window_minutes),
        Err(error) => unreadable(
            "lane-retro",
            format!("{} did not read: {error}", log.display()),
            LANE_RETRO_FIX,
        ),
    }
}

// Stale scratch.

/// The read-only reclaim preview for this row's directory and glob. An empty script means no fix line.
fn scratch_fix(reclaim_script: &str, scratch_dir: &str, scratch_glob: &str, stale_minutes: u64) -> String {
    if reclaim_script.is_empty() {
        return String::new();
    }
    let keep: String = STANDING_STATE
        .iter()
        .map(|name| format!(" --keep {scratch_dir}/{name}"))
        .collect();
    format!(
        "run {reclaim_script} --root {scratch_dir} --glob '{scratch_glob}' --stale-minutes {stale_minutes} --min-mb 0{keep} for a read-only preview of what can be reclaimed"
    )
}

/// One entry of the scratch dir: name, age in whole minutes, whether a process names it, whether
/// it is a directory or a git worktree/clone, and whether its one-level scan hit the scratch scan budget
/// (then it is never stale, but the row says so rather than passing silently).
pub struct Scratch {
    pub name: String,
    pub age_min: u64,
    pub live: bool,
    pub dir: bool,
    pub git: bool,
    pub timed_out: bool,
}

/// The marker a git worktree or clone carries: a file in a linked worktree, a directory in a clone.
const GIT_MARKER: &str = ".git";

/// Frank's own standing state under `/tmp`. `tools/tmp-reclaim.py` never deletes these (the owner of
/// the rule, which skips them as standing state), so the check does not count them as stale.
const STANDING_STATE: &[&str] = &[
    "frank-land",
    "frank-scratch",
    "frank-wt",
    "frank-test",
    "frank-build-slots",
    "frank-pots",
    "frank-pots-target",
];

/// Whether `name` is standing state: one of `STANDING_STATE`, or the build-slot ssh folder `frank-build-ssh-<uid>`
/// that `tools/build-slot.sh` makes under `/tmp` for its ssh mux (empty between builds).
fn is_standing(name: &str) -> bool {
    STANDING_STATE.contains(&name)
        || name
            .strip_prefix("frank-build-ssh-")
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `entry` is a stale directory candidate, not whether it belongs to Frank or can be reclaimed.
fn is_stale(entry: &Scratch, glob: &str, stale_minutes: u64) -> bool {
    entry.dir
        && glob_matches(glob, &entry.name)
        && !entry.git
        && !entry.timed_out
        && !entry.live
        && entry.age_min > stale_minutes
        && !is_standing(&entry.name)
}

/// The entries matching `glob` that are older than `stale_minutes`, named by no live process and
/// not standing (`is_standing`). Fails when there is any.
fn stale_scratch_check(
    entries: &[Scratch],
    reclaim_script: &str,
    scratch_dir: &str,
    glob: &str,
    stale_minutes: u64,
) -> SilentFault {
    let stale: Vec<&Scratch> = entries
        .iter()
        .filter(|entry| is_stale(entry, glob, stale_minutes))
        .collect();
    let unscanned: Vec<&Scratch> = entries.iter().filter(|e| e.timed_out).collect();
    let oldest = stale.iter().max_by_key(|entry| entry.age_min);
    let mut detail = match oldest {
        None => "0 stale".to_owned(),
        Some(entry) => format!("{} stale candidate(s), oldest {} ({} min); ownership and reclaimability not checked", stale.len(), entry.name, entry.age_min),
    };
    if !unscanned.is_empty() {
        detail.push_str(&format!("; {} unscanned (deadline): {}", unscanned.len(), unscanned.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", ")));
    }
    SilentFault {
        name: "scratch",
        count: stale.len() as u64,
        worst: oldest.map_or_else(|| unscanned.first().map_or("none".to_owned(), |e| e.name.clone()), |entry| entry.name.clone()),
        ok: stale.is_empty(),
        detail,
        fix: scratch_fix(reclaim_script, scratch_dir, glob, stale_minutes),
    }
}

/// Every argv word of a `ps` table, `/private/tmp/` read as `/tmp/` (both forms name one directory
/// on macOS). Built once per table, so a check per scratch entry is a set lookup, not a rescan.
fn argv_tokens(table: &str) -> BTreeSet<String> {
    table
        .split_whitespace()
        .map(|arg| arg.replace("/private/tmp/", "/tmp/"))
        .collect()
}

/// Whether an argv word names `path`: the word is `path`, or a path under it.
fn named_by(tokens: &BTreeSet<String>, path: &str) -> bool {
    let path = path.replace("/private/tmp/", "/tmp/");
    let under = format!("{path}/");
    tokens.contains(&path)
        || tokens
            .range(under.clone()..)
            .next()
            .is_some_and(|arg| arg.starts_with(&under))
}

/// `(newest mtime, has_git, timed_out)` over the whole tree at any depth (the `tmp-reclaim.py` rule);
/// at the scratch scan budget deadline the walk stops, `own` stands, and timed_out marks it never-stale; any node newer than
/// `fresh_after` ends it at once; symlinks unfollowed; `own` is the caller's so a vanished entry never ages from the epoch.
/// The git marker is seen during the walk at any depth, so an old entry with a checkout below it is
/// exempt; a fresh or timed-out entry is never stale either way.
fn newest_and_git(path: &Path, own: SystemTime, deadline: Instant, fresh_after: SystemTime) -> (SystemTime, bool, bool) {
    let (mut newest, mut seen, mut git) = (own, 0usize, false);
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        seen += 1; if seen % 64 == 0 && Instant::now() >= deadline { return (own, false, true); }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries {
            seen += 1; if seen % 64 == 0 && Instant::now() >= deadline { return (own, false, true); }
            let Ok(entry) = entry else { break };
            if entry.file_name().to_str() == Some(GIT_MARKER) { git = true; }
            let child = entry.path();
            let Ok(mtime) = std::fs::symlink_metadata(&child).and_then(|m| m.modified()) else { continue };
            if mtime > fresh_after { return (mtime, false, false); }
            newest = newest.max(mtime);
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && !child.is_symlink() { stack.push(child); }
        }
    }
    if newest > fresh_after { return (newest, false, false); }
    (newest, git, false)
}

/// The entries of `dir`, each with its age and whether a command line in `table` (`ps -A -o args=`)
/// names its path. A glob-matched directory takes its age from `newest_and_git`; any other entry from
/// its own mtime. An entry that vanished mid-scan is skipped; only a `dir` that cannot be read fails.
fn scratch_entries(dir: &Path, table: &str, glob: &str, deadline: Instant, fresh_after: SystemTime) -> io::Result<Vec<Scratch>> {
    let tokens = argv_tokens(table);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        // A directory that churns past its entries: one that vanished mid-scan is skipped, not a failed row.
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        let is_dir = kind.is_dir();
        let Ok(metadata) = entry.metadata() else { continue };
        let Ok(own) = metadata.modified() else { continue };
        // Once the shared scan deadline has passed no later glob-matched entry is walked: it is
        // named unscanned (deadline) from its own mtime alone, without spending another walk.
        let (modified, git, timed_out) = if is_dir && glob_matches(glob, &name) {
            // Standing state is excluded by `is_stale`, so walking its tree only spends the shared
            // deadline and makes unrelated entries `unscanned (deadline)`.
            if is_standing(&name) { (own, false, false) }
            else if Instant::now() >= deadline { (own, false, true) }
            else { newest_and_git(&path, own, deadline, fresh_after) }
        } else { (own, false, false) };
        // A clock skew (the mtime is in the future) is an age of 0, not a failed row.
        let age_min = modified.elapsed().map(|age| age.as_secs() / 60).unwrap_or(0);
        let live = named_by(&tokens, &path.to_string_lossy());
        out.push(Scratch {
            name,
            age_min,
            live,
            dir: is_dir,
            git,
            timed_out,
        });
    }
    Ok(out)
}

/// The scratch row reports candidates, not ownership or reclaimability. Only argv names mark an
/// entry live here: `frank status` must not enumerate every process's open files (1.8 s per call
/// here, unbounded). The reclaimer applies its own checks, including whether files are held open.
fn stale_scratch(f: &SilentFaultSettings, settings: &Settings, agent_dir: &Path) -> SilentFault {
    let daemon = match daemon_dir(settings, agent_dir) {
        Ok(dir) => dir,
        Err(error) => {
            return unreadable(
                "scratch",
                format!("daemon dir did not resolve: {error}"),
                &scratch_fix(&f.reclaim_script, &f.scratch_dir, &f.scratch_glob, f.stale_minutes),
            );
        }
    };
    if !daemon.exists() {
        return SilentFault {
            name: "scratch",
            count: 0,
            worst: "none".to_owned(),
            ok: true,
            detail: format!(
                "off: no daemon directory at {}, so no scratch sweep",
                daemon.display()
            ),
            fix: scratch_fix(&f.reclaim_script, &f.scratch_dir, &f.scratch_glob, f.stale_minutes),
        };
    }
    let Some(table) = ps(&["-A", "-o", "args="], f.ssh_timeout_secs) else {
        return unreadable(
            "scratch",
            format!("ps failed or timed out after {} s", f.ssh_timeout_secs),
            &scratch_fix(&f.reclaim_script, &f.scratch_dir, &f.scratch_glob, f.stale_minutes),
        );
    };
    let dir = Path::new(&f.scratch_dir);
    let deadline = Instant::now() + Duration::from_secs(f.scratch_scan_secs.max(1));
    let fresh_after = SystemTime::now()
        .checked_sub(Duration::from_secs(f.stale_minutes.saturating_mul(60)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    match scratch_entries(dir, &table, &f.scratch_glob, deadline, fresh_after) {
        Ok(entries) => {
            stale_scratch_check(&entries, &f.reclaim_script, &f.scratch_dir, &f.scratch_glob, f.stale_minutes)
        }
        Err(error) => unreadable(
            "scratch",
            format!("{} did not read: {error}", f.scratch_dir),
            &scratch_fix(&f.reclaim_script, &f.scratch_dir, &f.scratch_glob, f.stale_minutes),
        ),
    }
}

