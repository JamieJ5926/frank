//! `frank backup`: copies the agent directory into `<PATH>/frank-agent-backup/` with the same
//! relative layout, and checks such a copy against the source (`verify`). Only the decided set is
//! copied: `excluded` names what is left out by path and `is_rebuildable` the folders left out for
//! what they hold, and sqlite files go through `frank_archive::backup::copy_sqlite`, the online copy
//! that folds the WAL in.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::CStr;
use std::ffi::CString;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use frank_archive::backup::{
    HashingWriter, ManifestRow, RowState, SqliteCopyOptions, append_manifest_rows, copy_sqlite,
    is_set_aside, read_manifest, sha256_file, write_manifest,
};
use frank_settings::backup::BackupSettings;

use crate::disk_rows::is_cargo_target;

const DIR_NAME: &str = "frank-agent-backup";
/// The file in the backup dir that `run` and `verify` lock, so neither reads or writes the copy and
/// its manifest while the other is changing them.
const LOCK_RECORD: &str = ".frank-backup-lock";
const PART_SUFFIX: &str = ".frank-backup-part";
/// The directory beside the backup root that holds a run's staging files. Nothing else is written
/// there, so a reclaim at the start of a run can hold no file the backup has to keep; it sits
/// outside `frank-agent-backup/`, so a store named the same way copies into the backup tree, not
/// into it, and a rename out of it stays on the target's own filesystem.
const PARTS_DIR: &str = ".frank-backup-parts";
/// The file in the backup dir that records whether the target keeps POSIX modes. A target that
/// reports one mode for every file (exFAT) keeps none, so modes are not compared on it.
const MODES_RECORD: &str = ".frank-backup-modes";
/// The manifest of backed-up files, one JSON line per file, at the backup root.
const MANIFEST_RECORD: &str = ".frank-backup-manifest";
/// The `verified_at` of a row whose copy `verify` found bad. The damage can leave the size and
/// mtime as they were, so this mark is what makes the next `run` copy the file again.
const FOUND_BAD: i64 = -1;
/// The modes a probe file is set to, in turn. A target keeps modes only if each reads back as set:
/// a target that reports one mode for every file fails the second.
const PROBE_MODES: [u32; 2] = [0o600, 0o644];
/// Directory names skipped at any depth: build output, caches, scratch and worktrees.
const SKIP_DIRS: [&str; 5] = ["scratch", "build", "cache", "update", "worktrees"];
/// How a `CACHEDIR.TAG` file starts, by the Cache Directory Tagging standard. The name alone marks
/// nothing: a person can keep a file of that name.
const CACHE_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// Longest a copied file waits in the parts directory for its flush, or a checked row in memory, before
/// its batch is written out: a run that is killed loses no more work than this.
const BATCH_AGE: Duration = Duration::from_secs(30);
/// The filesystems, by the type `statfs` reports, whose `syncfs` puts the data on the drive: btrfs, ext2
/// to ext4, XFS, F2FS and tmpfs. On others (FUSE, network, FAT) it can return with bytes still in the
/// drive's or the server's memory, so each file is flushed by itself there.
#[cfg(target_os = "linux")]
const SYNCFS_TYPES: [u32; 5] = [0x9123_683e, 0xef53, 0x5846_5342, 0xf2f5_2010, 0x0102_1994];

#[derive(Debug)]
pub struct BackupReport {
    pub dest: PathBuf,
    pub dry_run: bool,
    pub files_copied: u64,
    pub files_up_to_date: u64,
    pub files_excluded: u64,
    pub bytes_copied: u64,
    pub bytes_skipped: u64,
    /// Entries whose source vanished during the run, by path relative to the agent dir. They are
    /// left out of the copy and do not fail the run.
    pub missing: Vec<String>,
    /// Files rewritten shorter while the run copied them. The earlier copy is kept, the next run
    /// takes them again, and they do not fail the run.
    pub changed: Vec<String>,
    /// Entries that could not be copied, `rel: error`. They stay for the next run and make the
    /// run report itself incomplete.
    pub left: Vec<String>,
    pub elapsed: Duration,
}

#[derive(Debug)]
pub struct VerifyReport {
    pub files: u64,
    pub bytes: u64,
    /// One line per mismatch, in walk order.
    pub mismatches: Vec<String>,
    /// Files created or changed since the backup, not corruption.
    pub not_yet: Vec<String>,
    /// Copies whose whole content was read by this check.
    pub read: u64,
    /// Copies not read by this check, trusted because their stat matches an earlier read.
    pub trusted: u64,
    /// Unix seconds of the oldest full read among `read` and `trusted`; `None` when both are 0.
    pub oldest_read: Option<i64>,
}

/// The fields that decide whether a file must be copied again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub mtime_ns: u128,
    /// The permission bits, `mode & 0o7777`.
    pub mode: u32,
}

/// True for a directory the backup leaves out for what it holds: a tool tagged it as a cache, or it
/// is a cargo target directory, and no git checkout is in it. A name such as `target` alone leaves
/// nothing out.
fn is_rebuildable(dir: &Path) -> bool {
    (has_cache_tag(dir) || is_cargo_target(dir)) && !holds_checkout(dir)
}

/// Whether `dir` or a directory under it holds `.git`. Links are not followed. A directory that
/// cannot be listed counts as holding none: a copy could not read it either.
fn holds_checkout(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_name() == ".git"
            || entry.file_type().is_ok_and(|kind| kind.is_dir()) && holds_checkout(&entry.path())
    })
}

/// Whether `dir` holds a `CACHEDIR.TAG` with the standard's signature. Only a regular file counts, as
/// the standard asks. A tag that cannot be read marks nothing, so the folder is copied.
fn has_cache_tag(dir: &Path) -> bool {
    let tag = dir.join("CACHEDIR.TAG");
    // Checked before the open: a FIFO of that name would block it.
    if !tag.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let mut head = [0; CACHE_TAG_SIGNATURE.len()];
    File::open(&tag)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && head == CACHE_TAG_SIGNATURE
}

/// The bytes of the regular files under `dir`, each name counted, as a copy would write them. A link
/// is not followed, and an entry that cannot be read counts nothing.
fn file_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => file_bytes(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

/// True for a path the backup leaves out. `rel` is relative to the agent dir and `is_dir` says
/// whether it is a directory. A `SKIP_DIRS` name leaves out only a directory: a file named `build`
/// is kept.
pub fn excluded(rel: &Path, is_dir: bool) -> bool {
    let names: Vec<&str> = rel.iter().filter_map(|name| name.to_str()).collect();
    let Some(last) = names.last() else {
        return false;
    };
    let skip_dir = names
        .iter()
        .enumerate()
        .any(|(index, name)| SKIP_DIRS.contains(name) && (index + 1 < names.len() || is_dir));
    if skip_dir || names.starts_with(&["lanes", "target"]) {
        return true;
    }
    // The retired checkout's worktree tree.
    if names.starts_with(&["data", "frank-land", "wt"]) {
        return true;
    }
    // The records a run writes at the backup root.
    if rel == Path::new(MODES_RECORD)
        || rel == Path::new(MANIFEST_RECORD)
        || rel == Path::new(LOCK_RECORD)
    {
        return true;
    }
    if names.len() >= 3 && names[0] == "lanes" && matches!(names[2], "tmp" | "wt") {
        return true;
    }
    if names.len() >= 2 && names[0] == "lanes" && names[1].starts_with(".retiring-") {
        return true;
    }
    // A durable write's temp file, and the staging file of an interrupted sqlite copy. A `-wal` is
    // left out because the online copy folds it in, except beside a set-aside database, which is
    // copied as it lies and holds rows only there.
    (last.starts_with('.') && last.ends_with(".tmp"))
        || last.ends_with(PART_SUFFIX)
        || last.contains(".corrupt")
        || last.ends_with(".lock")
        || last
            .strip_suffix("-wal")
            .is_some_and(|db| !is_set_aside(db))
        || last.ends_with("-shm")
}

/// Whether `rel` is copied with SQLite's online backup. A database a restore set aside is copied as a
/// plain file: nothing writes it, and it may be one SQLite cannot read.
pub fn is_sqlite(rel: &Path) -> bool {
    rel.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "sqlite" | "sqlite3" | "db"))
        && !rel
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_set_aside)
}

