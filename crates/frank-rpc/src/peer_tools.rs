//! The programs a daemon's own process cannot resolve in its own PATH. Minor 54 adds
//! `DaemonStatus.missing_tools` under the capability `peer_tools`, which [`PEER_TOOLS`] names:
//! the programs the daemon's own process cannot resolve in its own PATH (`python3` included only
//! when it cannot import tomllib). Serde-defaulted, so a minor-53 daemon omits it and it reads as
//! no missing tools. `DailySpend` lives here too, beside the status fields that carry it, so
//! `protocol` holds the wire without the lookup.

use serde::{Deserialize, Serialize};

/// The capability a daemon names when its status carries `missing_tools`. A placing daemon reads
/// that field after the build check and refuses a writer spawn on a peer that names one, and
/// `frank doctor` fails its `peers` row on the same field.
pub const PEER_TOOLS: &str = "peer_tools";

/// Both how long a probed list of missing tools stays fresh and how long the `python3` probe
/// child may run before it is killed.
const TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// The single entry [`crate::protocol::DaemonStatus::missing_tools`] answers while the process has
/// no finished probe, so an unfilled list is never read as empty: a placing daemon reads empty as
/// nothing missing and refuses a writer spawn on any entry. It is not a program name: a reader
/// tells it apart with [`tools_unprobed`].
pub const TOOLS_UNPROBED: &str = "tools not probed yet";

/// Whether `missing` is the answer of a daemon with no finished probe: [`TOOLS_UNPROBED`] alone.
pub fn tools_unprobed(missing: &[String]) -> bool {
    matches!(missing, [only] if only == TOOLS_UNPROBED)
}

