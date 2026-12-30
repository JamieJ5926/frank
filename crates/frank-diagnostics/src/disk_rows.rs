//! The disk-bound rows `frank doctor` prints: one row per place with its size and GiB bound, failing
//! when the size is over the bound. Doctor only reads: the walk never deletes, and never follows a
//! symlinked directory. A lanes root the system refuses to list gets its own `unreadable` row.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use frank_archive::session_archive::lanes_tsv::lanes_tsv_records_in;
use frank_rpc::daemon::DaemonPaths;
use frank_runtime::runtime::setup::Setup;
use frank_settings::build::BuildSettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::silent::DoctorSettings;

use crate::doctor::Check;

const GIB: u64 = 1024 * 1024 * 1024;
/// Cap on entries one walk visits, so a huge tree cannot make doctor run unbounded. A capped walk
/// reports `unscanned (entry cap)`.
const ENTRY_CAP: usize = 200_000;

struct Measured {
    bytes: u64,
    capped: bool,
}

/// How deep under `<lane>/tmp` and `<lane>/scratch*` a cargo target is looked for: the depth
/// `tools/lane-reclaim.py` `scratch_outputs` walks.
const TARGET_DEPTH: usize = 4;

/// Sum `fs::metadata().len()` over the files under `roots`, iteratively and without following
/// symlinked dirs. A missing root counts 0; a hard-linked file counts once.
fn measure(roots: &[PathBuf]) -> Measured {
    measure_once(roots, &mut HashSet::new())
}

/// [`measure`] with the `(device, inode)` of every hard-linked file already counted, so several
/// walks count it once between them.
fn measure_once(roots: &[PathBuf], linked: &mut HashSet<(u64, u64)>) -> Measured {
    let mut bytes = 0u64;
    let mut seen = 0usize;
    let mut capped = false;
    let mut stack: Vec<PathBuf> = roots.to_vec();
    while let Some(path) = stack.pop() {
        if seen >= ENTRY_CAP {
            capped = true;
            break;
        }
        seen += 1;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            // A symlinked dir is never entered; a symlink itself has no file bytes to count.
            continue;
        }
        if kind.is_dir() {
            let Ok(entries) = fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                if seen + stack.len() >= ENTRY_CAP {
                    capped = true;
                    break;
                }
                stack.push(entry.path());
            }
            if capped {
                break;
            }
        } else {
            bytes = bytes.saturating_add(file_bytes(&meta, linked));
        }
    }
    Measured { bytes, capped }
}

fn file_bytes(meta: &fs::Metadata, linked: &mut HashSet<(u64, u64)>) -> u64 {
    if meta.nlink() == 1 || linked.insert((meta.dev(), meta.ino())) {
        meta.len()
    } else {
        0
    }
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / GIB as f64
}

/// One bound row: `{detail} {size:.1} GiB / bound {bound} GiB`. Fails when the measured bytes are
/// over the bound; an entry-capped walk passes unless the counted bytes are already over it. A
/// new `doctor.*` bound of 0 fails on any byte; a pre-existing bound (`lanes.laneTargetMaxGb`,
/// `metrics.maxDbBytes`) keeps its enforcer's 0-off meaning.
fn bound_row(
    name: &'static str,
    detail: String,
    measured: Measured,
    bound_gib: u64,
    zero_fails: bool,
    fix: String,
) -> Check {
    bound_row_bytes(name, detail, measured, bound_gib.saturating_mul(GIB), zero_fails, fix)
}

fn bound_row_bytes(
    name: &'static str,
    detail: String,
    measured: Measured,
    bound_bytes: u64,
    zero_fails: bool,
    fix: String,
) -> Check {
    let mut text = format!(
        "{detail} {:.1} GiB / bound {:.1} GiB",
        gib(measured.bytes),
        gib(bound_bytes)
    );
    if measured.capped {
        text.push_str(" unscanned (entry cap)");
    }
    let unbounded = bound_bytes == 0 && !zero_fails;
    if measured.capped && unbounded {
        Check::pass(name, text)
    } else if measured.capped {
        // An incomplete measurement cannot prove the place is within its bound.
        Check::fail(name, text, format!("{fix}; walk hit the entry cap, raise filesystem headroom or trim the place"))
    } else if !unbounded && measured.bytes > bound_bytes {
        Check::fail(name, text, fix)
    } else {
        Check::pass(name, text)
    }
}

fn lanes_root(setup: &Setup) -> PathBuf {
    let lanes = setup.global_only.settings.get::<LanesSettings>();
    if lanes.workspace_dir.is_empty() {
        setup.agent_dir.join("lanes")
    } else {
        setup.agent_dir.join(&lanes.workspace_dir)
    }
}