/// Whether the target must be copied again. The source mtime is cut to `granularity` first, since
/// the target cannot store the finer digits. A sqlite file is compared by mtime only: its size
/// changes as the WAL is folded in, so a size compare would copy it on every run. The mode is
/// compared only when the target keeps modes.
pub fn needs_copy(
    src: FileStamp,
    dst: Option<FileStamp>,
    sqlite: bool,
    granularity: u128,
    keeps_modes: bool,
) -> bool {
    let Some(dst) = dst else {
        return true;
    };
    let same_len = sqlite || dst.len == src.len;
    let same_mtime = dst.mtime_ns == src.mtime_ns - src.mtime_ns % granularity;
    let same_mode = !keeps_modes || dst.mode == src.mode;
    !(same_len && same_mtime && same_mode)
}

/// Copies the agent dir into `to`. A real run first probes `to` for its mtime precision and whether
/// it keeps modes, and records the modes answer in the backup dir. A dry run writes nothing, so it
/// compares mtimes at 1 ns and reads the recorded modes answer (no record means modes are kept).
pub fn run(
    to: &Path,
    agent: &Path,
    settings: &BackupSettings,
    dry_run: bool,
    allow_same_device: bool,
    progress: &mut (dyn FnMut(&str) + Send),
) -> Result<BackupReport> {
    let started = Instant::now();
    check_target(to, agent, allow_same_device)?;
    // Opened before the first write, so that its `syncfs` reports every write that failed since.
    let target = File::open(to).with_context(|| format!("open {}", to.display()))?;
    let dest = to.join(DIR_NAME);
    // Held to the end of the run.
    let _lock = if dry_run {
        None
    } else {
        fs::create_dir_all(&dest)?;
        Some(lock_dest(&dest, progress)?)
    };
    let (granularity, keeps_modes) = if dry_run {
        (FULL_PRECISION_NS, read_modes_record(&dest)?)
    } else {
        let (granularity, keeps_modes) = probe_target(to)?;
        write_modes_record(&dest, keeps_modes)?;
        (granularity, keeps_modes)
    };
    let mut plan = plan(agent, to, granularity, keeps_modes)?;
    if !plan.rebuildable.is_empty() {
        let mut total = 0;
        for rel in &plan.rebuildable {
            let bytes = file_bytes(&agent.join(rel));
            total += bytes;
            progress(&format!(
                "left out as build output or cache: {}, {bytes} bytes",
                rel.display()
            ));
        }
        progress(&format!(
            "left out as build output or cache: {} folders, {total} bytes",
            plan.rebuildable.len()
        ));
    }
    for rel in &plan.live_names {
        progress(&format!(
            "{}: a second name of the live database, left by a restore that did not finish; not copied",
            rel.display()
        ));
    }
    if settings.sqlite_timeout_secs == 0 {
        bail!("`backup.sqliteTimeoutSecs` is below 1");
    }
    let manifest_path = dest.join(MANIFEST_RECORD);
    let manifest = read_manifest(&manifest_path)?;
    let truncated = manifest.as_ref().is_some_and(|manifest| manifest.truncated);
    let mut rows = manifest.map(|manifest| manifest.rows).unwrap_or_default();
    // Before the space check, so a bad copy counts as the work it is.
    for item in &mut plan.items {
        if matches!(item.kind, Kind::Regular)
            && manifest_rel(&item.rel)
                .and_then(|rel| rows.get(&rel))
                .is_some_and(|row| row.verified_at == FOUND_BAD)
        {
            item.copy = true;
        }
    }
    if !dry_run {
        // A killed run leaves its staging files on the target, and one of them can be gigabytes of
        // half-copied database. Reclaiming them first is what lets a stopped copy resume on a target
        // that is nearly full, and it removes only files this run would write again.
        reclaim_parts(to, &plan.items)?;
        // A stale link on the way to a kept directory is cleared before the space is judged, because
        // the files it was hiding must be copied again. This pass removes only links.
        relink_dirs(&mut plan)?;
    }
    check_free_space(&plan, to)?;
    if !dry_run {
        // The directories are made owner-writable only once the run is sure to go ahead, so a
        // refused run leaves their modes as it found them.
        widen_dirs(&plan)?;
        if truncated {
            // Drop a torn trailing line before this run appends to the file, or the next row would
            // be glued onto it.
            write_manifest(&manifest_path, &rows)?;
        }
    }
    let mut report = copy(
        plan,
        to,
        &target,
        agent,
        dry_run,
        settings,
        progress,
        &mut rows,
        granularity,
        keeps_modes,
    )?;
    report.elapsed = started.elapsed();
    Ok(report)
}

/// What a run will do, decided before any file is written.
struct Plan {
    dest: PathBuf,
    items: Vec<Planned>,
    dirs: Vec<Dir>,
    missing: Vec<String>,
    excluded: u64,
    live_names: Vec<PathBuf>,
    rebuildable: Vec<PathBuf>,
}

/// Walks the agent dir and decides each entry. `granularity` is the target's mtime precision in ns,
/// and `keeps_modes` says whether the target keeps the modes of its files.
fn plan(agent: &Path, to: &Path, granularity: u128, keeps_modes: bool) -> Result<Plan> {
    let walked = walk(agent)?;
    let dest = to.join(DIR_NAME);
    let mut plan = Plan {
        dest: dest.clone(),
        items: Vec::with_capacity(walked.entries.len()),
        dirs: walked.dirs,
        missing: Vec::new(),
        excluded: walked.excluded,
        live_names: walked.live_names,
        rebuildable: walked.rebuildable,
    };
    for entry in walked.entries {
        let sqlite = is_sqlite(&entry.rel);
        let stamp = match entry_stamp(&entry, sqlite) {
            Ok(stamp) => stamp,
            Err(error) if is_missing(&error) => {
                plan.missing.push(entry.rel.display().to_string());
                continue;
            }
            Err(error) => return Err(error),
        };
        let dst = dest.join(&entry.rel);
        // A destination the run cannot read is a destination to copy over: an earlier run can leave
        // a link at an ancestor that turns every path below it into `Not a directory`, and the
        // directory pass removes that link before the copy. Any other trouble shows when the copy
        // itself runs, where it reaches `left`.
        let copy = match &entry.kind {
            Kind::Regular => {
                let dst_stamp = stat(&dst)
                    .ok()
                    .flatten()
                    .as_ref()
                    .map(stamp_of)
                    .transpose()?;
                needs_copy(stamp, dst_stamp, sqlite, granularity, keeps_modes)
            }
            Kind::Symlink(target) => link_target(&dst).ok().flatten().as_deref() != Some(target),
        };
        plan.items.push(Planned {
            rel: entry.rel,
            path: entry.path,
            dst,
            kind: entry.kind,
            sqlite,
            stamp,
            copy,
        });
    }
    // The big databases go last: a run that is stopped once has saved everything that cannot be
    // rebuilt, and a live database that is copied every run costs only itself.
    plan.items.sort_by_key(|item| item.sqlite);
    Ok(plan)
}

