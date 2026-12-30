//! The lane retro: the `lanes.retroScript` run for the settled lanes.
//!
//! A settled lane waits [`COLLECT`], so every lane that settles in the window shares one run. Each key (script,
//! ledger, lanes file and directory) has one worker. The lanes a key still owes are also kept in a sidecar beside the
//! lanes file, one lane id per line, until their run returns, so a daemon that stops mid-window reruns them on its next
//! start ([`resume_retros`]). The script skips a lane whose ledger row exists, so a rerun adds no row.
//!
//! Moved out of `orch/mod.rs` to hold the bloat ratchet.
//! Source: moved from crates/frank-daemon/src/orch/mod.rs (lines 1631-1703 before this commit)

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use frank_fs::path_utils::expand_path;
use frank_settings::lanes::LanesSettings;

/// The collect window: a settled lane waits this long before its run starts, so every lane that settles in the window
/// shares one run. A fixed window, not a setting.
const COLLECT: Duration = Duration::from_secs(60);

/// The retro runs in flight, keyed by the script, ledger, lanes file and directory they run with. A key is present while
/// its worker runs; the lanes queued under it wait for the worker's next run.
type RetroKey = (PathBuf, PathBuf, PathBuf, PathBuf);

fn pending() -> &'static Mutex<HashMap<RetroKey, Vec<String>>> {
    static PENDING: OnceLock<Mutex<HashMap<RetroKey, Vec<String>>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether a lane retro is queued or running. A key is in the map from its first enqueue until its worker finds nothing
/// queued, so this covers the collect window and an in-flight script run. The idle exit waits on it, so a queued retro
/// is not stranded by the daemon stopping.
pub(crate) fn retro_pending() -> bool {
    !pending().lock().unwrap_or_else(PoisonError::into_inner).is_empty()
}

/// Run `lanes.retroScript` for a settled lane, so settle never waits on it. The lane waits [`COLLECT`] with the other
/// lanes that settle meanwhile, and one run takes them all; a lane that settles while a run is in flight joins the next
/// one. Each queued lane is also appended to the key's sidecar, so a restart reruns it. The script reads the daemon's
/// `lanes.tsv` and appends to the ledger; a failure is one stderr line.
pub(super) fn spawn_retro(
    lanes: &LanesSettings,
    ledger: &str,
    lane: &str,
    lanes_file: &Path,
    cwd: &Path,
    tree: Option<&Path>,
) {
    let key = match retro_key(lanes, ledger, lanes_file, cwd, tree) {
        Ok(key) => key,
        Err(error) => {
            eprintln!("frank-daemon: lane retro for {lane} cannot resolve its paths: {error}");
            return;
        }
    };
    if key.0.as_os_str().is_empty() {
        return;
    }
    let file = sidecar_path(&key);
    let mut pending = pending().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(waiting) = pending.get_mut(&key) {
        if !waiting.iter().any(|queued| queued == lane) {
            waiting.push(lane.to_owned());
            append_pending(&file, lane);
        }
        return;
    }
    append_pending(&file, lane);
    pending.insert(key.clone(), vec![lane.to_owned()]);
    start_worker(&mut pending, &key);
}

/// Starts the key's worker thread. A key whose thread cannot start leaves the map, so its lanes are not held for a
/// worker that never comes.
fn start_worker(pending: &mut HashMap<RetroKey, Vec<String>>, key: &RetroKey) {
    let worker = key.clone();
    let spawned = std::thread::Builder::new()
        .name("frank-lane-retro".to_owned())
        .spawn(move || run_retros(worker));
    if let Err(error) = spawned {
        pending.remove(key);
        eprintln!("frank-daemon: no thread for the lane retro: {error}");
    }
}

/// One worker per key: it waits [`COLLECT`], then runs every lane queued by then, and loops while lanes stay queued. The
/// key leaves the map once nothing is queued. A batch leaves the sidecar when its run returns, whatever the script's exit.
fn run_retros(key: RetroKey) {
    let file = sidecar_path(&key);
    loop {
        std::thread::sleep(COLLECT);
        let lanes = {
            let mut pending = pending().lock().unwrap_or_else(PoisonError::into_inner);
            let lanes = pending
                .get_mut(&key)
                .map(std::mem::take)
                .unwrap_or_default();
            if lanes.is_empty() {
                pending.remove(&key);
                return;
            }
            lanes
        };
        run_retro(&key.0, &lanes, &key.2, &key.1, &key.3);
        let mut pending = pending().lock().unwrap_or_else(PoisonError::into_inner);
        forget_pending(&file, &lanes);
        if pending.get(&key).is_none_or(Vec::is_empty) {
            pending.remove(&key);
            return;
        }
    }
}