/// The real child directories of `dir`; a symlink to one is not listed.
fn child_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.symlink_metadata().is_ok_and(|meta| meta.file_type().is_dir()))
        .collect()
}

/// A cargo target dir: it carries `CACHEDIR.TAG` or `.rustc_info.json`, and holds a profile dir
/// (one with `.fingerprint` or `.cargo-lock`), directly or under a target-triple dir. The tag alone
/// is not enough, other tools write it too.
pub(crate) fn is_cargo_target(dir: &Path) -> bool {
    let marked = ["CACHEDIR.TAG", ".rustc_info.json"]
        .iter()
        .any(|marker| dir.join(marker).symlink_metadata().is_ok_and(|meta| meta.is_file()));
    let is_profile = |path: &PathBuf| path.join(".fingerprint").is_dir() || path.join(".cargo-lock").is_file();
    marked
        && child_dirs(dir)
            .iter()
            .any(|child| is_profile(child) || child_dirs(child).iter().any(is_profile))
}

/// A lane's build output, the targets the daemon's `sweep_lane_targets` looks at:
/// `<lane>/wt/target`, each cargo target directly in `<lane>`, and every one in `<lane>/tmp` and
/// `<lane>/scratch*`, down to [`TARGET_DEPTH`]. A git checkout is not itself a target outside `wt`.
/// No listed dir lies inside another.
fn lane_target_roots(lane: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let own_target = |dir: &Path| dir.join(".git").symlink_metadata().is_err() && is_cargo_target(dir);
    // A symlinked `wt` is not this lane's tree (retire.rs skips it the same way); counting
    // through it could charge another checkout's target dir to this lane.
    let wt = lane.join("wt");
    let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.file_type().is_dir());
    let target = wt.join("target");
    if is_dir(&wt) && is_dir(&target) && is_cargo_target(&target) {
        roots.push(target);
    }
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    for dir in child_dirs(lane) {
        let name = dir.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if name == "tmp" || name.starts_with("scratch") {
            stack.push((dir, 0));
        } else if name != "wt" && own_target(&dir) {
            roots.push(dir);
        }
    }
    while let Some((dir, depth)) = stack.pop() {
        if own_target(&dir) {
            roots.push(dir);
        } else if depth < TARGET_DEPTH {
            stack.extend(child_dirs(&dir).into_iter().map(|child| (child, depth + 1)));
        }
    }
    roots
}

/// The `lane-targets` row: the build output of every lane under the lanes root, each lane walked
/// under its own entry cap. The bound holds the total; the settled and running shares are printed
/// because only settled lanes can be cleaned.
fn lane_targets_row(root: &Path, running: &HashSet<String>, bound_gib: u64) -> Check {
    let mut settled = 0u64;
    let mut live = 0u64;
    let mut capped = false;
    let mut linked = HashSet::new();
    for lane in child_dirs(root) {
        let measured = measure_once(&lane_target_roots(&lane), &mut linked);
        let is_running = lane.file_name().and_then(|name| name.to_str()).is_some_and(|id| running.contains(id));
        let share = if is_running { &mut live } else { &mut settled };
        *share = share.saturating_add(measured.bytes);
        capped |= measured.capped;
    }
    bound_row(
        "lane-targets",
        format!(
            "{} build output (settled {:.1} GiB, running {:.1} GiB)",
            root.display(),
            gib(settled),
            gib(live)
        ),
        Measured { bytes: settled.saturating_add(live), capped },
        bound_gib,
        false,
        "Remove settled lanes' build output or raise lanes.laneTargetMaxGb. Running lanes stay, as do revivable lanes' other tmp files and nested targets' .fingerprint and doc.".to_string(),
    )
}

/// The dir names in use by lanes whose last record says `running`: each lane's own id, and the lane
/// its `frank/lane/<id>` branch names, since a revived lane runs in its origin's dir.
fn running_lanes(setup: &Setup) -> HashSet<String> {
    let mut running = HashMap::new();
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let daemon_dir = DaemonPaths::resolve(daemon.lane_daemon_dir(), &setup.agent_dir)
        .map_or_else(|_| setup.agent_dir.join("daemon"), |paths| paths.dir().to_path_buf());
    // Only id, state and branch are read, so skip the transcript path resolution; since 0 keeps
    // every row.
    for record in lanes_tsv_records_in(&daemon_dir, 0) {
        if record.state.as_deref() == Some("running") {
            running.insert(record.id, record.branch);
        } else {
            running.remove(&record.id);
        }
    }
    let mut dirs = HashSet::new();
    for (id, branch) in running {
        if let Some(owner) = branch.as_deref().and_then(|b| b.strip_prefix("frank/lane/")) {
            dirs.insert(owner.to_owned());
        }
        dirs.insert(id);
    }
    dirs
}