/// Removes the staging files an interrupted run left. The parts directory holds nothing else. An
/// older run staged beside the target itself, so a file of the exact staging name
/// `<target>.<run id>.frank-backup-part` goes too, with the SQLite sidecars of that same file; a
/// sidecar without its file is left alone, so a store whose name merely carries those words stays.
fn reclaim_parts(to: &Path, items: &[Planned]) -> Result<()> {
    let parts = to.join(PARTS_DIR);
    match fs::remove_dir_all(&parts) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("remove {}", parts.display())),
    }
    for item in items.iter().filter(|item| item.sqlite) {
        let (Some(parent), Some(name)) = (item.dst.parent(), item.dst.file_name()) else {
            continue;
        };
        let listing = match fs::read_dir(parent) {
            Ok(listing) => listing,
            // Nothing was ever copied here, so nothing can be stale. A link left on the way makes
            // the path unreadable, and the copy pass clears that link; this sweep is best effort.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", parent.display())),
        };
        let prefix = format!("{}.", name.to_string_lossy());
        let mut bases = Vec::new();
        for entry in listing {
            let entry = entry?;
            let text = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = text.strip_prefix(&prefix) else {
                continue;
            };
            let Some(run_id) = rest.strip_suffix(PART_SUFFIX) else {
                continue;
            };
            if !run_id.is_empty() && run_id.chars().all(|c| c.is_ascii_hexdigit()) {
                bases.push(rest.to_string());
                remove_if_present(&entry.path())?;
            }
        }
        for base in bases {
            for sidecar in ["-journal", "-wal", "-shm"] {
                remove_if_present(&parent.join(format!("{prefix}{base}{sidecar}")))?;
            }
        }
    }
    Ok(())
}

/// Refuses a run the target cannot hold, once the links are cleared and before anything is copied.
/// A SQLite file that is already on the target needs its staging file plus the copy it replaces,
/// which stays until the rename of the new one: two of its lengths. With nothing there yet it needs
/// one.
fn check_free_space(plan: &Plan, to: &Path) -> Result<()> {
    let need: u64 = plan
        .items
        .iter()
        .filter(|item| item.copy)
        .map(|item| {
            if item.sqlite && item.dst.exists() {
                2 * item.stamp.len
            } else {
                item.stamp.len
            }
        })
        .sum();
    let free = free_bytes(to)?;
    ensure!(
        need <= free,
        "backup needs {need} bytes but {} has {free} free",
        to.display()
    );
    Ok(())
}

/// Clears the links that would send a copy outside the backup tree: a link on the way to a kept
/// directory, or at the directory's own path, is removed, and every file the plan judged through a
/// removed link is marked to copy again, because that removal empties what the plan read. It removes
/// nothing else, so the free-space check that follows judges the real work.
fn relink_dirs(plan: &mut Plan) -> Result<()> {
    let mut relinked: Vec<PathBuf> = Vec::new();
    for dir in &plan.dirs {
        let path = plan.dest.join(&dir.rel);
        if let Some(link) = unlink_ancestor_links(&plan.dest, &path)? {
            relinked.push(link);
        }
        // A link at the directory's own path would send every file below it outside the backup. A
        // real directory there is part of the copy and is left whole, and a regular file is replaced
        // when the files below it are written.
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            fs::remove_file(&path)?;
            relinked.push(dir.rel.clone());
        }
    }
    for item in plan.items.iter_mut() {
        if relinked.iter().any(|link| item.rel.starts_with(link)) {
            item.copy = true;
        }
    }
    Ok(())
}

/// Makes the kept directories owner-writable, since an earlier run set the source modes after its
/// own writes. The exact modes are set back after the copy.
fn widen_dirs(plan: &Plan) -> Result<()> {
    for dir in &plan.dirs {
        let path = plan.dest.join(&dir.rel);
        if real_dir(&path)? {
            fs::set_permissions(&path, fs::Permissions::from_mode(dir.mode | 0o700))?;
        }
    }
    Ok(())
}