impl crate::protocol::DaemonStatus {
    /// The programs a daemon process with this process's own environment cannot resolve: `frank`
    /// by PATH lookup or beside this daemon, `gh` and `git` by PATH lookup, and `python3` when no PATH entry holds it or spawning
    /// `python3 -c "import tomllib"` through that PATH fails. This daemon's own `PATH` is the
    /// environment every lane it spawns inherits for program lookup, so this is the list its
    /// Status reply, `frank doctor` and a placing daemon all read. `bin_dir` is the `update.binDir`
    /// the daemon's settings resolve to, the same candidate `frank_dir` tries for `frank`.
    ///
    /// No call ever probes on the caller's thread: a call returns the last list at once, or
    /// [`TOOLS_UNPROBED`] alone while no probe has finished. When nothing is cached, or the cached
    /// list is a minute old or was probed for another bin dir, the call also starts a probe on its
    /// own thread, at most one at a time, and a later call reads its result. So a slow `python3`
    /// never holds daemon start-up or the daemon's loop, and one still running after a minute is
    /// killed and reads as missing, so a hang cannot stop later probes. A status storm probes once a
    /// minute, and an on-disk tool install or a transient spawn failure is picked up by the first calls after the
    /// window.
    pub fn missing_tools(bin_dir: Option<&std::path::Path>) -> Vec<String> {
        static CACHE: std::sync::Mutex<ToolsCache> = std::sync::Mutex::new(ToolsCache {
            probed: None,
            refreshing: false,
        });
        let lock = || {
            CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut cache = lock();
        let tools = match &cache.probed {
            Some(probed) => probed.missing.clone(),
            None => vec![TOOLS_UNPROBED.to_owned()],
        };
        let fresh = cache.probed.as_ref().is_some_and(|probed| {
            probed.at.elapsed() < TTL && probed.bin_dir.as_deref() == bin_dir
        });
        if !fresh && !cache.refreshing {
            let bin_dir = bin_dir.map(std::path::Path::to_path_buf);
            // A plain thread, not the runtime's blocking pool: a hung `python3` must not hold up
            // the runtime's shutdown. The thread cannot clear the mark before it is set, because
            // this call holds the lock until then. A failed spawn leaves the mark clear.
            cache.refreshing = std::thread::Builder::new()
                .name("missing-tools".to_owned())
                .spawn(move || {
                    let probed = Self::probe_tools(bin_dir);
                    let mut cache = lock();
                    cache.probed = Some(probed);
                    cache.refreshing = false;
                })
                .is_ok();
        }
        tools
    }

    fn probe_tools(bin_dir: Option<std::path::PathBuf>) -> ProbedTools {
        let missing = Self::probe_missing_tools(bin_dir.as_deref());
        ProbedTools {
            at: std::time::Instant::now(),
            bin_dir,
            missing,
        }
    }

    fn probe_missing_tools(bin_dir: Option<&std::path::Path>) -> Vec<String> {
        let mut missing = Vec::new();
        let dirs: Vec<std::path::PathBuf> = match std::env::var_os("PATH") {
            Some(path) => std::env::split_paths(&path).collect(),
            None => Vec::new(),
        };
        for program in ["gh", "git"] {
            if !executable_on_path(&dirs, program) {
                missing.push(program.to_owned());
            }
        }
        if !frank_resolvable(&dirs, bin_dir) {
            missing.push("frank".to_owned());
        }
        if !python3_imports_tomllib(&dirs) {
            missing.push("python3".to_owned());
        }
        missing.sort();
        missing.dedup();
        missing
    }
}

/// What `missing_tools` holds between calls.
struct ToolsCache {
    probed: Option<ProbedTools>,
    /// A refresh thread is probing.
    refreshing: bool,
}

/// One finished probe: when it ended, the bin dir it looked in and what it did not find.
struct ProbedTools {
    at: std::time::Instant,
    bin_dir: Option<std::path::PathBuf>,
    missing: Vec<String>,
}

/// The install root under a bin dir, and the link and generations dir under it: the layout
/// `frank_dir` in the daemon mirrors when it looks for `frank` beside its own exe.
const INSTALL_ROOT: &str = ".frank-install";
const CURRENT_LINK: &str = "current";
const GENERATIONS_DIR: &str = "generations";

/// Whether `path` names an executable file: a file, and on Unix with an executable bit.
fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Whether `program` names an executable file in one of `dirs`, the way `which` finds it.
fn executable_on_path(dirs: &[std::path::PathBuf], program: &str) -> bool {
    dirs.iter()
        .any(|dir| is_executable_file(&dir.join(program)))
}

/// `<dir>/.frank-install/current`: the installed generation `dir`'s current link names.
fn install_current(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(INSTALL_ROOT).join(CURRENT_LINK)
}

/// The bin dir a candidate under the install root belongs to: `candidate` itself under
/// `<bin>/.frank-install/generations/<id>`, or `<bin>/.frank-install/current`, strips back to
/// `<bin>`. Anything else has no derived bin dir.
fn bin_dir_of(candidate: &std::path::Path) -> Option<std::path::PathBuf> {
    let name = candidate.file_name()?;
    let install = candidate.parent()?;
    if name == CURRENT_LINK && install.file_name().is_some_and(|n| n == INSTALL_ROOT) {
        return install.parent().map(std::path::Path::to_path_buf);
    }
    if install.file_name().is_some_and(|n| n == GENERATIONS_DIR) {
        let root = install.parent()?;
        if root.file_name().is_some_and(|n| n == INSTALL_ROOT) {
            return root.parent().map(std::path::Path::to_path_buf);
        }
    }
    None
}

/// The dirs holding a `frank` beside an exe in `seed`: `seed` itself, its
/// `.frank-install/current`, and, when `seed` sits in a generation or behind the `current`
/// link, the bin dir it derives from and that bin dir's `.frank-install/current`. The last
/// pair is what makes a generation-dir daemon resolvable when its `frank` sits only in
/// `<bin>/.frank-install/current`.
fn frank_candidates(seed: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut candidates = vec![seed.to_path_buf(), install_current(seed)];
    if let Some(bin_dir) = bin_dir_of(seed) {
        candidates.push(install_current(&bin_dir));
        candidates.push(bin_dir);
    }
    candidates
}

/// Whether `frank` is resolvable: an executable on `dirs`, or an executable `frank` in a
/// candidate beside this daemon's own exe, mirroring the daemon's `frank_dir` candidates:
/// the exe parent, its canonical form when distinct, each one's `.frank-install/current`,
/// and the bin dir a generation or `current` candidate derives from (with its own
/// `.frank-install/current`). The `update.binDir` the caller passes as `bin_dir` is tried
/// last, with its own `.frank-install/current`, as `frank_dir` tries it.
fn frank_resolvable(dirs: &[std::path::PathBuf], bin_dir: Option<&std::path::Path>) -> bool {
    if executable_on_path(dirs, "frank") {
        return true;
    }
    if let Some(bin) = bin_dir
        && [bin.to_path_buf(), install_current(bin)]
            .iter()
            .any(|candidate| is_executable_file(&candidate.join("frank")))
    {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let mut seeds = vec![dir.to_path_buf()];
    if let Ok(canonical) = std::fs::canonicalize(dir)
        && canonical != dir
    {
        seeds.push(canonical);
    }
    seeds
        .iter()
        .flat_map(|seed| frank_candidates(seed))
        .any(|candidate| is_executable_file(&candidate.join("frank")))
}

/// Whether the `python3` on `dirs` imports tomllib: the executable exists on that PATH and
/// `python3 -c "import tomllib"` spawned through it exits 0 within [`TTL`]. A child still running
/// then is killed and reaped.
fn python3_imports_tomllib(dirs: &[std::path::PathBuf]) -> bool {
    if !executable_on_path(dirs, "python3") {
        return false;
    }
    let Ok(mut child) = std::process::Command::new("python3")
        .args(["-c", "import tomllib"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + TTL;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) | Err(_) => break,
        }
    }
    // Both results are dropped: the child may have exited since the last look, and the answer is
    // false either way.
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// The day's spend the daemon reports, with the ceilings it was measured against. A cap of 0 is
/// not set: `cap_usd` is 0 when only a token ceiling is configured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailySpend {
    /// Dollars spent today.
    pub spent_usd: f64,
    /// The `lanes.dailyMaxUsd` ceiling; 0 when it is off.
    pub cap_usd: f64,
    /// Tokens spent today.
    pub spent_tokens: u64,
    /// The `lanes.dailyMaxTokens` ceiling; 0 when it is off.
    pub token_cap: u64,
    /// The percent of `cap_usd` that `spent_usd` is; 0 when `cap_usd` is 0.
    pub usd_percent: u64,
    /// The percent of `token_cap` that `spent_tokens` is; 0 when `token_cap` is 0.
    pub token_percent: u64,
    /// False when metrics are off: the day's spend cannot be measured.
    pub metrics_enabled: bool,
}