/// The `lane-tmp` row: `<lane>/tmp` of every lane under the lanes root, each walked under its own
/// entry cap. Only lanes that are not running (a folder with no record included) are held to
/// `doctor.lane_tmp_max_gb`; the running lanes' total and largest lane are information only.
fn lane_tmp_row(running: &HashSet<String>, root: &Path, bound_gib: u64) -> Check {
    let mut settled = Measured { bytes: 0, capped: false };
    let mut live = Measured { bytes: 0, capped: false };
    let mut largest: Option<(u64, OsString)> = None;
    for lane in child_dirs(root) {
        let measured = measure(std::slice::from_ref(&lane.join("tmp")));
        let name = lane.file_name().unwrap_or_default();
        let is_running = name.to_str().is_some_and(|id| running.contains(id));
        if is_running && measured.bytes > largest.as_ref().map_or(0, |(bytes, _)| *bytes) {
            largest = Some((measured.bytes, name.to_owned()));
        }
        let total = if is_running { &mut live } else { &mut settled };
        total.bytes = total.bytes.saturating_add(measured.bytes);
        total.capped |= measured.capped;
    }
    let mut info = format!("running lanes {:.1} GiB", gib(live.bytes));
    if live.capped {
        info.push_str(" (entry cap)");
    }
    if let Some((bytes, name)) = largest {
        info.push_str(&format!(", largest {} {:.1} GiB", name.to_string_lossy(), gib(bytes)));
    }
    bound_row(
        "lane-tmp",
        format!("{} */tmp ({info}; not bounded) settled", root.display()),
        settled,
        bound_gib,
        true,
        "daemon settle retire removes lane tmp".to_string(),
    )
}

/// Directories whose `tmp.*`-named entries are measured: $TMPDIR (env TMPDIR, else
/// `std::env::temp_dir()`), and /private/tmp when that is a different directory.
fn tmp_roots() -> Vec<PathBuf> {
    let primary = std::env::var_os("TMPDIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let private = Path::new("/").join("private").join("tmp");
    // /tmp and /private/tmp are the same directory on macOS; compare canonical forms so the same
    // tmp.* entries are not counted twice.
    let same_dir = fs::canonicalize(&primary).ok() == fs::canonicalize(&private).ok()
        && fs::canonicalize(&primary).is_ok();
    if primary == private || same_dir {
        vec![primary]
    } else {
        vec![primary, private]
    }
}

struct TmpWalk {
    stack: Vec<PathBuf>,
    remaining: usize,
    capped: bool,
    read_error: Option<String>,
}

impl TmpWalk {
    fn admit(&mut self, dir: &Path, include: impl Fn(&fs::DirEntry) -> bool) {
        let children = match fs::read_dir(dir) {
            Ok(children) => children,
            Err(error) => {
                self.record_read_error(dir, error);
                return;
            }
        };
        for child in children {
            match child {
                Ok(entry) if include(&entry) => {
                    if self.remaining == 0 {
                        self.capped = true;
                        break;
                    }
                    // Charge admission once, even after the path leaves the stack.
                    self.remaining -= 1;
                    self.stack.push(entry.path());
                }
                Ok(_) => {}
                Err(error) => self.record_read_error(dir, error),
            }
        }
    }

    fn record_read_error(&mut self, path: &Path, error: std::io::Error) {
        if error.kind() != ErrorKind::NotFound && self.read_error.is_none() {
            self.read_error = Some(format!("{}: {error}", path.display()));
        }
    }
}

/// Measure only the direct `tmp.*` entries under each root and their descendants. When admission
/// hits the cap, keep measuring the queued paths until they are exhausted or the bound is proven exceeded.
fn tmp_roots_row(roots: &[PathBuf], bound_gib: u64) -> Check {
    let mut walk = TmpWalk { stack: Vec::new(), remaining: ENTRY_CAP, capped: false, read_error: None };
    for root in roots {
        walk.admit(root, |entry| entry.file_name().to_string_lossy().starts_with("tmp."));
    }
    let bound_bytes = bound_gib.saturating_mul(GIB);
    let mut linked = HashSet::new();
    let mut bytes = 0u64;
    while let Some(path) = walk.stack.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                walk.record_read_error(&path, error);
                continue;
            }
        };
        let kind = meta.file_type();
        if kind.is_dir() {
            walk.admit(&path, |_| true);
        } else if !kind.is_symlink() {
            bytes = bytes.saturating_add(file_bytes(&meta, &mut linked));
            if bytes > bound_bytes {
                break;
            }
        }
    }

    let partial = walk.capped || walk.read_error.is_some() || !walk.stack.is_empty();
    let qualifier = if partial { "at least " } else { "" };
    let mut text = format!("tmp.* entries {qualifier}{:.1} GiB / bound {:.1} GiB", gib(bytes), gib(bound_bytes));
    if walk.capped {
        text.push_str(" unscanned (entry cap)");
    }
    if let Some(error) = walk.read_error {
        text.push_str(&format!(" unscanned (filesystem read: {error})"));
    }
    if bytes > bound_bytes {
        Check::fail(
            "tmp-roots",
            text,
            "the tmp reclaim script and the scratch script's tmp sweep reclaim tmp leftovers",
        )
    } else if partial {
        Check::fail("tmp-roots", text, "walk incomplete; could not verify the tmp.* entries are within the bound")
    } else {
        Check::pass("tmp-roots", text)
    }
}