/// Carries out `plan`; a dry run only counts. A source that vanished after the plan is named in
/// `missing` and left out. Any other copy error is named in `left` and the run goes on.
fn copy(
    mut plan: Plan,
    to: &Path,
    target: &File,
    agent: &Path,
    dry_run: bool,
    settings: &BackupSettings,
    progress: &mut (dyn FnMut(&str) + Send),
    rows: &mut BTreeMap<String, ManifestRow>,
    granularity: u128,
    keeps_modes: bool,
) -> Result<BackupReport> {
    // done bytes, planned bytes, items still to handle, and files that will not be copied. The line
    // prints after the entry's last item, so a zero-byte or failed last file cannot slip past it.
    let mut entries = Entries::new();
    for item in &plan.items {
        let slot = entries.entry(entry_name(&item.rel)).or_default();
        slot.1 += item.stamp.len;
        slot.2 += 1;
    }
    // A source the walk found but could not stamp is not in the plan, so its entry must not claim a
    // full count either.
    for rel in &plan.missing {
        entries.entry(entry_name(Path::new(rel))).or_default().3 += 1;
    }
    let mut report = BackupReport {
        dest: plan.dest.clone(),
        dry_run,
        files_copied: 0,
        files_up_to_date: 0,
        files_excluded: plan.excluded,
        bytes_copied: 0,
        bytes_skipped: 0,
        missing: std::mem::take(&mut plan.missing),
        changed: Vec::new(),
        left: Vec::new(),
        elapsed: Duration::ZERO,
    };
    let manifest_path = plan.dest.join(MANIFEST_RECORD);
    let mut changed = false;
    // The live shape of the tree, used to drop manifest rows the run has invalidated.
    let mut live_dirs: HashSet<String> = HashSet::new();
    let mut live_links: HashSet<String> = HashSet::new();
    let mut live_files_links: HashSet<String> = HashSet::new();
    if !dry_run {
        for dir in &plan.dirs {
            if let Some(rel) = manifest_rel(&dir.rel) {
                live_dirs.insert(rel);
            }
        }
        for item in &plan.items {
            let Some(rel) = manifest_rel(&item.rel) else {
                continue;
            };
            match &item.kind {
                Kind::Regular => {
                    live_files_links.insert(rel);
                }
                Kind::Symlink(_) => {
                    live_links.insert(rel.clone());
                    live_files_links.insert(rel);
                }
            }
        }
    }
    // A new name per run, so no earlier run's staging file can be in the way.
    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let mut batch = Batch::new();
    for (number, item) in plan.items.into_iter().enumerate() {
        let entry = entry_name(&item.rel);
        // A database can take minutes, so what is staged is made safe before it starts.
        if item.sqlite && item.copy && !dry_run {
            batch.publish(
                target,
                &manifest_path,
                rows,
                &mut report,
                &mut entries,
                progress,
            )?;
        }
        let (mut staged, mut unfinished) = (false, false);
        if !item.copy {
            report.files_up_to_date += 1;
            report.bytes_skipped += item.stamp.len;
            if !dry_run && matches!(&item.kind, Kind::Regular) {
                if let Some(rel) = manifest_rel(&item.rel) {
                    match fs::metadata(&item.dst) {
                        Ok(meta) => {
                            let need_hash = match rows.get(&rel) {
                                None => true,
                                Some(row) => {
                                    let row_stamp = FileStamp {
                                        len: row.len,
                                        mtime_ns: row.mtime_ns as u128,
                                        mode: row.mode,
                                    };
                                    let dst_stamp = stamp_of(&meta)?;
                                    needs_copy(
                                        row_stamp,
                                        Some(dst_stamp),
                                        item.sqlite,
                                        granularity,
                                        keeps_modes,
                                    )
                                }
                            };
                            if need_hash {
                                match sha256_file(&item.dst) {
                                    Ok(sha256) => {
                                        let row = ManifestRow {
                                            rel: rel.clone(),
                                            len: meta.len(),
                                            mtime_ns: item.stamp.mtime_ns as u64,
                                            mode: item.stamp.mode,
                                            sha256,
                                            state: RowState::Hashed,
                                            verified_at: 0,
                                        };
                                        batch.rows.push(row.clone());
                                        rows.insert(rel, row);
                                        changed = true;
                                    }
                                    Err(error) => {
                                        report.left.push(format!("{rel}: {error:#}"));
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            // The destination vanished since the plan: a mismatch, with nothing to
                            // hash here.
                        }
                        Err(error) => report.left.push(format!("{rel}: {error:#}")),
                    }
                }
            }
        } else if dry_run {
            report.files_copied += 1;
            report.bytes_copied += item.stamp.len;
        } else {
            // Every kept directory was prepared above, so no link is left on the way to a file and
            // the ancestor check is not repeated here.
            match copy_one(&item, &run_id, number, to, settings, progress) {
                Ok(Some(file)) => {
                    batch.staged.push(file);
                    staged = true;
                }
                // A link holds no data, so it is in place already.
                Ok(None) => {
                    report.files_copied += 1;
                    report.bytes_copied += item.stamp.len;
                }
                Err(_) if source_vanished(&item.path) => {
                    report.missing.push(item.rel.display().to_string());
                    unfinished = true;
                }
                Err(error) if error.is::<SourceChanged>() => {
                    report.changed.push(item.rel.display().to_string());
                    unfinished = true;
                }
                Err(error) => {
                    report
                        .left
                        .push(format!("{}: {error:#}", item.rel.display()));
                    unfinished = true;
                }
            }
        }
        // A staged file is counted when its batch is published.
        if !dry_run && !staged {
            settle(&mut entries, &entry, item.stamp.len, unfinished, progress);
        }
        if !dry_run && (item.sqlite && staged || batch.since.elapsed() >= BATCH_AGE) {
            batch.publish(
                target,
                &manifest_path,
                rows,
                &mut report,
                &mut entries,
                progress,
            )?;
        }
    }
    if !dry_run {
        batch.publish(
            target,
            &manifest_path,
            rows,
            &mut report,
            &mut entries,
            progress,
        )?;
        changed |= batch.published;
        // The walk lists a parent before its children, so reversing it sets every child first.
        for dir in plan.dirs.iter().rev() {
            let path = report.dest.join(&dir.rel);
            if real_dir(&path)? {
                fs::set_permissions(&path, fs::Permissions::from_mode(dir.mode))?;
            }
        }
        // Drop the manifest rows this run invalidated: paths now excluded or inside a folder now
        // left out, paths that are now a directory or symlink, and paths below one that is now a file
        // or symlink. The copies themselves stay.
        let left_out: HashSet<String> = plan
            .rebuildable
            .iter()
            .filter_map(|rel| manifest_rel(rel))
            .collect();
        let before = rows.len();
        rows.retain(|rel, _| {
            !excluded(Path::new(rel), false)
                && !live_dirs.contains(rel)
                && !live_links.contains(rel)
                && !rel.match_indices('/').any(|(index, _)| {
                    let above = &rel[..index];
                    live_files_links.contains(above) || left_out.contains(above)
                })
        });
        if rows.len() != before {
            changed = true;
        }
        // Transcripts that exist only on the drive have no live source; record them as HDD-only so
        // a later verify knows they have no live source. A row with no hash gets its hash then.
        let mut hdd = Walked {
            entries: Vec::new(),
            dirs: Vec::new(),
            excluded: 0,
            live_names: Vec::new(),
            rebuildable: Vec::new(),
        };
        walk_dir(
            &report.dest.join("sessions"),
            Path::new("sessions"),
            &mut hdd,
        )?;
        for entry in hdd.entries {
            if !matches!(&entry.kind, Kind::Regular)
                || !entry.rel.to_string_lossy().ends_with(".jsonl")
            {
                continue;
            }
            match fs::symlink_metadata(agent.join(&entry.rel)) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let Some(rel) = manifest_rel(&entry.rel) else {
                continue;
            };
            let meta = fs::metadata(&entry.path)?;
            // A transcript that grew after its last backup and was then offloaded has a drive copy
            // newer than its row; re-record it from the drive copy so verify does not call the
            // offload a mismatch.
            let mut sha256 = String::new();
            if let Some(row) = rows.get(&rel) {
                // A copy found bad has no source to replace it; recording it again would pass it.
                if row.verified_at == FOUND_BAD {
                    continue;
                }
                let row_stamp = FileStamp {
                    len: row.len,
                    mtime_ns: row.mtime_ns as u128,
                    mode: row.mode,
                };
                if !needs_copy(
                    row_stamp,
                    Some(stamp_of(&meta)?),
                    false,
                    granularity,
                    keeps_modes,
                ) {
                    continue;
                }
                // A recorded hash is replaced only by a drive copy that extends the recorded
                // content: at least `row.len` bytes, and its first `row.len` bytes hash to
                // `row.sha256`. Any other change keeps the row, so verify reports the difference.
                // A row with no hash has no baseline and is re-recorded as before.
                if !row.sha256.is_empty() {
                    if meta.len() < row.len || sha256_prefix(&entry.path, row.len)? != row.sha256 {
                        continue;
                    }
                    sha256 = sha256_file(&entry.path)?;
                }
            }
            let row = ManifestRow {
                rel: rel.clone(),
                len: meta.len(),
                mtime_ns: mtime_ns(meta.modified()?)? as u64,
                mode: mode_of(&meta),
                sha256,
                state: RowState::HddOnly,
                verified_at: 0,
            };
            rows.insert(rel, row);
            changed = true;
        }
        // The links made and the directory modes set since the last batch, before the run says it
        // is complete. Where `syncfs` cannot be trusted they are left to the filesystem.
        flush_filesystem(target).context("flush the backup target")?;
        if changed {
            write_manifest(&manifest_path, &*rows)?;
        }
    }
    Ok(report)
}

/// The lowercase hex SHA-256 of the first `len` bytes of `path`, or of all of it when shorter.
fn sha256_prefix(path: &Path, len: u64) -> Result<String> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hashed = HashingWriter::new(io::sink());
    io::copy(&mut file.take(len), &mut hashed)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(hashed.finish().1)
}

/// Takes the exclusive lock on the backup dir, waiting for another holder. The lock is dropped with
/// the returned file, and by the OS if the holder dies.
fn lock_dest(dest: &Path, progress: &mut (dyn FnMut(&str) + Send)) -> Result<File> {
    let path = dest.join(LOCK_RECORD);
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            progress("waiting for another backup or verify on this target");
            file.lock()
                .with_context(|| format!("lock {}", path.display()))?;
        }
        Err(TryLockError::Error(error)) => {
            return Err(error).with_context(|| format!("lock {}", path.display()));
        }
    }
    Ok(file)
}