/// Restart recovery: queues the lanes a previous daemon left in the key's sidecar, under one worker, so a lane that
/// settled in a collect window the daemon stopped in still gets its retro row. Called once when the orch core loads.
pub(crate) fn resume_retros(
    lanes: &LanesSettings,
    ledger: &str,
    lanes_file: &Path,
    cwd: &Path,
    tree: Option<&Path>,
) {
    if !lanes.retro_auto {
        return;
    }
    let key = match retro_key(lanes, ledger, lanes_file, cwd, tree) {
        Ok(key) => key,
        Err(error) => {
            eprintln!("frank-daemon: lane retros cannot resolve their paths: {error}");
            return;
        }
    };
    if key.0.as_os_str().is_empty() {
        return;
    }
    let file = sidecar_path(&key);
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            eprintln!("frank-daemon: cannot read {}: {error}", file.display());
            return;
        }
    };
    let mut found: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if !found.iter().any(|lane| lane == line) {
            found.push(line.to_owned());
        }
    }
    if found.is_empty() {
        return;
    }
    let mut pending = pending().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(waiting) = pending.get_mut(&key) {
        for lane in found {
            if !waiting.contains(&lane) {
                waiting.push(lane);
            }
        }
        return;
    }
    pending.insert(key.clone(), found);
    start_worker(&mut pending, &key);
}

/// The key a lane's retro runs under. `spawn_retro` and `resume_retros` both resolve it here, so a restart finds the
/// sidecar its lanes were queued in.
fn retro_key(
    lanes: &LanesSettings,
    ledger: &str,
    lanes_file: &Path,
    cwd: &Path,
    tree: Option<&Path>,
) -> anyhow::Result<RetroKey> {
    let (ledger, lanes_file) = expand_path(ledger).and_then(|ledger| {
        Ok((
            std::path::absolute(ledger)?,
            std::path::absolute(lanes_file)?,
        ))
    })?;
    Ok((
        script_path(&lanes.retro_script, tree),
        ledger,
        lanes_file,
        cwd.to_owned(),
    ))
}

/// The sidecar a key's owed lanes are kept in: beside the lanes file, named for the key.
fn sidecar_path(key: &RetroKey) -> PathBuf {
    key.2
        .with_file_name(format!("retro-pending-{:016x}.txt", key_id(key)))
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A key's stable id: FNV-1a 64-bit over its four paths, with a zero byte between parts. `DefaultHasher` is not stable
/// across builds, and the sidecar's name must be.
fn key_id(key: &RetroKey) -> u64 {
    [&key.0, &key.1, &key.2, &key.3]
        .into_iter()
        .enumerate()
        .fold(FNV_OFFSET, |hash, (index, part)| {
            let hash = if index > 0 { fnv1a(hash, &[0]) } else { hash };
            fnv1a(hash, part.as_os_str().as_encoded_bytes())
        })
}

fn fnv1a(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

/// Appends `lane` to the key's sidecar. A write error is one stderr line; the lane still runs from memory.
fn append_pending(file: &Path, lane: &str) {
    let written = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut handle| writeln!(handle, "{lane}"));
    if let Err(error) = written {
        eprintln!(
            "frank-daemon: lane retro for {lane} is not kept in {}: {error}",
            file.display()
        );
    }
}

/// Drops the first sidecar line of each lane in `done`, a batch whose run has returned. A lane that settled again while
/// the run was in flight has a later line, which stays. A missing sidecar holds nothing to drop. Called under the pending
/// mutex, so appends and rewrites serialize.
fn forget_pending(file: &Path, done: &[String]) {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            eprintln!("frank-daemon: cannot read {}: {error}", file.display());
            return;
        }
    };
    let mut owed: Vec<&str> = done.iter().map(String::as_str).collect();
    let mut kept = String::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(index) = owed.iter().position(|lane| *lane == line) {
            owed.swap_remove(index);
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    let mut temp = file.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    let written = fs::write(&temp, kept).and_then(|()| fs::rename(&temp, file));
    if let Err(error) = written {
        eprintln!("frank-daemon: cannot rewrite {}: {error}", file.display());
    }
}

fn script_path(script: &str, tree: Option<&Path>) -> PathBuf {
    let path = Path::new(script);
    if script.is_empty() || path.is_absolute() {
        return path.to_path_buf();
    }
    if let Some(tree) = tree {
        let candidate = tree.join(path);
        if candidate.is_file() {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn retro_command(
    script: &Path,
    lanes: &[String],
    lanes_file: &Path,
    ledger: &Path,
    cwd: &Path,
) -> Command {
    let mut command = Command::new("python3");
    command.arg(script).arg("--settled");
    for lane in lanes {
        command.args(["--lane", lane.as_str()]);
    }
    command
        .arg("--lanes")
        .arg(lanes_file)
        .env("RETROS", ledger)
        .current_dir(cwd);
    command
}

fn run_retro(script: &Path, lanes: &[String], lanes_file: &Path, ledger: &Path, cwd: &Path) {
    if script.as_os_str().is_empty() {
        return;
    }
    let label = lanes.join(", ");
    let output = retro_command(script, lanes, lanes_file, ledger, cwd)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            for line in String::from_utf8_lossy(&output.stderr)
                .lines()
                .filter(|line| !line.trim().is_empty())
            {
                eprintln!("frank-daemon: lane retro for {label} warned: {line}");
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail = stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("printed nothing to stderr");
            eprintln!(
                "frank-daemon: lane retro for {label} failed ({}): {tail}",
                output.status
            );
        }
        Err(error) => eprintln!(
            "frank-daemon: lane retro for {label} cannot run {}: {error}",
            script.display()
        ),
    }
}