/// The metrics sqlite file plus its `-wal`/`-shm` sidecars, via the one resolver `frank-archive`
/// uses (`Setup::index_location().path()`), so a configured `metrics.dbPath` is measured where it
/// is read.
fn metrics_db_path(setup: &Setup) -> PathBuf {
    setup
        .index_location()
        .path()
        .unwrap_or_else(|_| setup.agent_dir.join("metrics.sqlite"))
}

fn suffixed(path: &Path, suffix: &str) -> OsString {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name
}

fn sqlite_sidecars(path: &Path) -> Vec<PathBuf> {
    [path.to_path_buf(), PathBuf::from(suffixed(path, "-wal")), PathBuf::from(suffixed(path, "-shm"))].to_vec()
}

/// An `unreadable` row when the system refuses to list the lanes root, naming the process refused:
/// the one running doctor. Only folders Frank already uses are opened, so doctor never raises a
/// permission prompt for a person's own folders. A missing root has no row. The row passes: Frank
/// cannot grant the approval, so it does not change doctor's exit status.
fn unreadable_row(lanes_root: &Path) -> Option<Check> {
    let error = fs::read_dir(lanes_root).err()?;
    if error.kind() != ErrorKind::PermissionDenied {
        return None;
    }
    let process = std::env::current_exe()
        .map_or_else(|_| "this process".to_string(), |exe| exe.display().to_string());
    let approval = if cfg!(target_os = "macos") {
        "; approve it in System Settings, Privacy & Security, Full Disk Access"
    } else {
        ""
    };
    Some(Check::pass(
        "unreadable",
        format!("{} refused to {process}{approval}", lanes_root.display()),
    ))
}

/// The five disk-bound rows, in print order, then any `unreadable` row.
pub(crate) fn rows(setup: &Setup) -> Vec<Check> {
    let settings = &setup.global_only.settings;
    let doctor = settings.get::<DoctorSettings>();
    let root = lanes_root(setup);
    let work_dir = settings.get::<BuildSettings>().remote.work_dir.clone();
    let mirror = if work_dir.is_empty() {
        None
    } else {
        Some(PathBuf::from(&work_dir).join("mirror.git"))
    };
    let git_detail = match &mirror {
        Some(path) => path.display().to_string(),
        None => "build.remote.workDir empty".to_string(),
    };
    let git_measured = match &mirror {
        Some(path) => measure(std::slice::from_ref(path)),
        None => Measured { bytes: 0, capped: false },
    };
    let metrics_db = metrics_db_path(setup);
    let running = running_lanes(setup);
    let mut rows = vec![
        lane_targets_row(&root, &running, settings.get::<LanesSettings>().lane_target_max_gb),
        tmp_roots_row(&tmp_roots(), doctor.tmp_max_gb),
        bound_row(
            "git-store",
            git_detail,
            git_measured,
            doctor.git_store_max_gb,
            true,
            "the build-slot script's remote prune (gc --prune=2.weeks.ago) reclaims the mirror".to_string(),
        ),
        bound_row_bytes(
            "metrics_db",
            metrics_db.display().to_string(),
            measure(&sqlite_sidecars(&metrics_db)),
            settings.get::<MetricsSettings>().max_db_bytes,
            false,
            "daemon archive_loop metrics prune (frank-archive rollup) reclaims over the bound".to_string(),
        ),
        lane_tmp_row(&running, &root, doctor.lane_tmp_max_gb),
    ];
    rows.extend(unreadable_row(&root));
    rows
}