/// Checks the copy at `to` against its manifest and the agent dir. Every copy is read in full,
/// unless `quick` is set: then a copy read before, whose stat has not changed, is taken on trust.
pub fn verify(
    to: &Path,
    agent: &Path,
    quick: bool,
    progress: &mut (dyn FnMut(&str) + Send),
) -> Result<VerifyReport> {
    let dest = to.join(DIR_NAME);
    let manifest_path = dest.join(MANIFEST_RECORD);
    let no_manifest = || {
        format!(
            "no manifest at {}; run `frank backup --to {}` first",
            manifest_path.display(),
            to.display()
        )
    };
    // Checked before the lock, so a target that holds no backup is left as it is.
    if stat(&manifest_path)?.is_none() {
        bail!(no_manifest());
    }
    let _lock = lock_dest(&dest, progress)?;
    let Some(mut manifest) = read_manifest(&manifest_path)? else {
        bail!(no_manifest());
    };
    let (granularity, _) = probe_target(to)?;
    let keeps_modes = read_modes_record(&dest)?;
    let mut changed = false;
    if manifest.truncated {
        // Drop a torn trailing line before this verify appends to the file.
        write_manifest(&manifest_path, &manifest.rows)?;
        manifest.truncated = false;
    }
    let mut mismatches = Vec::new();
    let mut first_checks: Vec<ManifestRow> = Vec::new();
    let mut checks_written = Instant::now();
    let (mut read, mut trusted) = (0, 0);
    let mut oldest_read: Option<i64> = None;
    for row in manifest.rows.values_mut() {
        let target = dest.join(&row.rel);
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                mismatches.push(format!("{}: missing", row.rel));
                continue;
            }
            Err(error) => {
                mismatches.push(format!("{}: {error:#}", row.rel));
                continue;
            }
        };
        if !meta.file_type().is_file() {
            mismatches.push(format!("{}: not a regular file", row.rel));
            mark_bad(&manifest_path, row)?;
            changed = true;
            continue;
        }
        // Damage keeps the mtime, and `run` would then see nothing to copy. A copy whose mtime
        // moved is copied again without a mark.
        let same_mtime = !needs_copy(
            FileStamp {
                len: row.len,
                mtime_ns: row.mtime_ns as u128,
                mode: row.mode,
            },
            Some(stamp_of(&meta)?),
            true,
            granularity,
            false,
        );
        if meta.len() != row.len {
            mismatches.push(format!("{}: size {} != {}", row.rel, meta.len(), row.len));
            if same_mtime {
                mark_bad(&manifest_path, row)?;
                changed = true;
            }
            continue;
        }
        let mode = mode_of(&meta);
        if keeps_modes && mode != row.mode {
            mismatches.push(format!("{}: mode {mode:o} != {:o}", row.rel, row.mode));
        }
        let stat_matches = {
            let row_stamp = FileStamp {
                len: row.len,
                mtime_ns: row.mtime_ns as u128,
                mode: row.mode,
            };
            !needs_copy(
                row_stamp,
                Some(stamp_of(&meta)?),
                false,
                granularity,
                keeps_modes,
            )
        };
        let verified = matches!(&row.state, RowState::Verified) && row.verified_at > 0;
        if quick && verified && stat_matches {
            trusted += 1;
            oldest_read = Some(oldest_read.map_or(row.verified_at, |at| at.min(row.verified_at)));
            continue;
        }
        match sha256_file(&target) {
            Err(error) => {
                mismatches.push(format!("{}: {error:#}", row.rel));
                if same_mtime {
                    mark_bad(&manifest_path, row)?;
                    changed = true;
                }
            }
            Ok(sha) => {
                read += 1;
                let now = now_unix_secs();
                oldest_read = Some(oldest_read.map_or(now, |at| at.min(now)));
                if !row.sha256.is_empty() && sha != row.sha256 {
                    mismatches.push(format!("{}: content differs", row.rel));
                    if same_mtime {
                        mark_bad(&manifest_path, row)?;
                        changed = true;
                    }
                } else {
                    row.sha256 = sha;
                    row.state = RowState::Verified;
                    row.verified_at = now;
                    // Appended only for a first verification, which an interrupted check must
                    // keep, and in batches, since one flush per file takes hours on a large copy.
                    // A later read only moves the time; the rewrite at the end records it.
                    if !verified {
                        first_checks.push(row.clone());
                    }
                    changed = true;
                }
            }
        }
        if checks_written.elapsed() >= BATCH_AGE {
            append_manifest_rows(&manifest_path, &first_checks)?;
            first_checks.clear();
            checks_written = Instant::now();
        }
    }
    // Before the walk of the source, which can fail or be killed.
    append_manifest_rows(&manifest_path, &first_checks)?;
    let mut not_yet = Vec::new();
    let walked = walk(agent)?;
    for entry in walked.entries {
        match fs::symlink_metadata(&entry.path) {
            Ok(_) => {}
            // Removed since the walk: there is no source left to compare.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        let Some(rel) = manifest_rel(&entry.rel) else {
            continue;
        };
        match &entry.kind {
            Kind::Regular => {
                let live_stamp = entry_stamp(&entry, is_sqlite(&entry.rel))?;
                match manifest.rows.get(&rel) {
                    None => not_yet.push(format!("{rel}: not yet backed up")),
                    Some(row) => {
                        let row_stamp = FileStamp {
                            len: row.len,
                            mtime_ns: row.mtime_ns as u128,
                            mode: row.mode,
                        };
                        if needs_copy(
                            live_stamp,
                            Some(row_stamp),
                            is_sqlite(&entry.rel),
                            1,
                            keeps_modes,
                        ) {
                            not_yet.push(format!("{rel}: not yet backed up"));
                        }
                    }
                }
            }
            Kind::Symlink(link) => {
                let target = dest.join(&entry.rel);
                let dest_link = match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.file_type().is_symlink() => Some(fs::read_link(&target)?),
                    Ok(_) => None,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                match dest_link {
                    // Never backed up: the link was created after the backup.
                    None => not_yet.push(format!("{rel}: not yet backed up")),
                    Some(dest_link) if dest_link != *link => {
                        mismatches.push(format!("{rel}: link differs"));
                    }
                    Some(_) => {}
                }
            }
        }
    }
    let files = manifest.rows.len() as u64;
    let bytes: u64 = manifest.rows.values().map(|row| row.len).sum();
    if changed || manifest.truncated {
        write_manifest(&manifest_path, &manifest.rows)?;
    }
    Ok(VerifyReport {
        files,
        bytes,
        mismatches,
        not_yet,
        read,
        trusted,
        oldest_read,
    })
}

/// Records that the copy of `row` is bad, at once, so an interrupted check keeps the finding.
fn mark_bad(manifest_path: &Path, row: &mut ManifestRow) -> Result<()> {
    row.state = RowState::Copied;
    row.verified_at = FOUND_BAD;
    append_manifest_rows(manifest_path, std::slice::from_ref(row))
}

/// Per top-level entry: done bytes, planned bytes, items still to handle, and files that will not be
/// copied.
type Entries = HashMap<String, (u64, u64, u64, u64)>;

/// Counts one item of `entry` as handled. One line per top-level entry prints after its last item: it
/// says finished only when every file of that entry was copied or already up to date. A run that says an
/// entry is done while its database is missing is the lie this command exists to avoid.
fn settle(
    entries: &mut Entries,
    entry: &str,
    len: u64,
    failed: bool,
    progress: &mut (dyn FnMut(&str) + Send),
) {
    let line = entries
        .get_mut(entry)
        .and_then(|(done, total, remaining, unfinished)| {
            *done += len;
            *remaining -= 1;
            *unfinished += u64::from(failed);
            (*remaining == 0).then_some((*done, *total, *unfinished))
        });
    if let Some((done, total, unfinished)) = line
        && entries.remove(entry).is_some()
    {
        if unfinished == 0 {
            progress(&format!("{entry}: {done} of {total} bytes"));
        } else {
            progress(&format!(
                "{entry}: {done} of {total} bytes, {unfinished} not copied"
            ));
        }
    }
}

/// A file written in the parts directory, which takes its name once its data is on the drive.
struct Staged {
    rel: PathBuf,
    part: PathBuf,
    dst: PathBuf,
    /// The source stamp the copy was made from.
    stamp: FileStamp,
    /// The length of the staged file.
    len: u64,
    sha256: String,
    /// The line a database copy prints once it is in place.
    line: Option<String>,
}

/// The files and manifest rows that wait for the next flush. A file's name in the copy only ever holds
/// bytes that are on the drive, and a row is written only after the name is, so a run that is killed,
/// or a drive that is pulled, leaves every name with its old file or its new one, whole.
struct Batch {
    staged: Vec<Staged>,
    rows: Vec<ManifestRow>,
    /// When the last batch was written out.
    since: Instant,
    /// Whether any batch gave a file its name.
    published: bool,
}

