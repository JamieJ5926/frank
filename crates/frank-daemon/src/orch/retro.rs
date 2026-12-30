//! The lane retro: the `lanes.retroScript` run for the settled lanes.
//!
//! Moved out of `orch/mod.rs` unchanged, to hold the bloat ratchet.
//! Source: moved from crates/frank-daemon/src/orch/mod.rs (lines 1631-1703 before this commit)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};

use frank_fs::path_utils::expand_path;
use frank_settings::lanes::LanesSettings;

/// The retro runs in flight, keyed by the script, ledger, lanes file and directory they run with. A key is present while
/// its worker runs; the lanes queued under it wait for the worker's next run.
type RetroKey = (PathBuf, PathBuf, PathBuf, PathBuf);

fn pending() -> &'static Mutex<HashMap<RetroKey, Vec<String>>> {
    static PENDING: OnceLock<Mutex<HashMap<RetroKey, Vec<String>>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Run `lanes.retroScript` for a settled lane, so settle never waits on it. With no run in flight the lane starts one
/// at once; a lane that settles while one is in flight joins the next run, so a burst costs one interpreter start per run.
/// The script reads the daemon's `lanes.tsv` and appends to the ledger; a failure is one stderr line.
pub(super) fn spawn_retro(
    lanes: &LanesSettings,
    ledger: &str,
    lane: &str,
    lanes_file: &Path,
    cwd: &Path,
    tree: Option<&Path>,
) {
    let paths = expand_path(ledger).and_then(|ledger| {
        Ok((
            std::path::absolute(ledger)?,
            std::path::absolute(lanes_file)?,
        ))
    });
    let (ledger, lanes_file) = match paths {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("frank-daemon: lane retro for {lane} cannot resolve its paths: {error}");
            return;
        }
    };
    let script = script_path(&lanes.retro_script, tree);
    let key = (script, ledger, lanes_file, cwd.to_owned());
    {
        let mut pending = pending().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waiting) = pending.get_mut(&key) {
            waiting.push(lane.to_owned());
            return;
        }
        pending.insert(key.clone(), vec![lane.to_owned()]);
    }
    let worker = key.clone();
    let spawned = std::thread::Builder::new()
        .name("frank-lane-retro".to_owned())
        .spawn(move || run_retros(worker));
    if let Err(error) = spawned {
        pending().lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
        eprintln!("frank-daemon: no thread for the lane retro: {error}");
    }
}

/// One worker per key: each run takes every lane queued so far, and the key leaves the map once nothing is queued.
fn run_retros(key: RetroKey) {
    loop {
        let lanes = {
            let mut pending = pending().lock().unwrap_or_else(PoisonError::into_inner);
            let lanes = pending.get_mut(&key).map(std::mem::take).unwrap_or_default();
            if lanes.is_empty() {
                pending.remove(&key);
                return;
            }
            lanes
        };
        run_retro(&key.0, &lanes, &key.2, &key.1, &key.3);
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

fn retro_command(script: &Path, lanes: &[String], lanes_file: &Path, ledger: &Path, cwd: &Path) -> Command {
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