impl Batch {
    fn new() -> Self {
        Self {
            staged: Vec::new(),
            rows: Vec::new(),
            since: Instant::now(),
            published: false,
        }
    }

    /// Flushes the staged files, gives each its name, flushes the names, and records them.
    fn publish(
        &mut self,
        target: &File,
        manifest_path: &Path,
        rows: &mut BTreeMap<String, ManifestRow>,
        report: &mut BackupReport,
        entries: &mut Entries,
        progress: &mut (dyn FnMut(&str) + Send),
    ) -> Result<()> {
        if !self.staged.is_empty() {
            flush(target, self.staged.iter().map(|file| file.part.as_path()))?;
            let mut placed = Vec::with_capacity(self.staged.len());
            for file in self.staged.drain(..) {
                match place(&file.part, &file.dst) {
                    Ok(()) => placed.push(file),
                    Err(error) => {
                        // The next run removes a staging file that stays.
                        let _ = remove_if_present(&file.part);
                        report
                            .left
                            .push(format!("{}: {error:#}", file.rel.display()));
                        settle(
                            entries,
                            &entry_name(&file.rel),
                            file.stamp.len,
                            true,
                            progress,
                        );
                    }
                }
            }
            let folders: BTreeSet<&Path> =
                placed.iter().filter_map(|file| file.dst.parent()).collect();
            flush(target, folders)?;
            for file in placed {
                let whole = fs::metadata(&file.dst).is_ok_and(|meta| meta.len() == file.len);
                if whole {
                    report.files_copied += 1;
                    report.bytes_copied += file.stamp.len;
                    self.published = true;
                    if let Some(rel) = manifest_rel(&file.rel) {
                        let row = ManifestRow {
                            rel: rel.clone(),
                            len: file.len,
                            mtime_ns: file.stamp.mtime_ns as u64,
                            mode: file.stamp.mode,
                            sha256: file.sha256,
                            state: RowState::Copied,
                            verified_at: 0,
                        };
                        self.rows.push(row.clone());
                        rows.insert(rel, row);
                    }
                    if let Some(line) = &file.line {
                        progress(line);
                    }
                } else {
                    report.left.push(format!(
                        "{}: {} holds another file than the copy wrote",
                        file.rel.display(),
                        file.dst.display()
                    ));
                }
                settle(
                    entries,
                    &entry_name(&file.rel),
                    file.stamp.len,
                    !whole,
                    progress,
                );
            }
        }
        append_manifest_rows(manifest_path, &self.rows)?;
        self.rows.clear();
        self.since = Instant::now();
        Ok(())
    }
}

/// Renames the staged file `part` to `dst`.
fn place(part: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    // A link or a directory left by an earlier run, when the source is now a file.
    clear_non_file(dst)?;
    fs::rename(part, dst).with_context(|| format!("rename over {}", dst.display()))
}

/// Puts `paths`, files or directories of the backup, on the drive: with one `syncfs` for all of them
/// where that can be trusted, else one by one.
fn flush<'a>(target: &File, paths: impl IntoIterator<Item = &'a Path>) -> Result<()> {
    if flush_filesystem(target).context("flush the backup target")? {
        return Ok(());
    }
    for path in paths {
        File::open(path)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("flush {}", path.display()))?;
    }
    Ok(())
}

/// Flushes the whole filesystem that holds `dir`. False, with nothing done, on a filesystem that is not
/// in `SYNCFS_TYPES`, or on a kernel whose `syncfs` does not report a write error.
#[cfg(target_os = "linux")]
fn flush_filesystem(dir: &File) -> io::Result<bool> {
    let mut buf = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `dir` is an open descriptor and `buf` is a valid out-pointer for fstatfs.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), buf.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs returned 0, so it initialised `buf`.
    let stat = unsafe { buf.assume_init() };
    // The type is a 32-bit number in a field whose width differs by C library.
    if !SYNCFS_TYPES.contains(&(stat.f_type as u32)) || !syncfs_reports_errors() {
        return Ok(false);
    }
    // SAFETY: `dir` is an open descriptor.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

/// Whether this kernel's `syncfs` reports a data write error, which it does from Linux 5.8. False when
/// the release cannot be read.
#[cfg(target_os = "linux")]
fn syncfs_reports_errors() -> bool {
    let mut buf = std::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: `buf` is a valid out-pointer for uname.
    if unsafe { libc::uname(buf.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: uname returned 0, so it initialised `buf`.
    let buf = unsafe { buf.assume_init() };
    // SAFETY: uname ends `release` with a NUL inside the array.
    let release = unsafe { CStr::from_ptr(buf.release.as_ptr()) };
    let mut numbers = release
        .to_bytes()
        .split(|byte| !byte.is_ascii_digit())
        .map(|part| std::str::from_utf8(part).ok()?.parse::<u32>().ok());
    matches!(
        (numbers.next().flatten(), numbers.next().flatten()),
        (Some(major), Some(minor)) if (major, minor) >= (5, 8)
    )
}

/// No `syncfs` outside Linux: every file is flushed by itself.
#[cfg(not(target_os = "linux"))]
fn flush_filesystem(_dir: &File) -> io::Result<bool> {
    Ok(false)
}

/// A file the walk decided to back up. `stamp.len` is the source size, sqlite included.
struct Planned {
    rel: PathBuf,
    path: PathBuf,
    dst: PathBuf,
    kind: Kind,
    sqlite: bool,
    stamp: FileStamp,
    copy: bool,
}

/// What the walk found at a path: a regular file, or a symlink with the text it points to.
enum Kind {
    Regular,
    Symlink(PathBuf),
}

/// A directory the walk kept, with its source mode.
struct Dir {
    rel: PathBuf,
    mode: u32,
}

struct Entry {
    rel: PathBuf,
    path: PathBuf,
    kind: Kind,
}

struct Walked {
    entries: Vec<Entry>,
    /// Every kept directory, a parent before its children.
    dirs: Vec<Dir>,
    /// Top-most excluded entries: an excluded directory counts once and its files are not walked.
    excluded: u64,
    /// The excluded files `names_live_database` found.
    live_names: Vec<PathBuf>,
    /// The excluded directories `is_rebuildable` found, counted in `excluded` too.
    rebuildable: Vec<PathBuf>,
}

fn walk(agent: &Path) -> Result<Walked> {
    let mut walked = Walked {
        entries: Vec::new(),
        dirs: Vec::new(),
        excluded: 0,
        live_names: Vec::new(),
        rebuildable: Vec::new(),
    };
    walk_dir(agent, Path::new(""), &mut walked)?;
    Ok(walked)
}

fn walk_dir(dir: &Path, rel: &Path, walked: &mut Walked) -> Result<()> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        // A subdirectory removed since its parent was listed has nothing to back up. The root must exist.
        Err(error) if error.kind() == io::ErrorKind::NotFound && !rel.as_os_str().is_empty() => {
            return Ok(());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", dir.display())),
    };
    let mut children = listing.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(|child| child.file_name());
    for child in children {
        let child_rel = rel.join(child.file_name());
        // `DirEntry::file_type` does not follow symlinks, so a symlink is recorded as a link.
        let file_type = child.file_type()?;
        if excluded(&child_rel, file_type.is_dir()) {
            walked.excluded += 1;
            continue;
        }
        if file_type.is_dir() {
            if is_rebuildable(&child.path()) {
                walked.excluded += 1;
                walked.rebuildable.push(child_rel);
                continue;
            }
            // Renamed or removed since the listing: nothing to back up, and the run goes on.
            let meta = match child.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            walked.dirs.push(Dir {
                rel: child_rel.clone(),
                mode: mode_of(&meta),
            });
            walk_dir(&child.path(), &child_rel, walked)?;
        } else if file_type.is_file() {
            if names_live_database(&child.path())? {
                walked.excluded += 1;
                walked.live_names.push(child_rel);
                continue;
            }
            walked.entries.push(Entry {
                rel: child_rel,
                path: child.path(),
                kind: Kind::Regular,
            });
        } else if file_type.is_symlink() {
            let target = match fs::read_link(child.path()) {
                Ok(target) => target,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            walked.entries.push(Entry {
                rel: child_rel,
                path: child.path(),
                kind: Kind::Symlink(target),
            });
        } else {
            walked.excluded += 1;
        }
    }
    Ok(())
}

/// True for a set-aside database name, or a log under it, when that database is the live one under a
/// second name, as a restore killed before it replaced the database leaves it. The daemon writes that
/// file, so a plain copy of it can be torn; the online copy of the live name holds its rows.
fn names_live_database(path: &Path) -> Result<bool> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    let database = name
        .strip_suffix("-wal")
        .or_else(|| name.strip_suffix("-journal"))
        .unwrap_or(name);
    if !is_set_aside(database) {
        return Ok(false);
    }
    let Some((base, _)) = database.rsplit_once(".before-restore-") else {
        return Ok(false);
    };
    let Some(aside) = stat(&path.with_file_name(database))? else {
        return Ok(false);
    };
    // The live name itself, not what it points to: the walk copies a symlinked live name only as a link,
    // so the file it points to has no other copy.
    match fs::symlink_metadata(path.with_file_name(format!("{base}.sqlite"))) {
        Ok(live) => Ok((aside.dev(), aside.ino()) == (live.dev(), live.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn check_target(to: &Path, agent: &Path, allow_same_device: bool) -> Result<()> {
    let Some(meta) = stat(to)? else {
        bail!("backup target {} does not exist", to.display());
    };
    if !meta.is_dir() {
        bail!("backup target {} is not a directory", to.display());
    }
    let agent_dev = fs::metadata(agent)
        .with_context(|| format!("stat agent dir {}", agent.display()))?
        .dev();
    if !allow_same_device && meta.dev() == agent_dev {
        bail!(
            "backup target {} is on the same device as the agent directory (device {}); a copy on the same disk does not survive its failure. Use an external drive.",
            to.display(),
            meta.dev()
        );
    }
    Ok(())
}

fn free_bytes(path: &Path) -> Result<u64> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    let mut buf = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `buf` is a valid out-pointer for statvfs.
    if unsafe { libc::statvfs(c_path.as_ptr(), buf.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("statvfs {}", path.display()));
    }
    // SAFETY: statvfs returned 0, so it initialised `buf`.
    let stat = unsafe { buf.assume_init() };
    // `statvfs` field widths differ by platform (`f_bavail` is u32 on macOS, u64 on Linux), so
    // widen both through `Into<u64>`: a generic call is the identity on u64 and clippy leaves it alone.
    Ok(widen(stat.f_bavail) * widen(stat.f_frsize))
}

fn widen<T: Into<u64>>(value: T) -> u64 {
    value.into()
}

/// The stamp a copy is judged by. A sqlite file's mtime is the newer of the file and its WAL
/// sidecar, since the WAL holds writes the main file does not yet have. Its len counts the WAL too,
/// because the online copy writes those pages.
fn source_stamp(path: &Path, sqlite: bool) -> Result<FileStamp> {
    let meta = fs::metadata(path)?;
    let mut len = meta.len();
    let mut ns = mtime_ns(meta.modified()?)?;
    if sqlite {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        if let Some(wal_meta) = stat(Path::new(&wal))? {
            // An empty -wal holds no changes. A read-only open of a WAL database leaves one behind
            // with a fresh mtime, so counting it would make a closed database look changed after
            // every copy.
            if wal_meta.len() > 0 {
                len += wal_meta.len();
                ns = ns.max(mtime_ns(wal_meta.modified()?)?);
            }
        }
    }
    Ok(FileStamp {
        len,
        mtime_ns: ns,
        mode: mode_of(&meta),
    })
}

fn stamp_of(meta: &fs::Metadata) -> Result<FileStamp> {
    Ok(FileStamp {
        len: meta.len(),
        mtime_ns: mtime_ns(meta.modified()?)?,
        mode: mode_of(meta),
    })
}

fn mode_of(meta: &fs::Metadata) -> u32 {
    meta.permissions().mode() & 0o7777
}

fn mtime_ns(time: SystemTime) -> Result<u128> {
    Ok(time
        .duration_since(UNIX_EPOCH)
        .context("mtime before the epoch")?
        .as_nanos())
}

fn system_time(ns: u128) -> Result<SystemTime> {
    let secs = u64::try_from(ns / 1_000_000_000)?;
    let nanos = u32::try_from(ns % 1_000_000_000)?;
    Ok(UNIX_EPOCH + Duration::new(secs, nanos))
}

fn now_unix_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A copy that ended short because its source was rewritten after the run planned it.
#[derive(Debug)]
struct SourceChanged;

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("changed during the run")
    }
}

impl std::error::Error for SourceChanged {}

/// Copies one entry toward the target. A symlink is recreated at once and gives `None`. A regular
/// file is staged in the parts directory with the source's mode and mtime; it takes its name when its
/// batch is published.
fn copy_one(
    item: &Planned,
    run_id: &str,
    number: usize,
    to: &Path,
    settings: &BackupSettings,
    progress: &mut (dyn FnMut(&str) + Send),
) -> Result<Option<Staged>> {
    if let Kind::Symlink(target) = &item.kind {
        if let Some(parent) = item.dst.parent() {
            fs::create_dir_all(parent)?;
        }
        clear_non_file(&item.dst)?;
        remove_if_present(&item.dst)?;
        symlink(target, &item.dst)?;
        return Ok(None);
    }
    let part = to
        .join(PARTS_DIR)
        .join(format!("{run_id}-{number}{PART_SUFFIX}"));
    let staged = stage(item, &part, settings, progress);
    if staged.is_err() {
        // The next run removes a staging file that stays.
        let _ = remove_if_present(&part);
    }
    staged.map(Some)
}

/// Writes `item` into `part`: a sqlite file with SQLite's online copy, any other file as a stream.
fn stage(
    item: &Planned,
    part: &Path,
    settings: &BackupSettings,
    progress: &mut (dyn FnMut(&str) + Send),
) -> Result<Staged> {
    let (sha256, line) = if item.sqlite {
        if let Some(parts) = part.parent() {
            fs::create_dir_all(parts)?;
        }
        // SQLite's online copy writes the database itself, so the file is written once and renamed
        // into place: the copy of a 14 GB database is one pass over the target, not two. The watch
        // thread names the bytes written while it runs, since one step can take minutes and a silent
        // copy cannot be told from a hung one.
        let total = item.stamp.len;
        let rel = item.rel.display().to_string();
        let part_path = part.to_path_buf();
        let every = Duration::from_secs(settings.progress_secs.max(1));
        let options = SqliteCopyOptions {
            step_pages: u32::try_from(settings.sqlite_step_pages)?,
            step_pause: Duration::from_millis(settings.sqlite_step_pause_ms),
            timeout: Duration::from_secs(settings.sqlite_timeout_secs),
            pause: Duration::from_millis(settings.sqlite_pause_ms),
        };
        let mut wal_path = item.path.as_os_str().to_owned();
        wal_path.push("-wal");
        let wal_path = PathBuf::from(wal_path);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let copied = std::thread::scope(|scope| {
            let watch_rel = rel.clone();
            let watch = &mut *progress;
            scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stop_rx.recv_timeout(every)
                {
                    let bytes = fs::metadata(&part_path).map(|meta| meta.len()).unwrap_or(0);
                    let wal = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
                    watch(&format!(
                        "{watch_rel}: {bytes} of {total} bytes copied, WAL {wal} bytes"
                    ));
                }
            });
            let result = copy_sqlite(&item.path, part, &options);
            let _ = stop_tx.send(());
            result
        });
        let copied = copied?;
        let sha = sha256_file(part)?;
        // The planned total counted the WAL and the copy's own snapshot can be a different size, so
        // the last line of a database copy reports the file the copy wrote. It prints once that file
        // is renamed into place: a line printed before would say a copy finished that had not.
        let written = fs::metadata(part).map(|meta| meta.len()).unwrap_or(total);
        let line = format!(
            "{rel}: {written} of {written} bytes copied, {} restarts, WAL {} bytes",
            copied.restarts, copied.wal_bytes
        );
        (sha, Some(line))
    } else {
        // An ordinary file is staged in the parts directory too, so a copy that ends short is
        // measured before it can replace the good copy already on the target, and a run stopped
        // half way leaves the old file whole.
        if let Some(parts) = part.parent() {
            fs::create_dir_all(parts)?;
        }
        let mut input = File::open(item.path.as_path())?;
        let output = File::create(part).with_context(|| format!("create {}", part.display()))?;
        let mut output = HashingWriter::new(output);
        let written = io::copy(&mut input, &mut output)
            .with_context(|| format!("copy {} to {}", item.path.display(), part.display()))?;
        let (file, sha) = output.finish();
        drop(file);
        if written < item.stamp.len && source_stamp(&item.path, false)? != item.stamp {
            return Err(SourceChanged.into());
        }
        ensure!(
            written >= item.stamp.len,
            "wrote {written} of {} planned bytes",
            item.stamp.len
        );
        (sha, None)
    };
    let file = File::open(part)?;
    file.set_modified(system_time(item.stamp.mtime_ns)?)?;
    let len = file.metadata()?.len();
    // After the open: the source's mode may not let the owner read.
    fs::set_permissions(part, fs::Permissions::from_mode(item.stamp.mode))?;
    Ok(Staged {
        rel: item.rel.clone(),
        part: part.to_path_buf(),
        dst: item.dst.clone(),
        stamp: item.stamp,
        len,
        sha256,
        line,
    })
}

/// The top-level entry of `rel`; a file at the top is its own entry.
fn entry_name(rel: &Path) -> String {
    rel.iter()
        .next()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `rel` as a `/` separated manifest key, or `None` when any component is not UTF-8.
fn manifest_rel(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(name) => parts.push(name.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether `path` is gone. A copy that fails on a removed source shows this.
fn source_vanished(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// Whether `error` says a path does not exist.
fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn entry_stamp(entry: &Entry, sqlite: bool) -> Result<FileStamp> {
    match entry.kind {
        Kind::Regular => source_stamp(&entry.path, sqlite),
        Kind::Symlink(_) => stamp_of(&fs::symlink_metadata(&entry.path)?),
    }
}

/// The mtime a probe sets. Its digits show how much precision the filesystem keeps.
const PROBE_SECS: u64 = 1_700_000_001;
const PROBE_NANOS: u32 = 234_567_891;
/// Mtime precisions a filesystem can keep, coarsest first.
const GRANULARITIES_NS: [u128; 5] = [
    2_000_000_000,
    1_000_000_000,
    10_000_000,
    1_000,
    FULL_PRECISION_NS,
];
/// The precision a dry run compares at: a dry run writes nothing, so it cannot probe.
const FULL_PRECISION_NS: u128 = 1;

/// The coarsest precision that divides a probe's mtime read back in ns. A filesystem that keeps
/// only coarse time returns zeros in the finer digits.
fn granularity_from_readback(ns: u128) -> u128 {
    GRANULARITIES_NS
        .into_iter()
        .find(|granularity| ns.is_multiple_of(*granularity))
        .unwrap_or(FULL_PRECISION_NS)
}

/// Probes the target at `dir`: sets a known mtime and `PROBE_MODES` on a scratch file, reads both
/// back and removes the file. Returns the mtime precision and whether the target keeps modes.
fn probe_target(dir: &Path) -> Result<(u128, bool)> {
    let path = dir.join(format!(
        ".frank-backup-probe-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let readback = probe_readback(&path);
    let removed = fs::remove_file(&path);
    let (ns, modes) = readback?;
    removed.with_context(|| format!("remove {}", path.display()))?;
    Ok((granularity_from_readback(ns), modes == PROBE_MODES))
}

fn probe_readback(path: &Path) -> Result<(u128, [u32; 2])> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let mut modes = [0; 2];
    for (read, mode) in modes.iter_mut().zip(PROBE_MODES) {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        *read = mode_of(&fs::metadata(path)?);
    }
    file.set_modified(UNIX_EPOCH + Duration::new(PROBE_SECS, PROBE_NANOS))?;
    Ok((mtime_ns(fs::metadata(path)?.modified()?)?, modes))
}

/// Whether the backup at `dest` keeps modes, from its record. No record means it keeps them, as a
/// backup written before the record existed did.
fn read_modes_record(dest: &Path) -> Result<bool> {
    let record = dest.join(MODES_RECORD);
    // A link or FIFO at the record path is refused before it is read: a read would follow the link
    // or block on the FIFO.
    let meta = match fs::symlink_metadata(&record) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.file_type().is_file(),
        "{} is not a regular file",
        record.display()
    );
    match fs::read_to_string(&record)?.trim() {
        "kept" => Ok(true),
        "not kept" => Ok(false),
        other => bail!(
            "{} holds {other:?}; expected kept or not kept",
            record.display()
        ),
    }
}

/// Writes the record of whether the target keeps modes into `dest`. It is written only when the
/// recorded answer differs, so an up-to-date run writes nothing into the backup root.
fn write_modes_record(dest: &Path, keeps_modes: bool) -> Result<()> {
    let record = dest.join(MODES_RECORD);
    let text = if keeps_modes { "kept\n" } else { "not kept\n" };
    let current = fs::symlink_metadata(&record)
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .and_then(|_| fs::read_to_string(&record).ok());
    if current.as_deref() == Some(text) {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    // A link at the record path is removed first: the durable write would follow it.
    clear_non_file(&record)?;
    frank_fs::durable_write::durable_write_with(&record, |out| {
        out.write_all(text.as_bytes())?;
        Ok(())
    })?;
    Ok(())
}

/// Whether `path` is a directory itself. A symlink is not followed, so a chmod made through this
/// check never reaches outside the backup tree.
fn real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// `None` when the path does not exist; other errors propagate.
fn stat(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The text a symlink at `path` points to; `None` when `path` is missing or is not a symlink.
fn link_target(path: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(Some(fs::read_link(path)?)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Unlinks a symlink on the way from `dest` down to `dst`. A source directory that became a symlink
/// leaves a link in the backup where the next run creates a directory; the walk below must not
/// follow it out of the backup tree, so the link is removed before anything is created under it.
fn unlink_ancestor_links(dest: &Path, dst: &Path) -> io::Result<Option<PathBuf>> {
    let Ok(rel) = dst.strip_prefix(dest) else {
        return Ok(None);
    };
    let mut removed = None;
    let mut current = dest.to_path_buf();
    for part in rel.parent().into_iter().flat_map(Path::components) {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                fs::remove_file(&current)?;
                removed.get_or_insert_with(|| {
                    current.strip_prefix(dest).unwrap_or(&current).to_path_buf()
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

/// Removes whatever non-regular entry sits at `path`: a symlink, or a directory an earlier run
/// left where the source now holds a file or link. The backup owns this directory, so it is safe
/// to remove. A regular file or a missing path is left alone.
fn clear_non_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(path),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
