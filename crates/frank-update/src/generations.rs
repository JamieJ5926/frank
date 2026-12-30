use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Local;

use super::update::{BINARIES, FRANK_BINARY, SIGNED_BINARIES, sign_copy, staged_frank_runs};

/// The directory under `bin_dir` holding the generations and the `current` link that names the live one. Each
/// entry `bin_dir/<name>` links through `current`, so repointing `current` changes every entry at once.
pub(crate) const INSTALL_ROOT: &str = ".frank-install";
/// The generations directory under `INSTALL_ROOT`: one directory per install, holding its binaries and trees.
pub(crate) const GENERATIONS_DIR: &str = "generations";
/// The link under `INSTALL_ROOT` naming the live generation.
const CURRENT_LINK: &str = "current";
/// The generation an install from before generations (binaries flat in `bin_dir`) is snapshotted into.
const LEGACY_GENERATION: &str = "legacy";
/// The per-prefix writer lock `swap` holds from reading `current` through publish and prune, so two
/// writers to one prefix cannot prune each other's generation. `tools/install.sh` is a separate
/// writer and does not take it; that window stays open and is documented here rather than locked.
pub(crate) const WRITER_LOCK: &str = "writer.lock";
/// The directories a generation carries beside its binaries; `bin_dir/<tree>` links to each one it holds.
pub(crate) const TREES: [&str; 3] = ["assets", "pages", "tools"];

/// Whether `exe` sits in an update's staging directory, `INSTALL_ROOT/GENERATIONS_DIR/.<id>.new`.
pub fn is_staged_copy(exe: &Path) -> bool {
    let Some(staging) = exe.parent() else {
        return false;
    };
    let named = |dir: Option<&Path>, name: &str| dir.and_then(Path::file_name).is_some_and(|n| n == name);
    let generations = staging.parent();
    staging.file_name().is_some_and(|n| {
        let n = n.as_encoded_bytes();
        n.starts_with(b".") && n.ends_with(b".new")
    }) && named(generations, GENERATIONS_DIR)
        && named(generations.and_then(Path::parent), INSTALL_ROOT)
}

/// Writes the generation `staging` names: the binaries of `from`, signed and checked as `swap` describes, and the trees.
/// `assets/` comes from the build's worktree when `scripts` names one, else `from`, else the live generation.
/// `assets/old-frank` is then filled from the worktree's vendored `crates/frank-sidebar/assets` when `scripts` names
/// a worktree and it holds one, else from `from`, else the live generation, because the workspace `assets/` tree does
/// not hold the vendored tree. `pages/` and `tools/` come from `from`, else the live generation. `tools/` then takes
/// the `scripts` files.
pub(crate) fn stage_generation(
    staging: &Path,
    bin_dir: &Path,
    from: &Path,
    sign_identity: &str,
    scripts: Option<(&Path, &[String])>,
) -> Result<()> {
    fs::create_dir(staging).with_context(|| format!("create {}", staging.display()))?;
    for name in BINARIES.into_iter().filter(|name| from.join(name).is_file()) {
        let built = from.join(name);
        let copy = staging.join(name);
        fs::copy(&built, &copy)
            .with_context(|| format!("copy {} to {}", built.display(), copy.display()))?;
        if SIGNED_BINARIES.contains(&name) && !sign_identity.is_empty() {
            sign_copy(&copy, sign_identity, name)?;
        }
        // A frank that does not run must not be published: the live set would then be unusable.
        if name == "frank" {
            staged_frank_runs(&copy)?;
        }
    }
    let live = bin_dir.join(INSTALL_ROOT).join(CURRENT_LINK);
    // `bin_dir/<tree>` is the last fallback: a flat install not yet converted (swap stages
    // before converting, so a failed candidate leaves it untouched) keeps its trees there.
    // In the generations layout that entry is a symlink through `current`, the same tree
    // `live` names, so the fallback changes nothing there.
    let worktree_assets = scripts.map(|(worktree, _)| worktree.join("assets"));
    if let Some(source) = first_dir(
        worktree_assets
            .into_iter()
            .chain([
                from.join("assets"),
                live.join("assets"),
                bin_dir.join("assets"),
            ]),
    ) {
        copy_tree(&source, &staging.join("assets"), copy_file)
            .with_context(|| format!("copy {} into the generation", source.display()))?;
    }
    // The vendored old-frank tree is not part of the workspace `assets/` tree, so the copy above rarely brings it;
    // fill `assets/old-frank` from the worktree's vendored tree when a worktree is named and holds one, else
    // `from`'s, else the live generation's. A copy failure fails staging; no source anywhere leaves it absent.
    let worktree_old_frank = scripts.map(|(worktree, _)| {
        worktree
            .join("crates")
            .join("frank-sidebar")
            .join("assets")
    });
    if let Some(source) = first_dir(worktree_old_frank.into_iter().chain([
        from.join("assets").join("old-frank"),
        live.join("assets").join("old-frank"),
    ])) {
        let staged_assets = staging.join("assets");
        fs::create_dir_all(&staged_assets)
            .with_context(|| format!("create {}", staged_assets.display()))?;
        let target = staged_assets.join("old-frank");
        remove_entry(&target)?;
        copy_tree(&source, &target, copy_file)
            .with_context(|| format!("copy {} into the generation", source.display()))?;
    }
    if let Some(source) = first_dir([
        from.join("pages"),
        live.join("pages"),
        bin_dir.join("pages"),
    ]) {
        copy_tree(&source, &staging.join("pages"), copy_file)
            .with_context(|| format!("copy {} into the generation", source.display()))?;
    }
    let tools = staging.join("tools");
    if let Some(source) = first_dir([
        from.join("tools"),
        live.join("tools"),
        bin_dir.join("tools"),
    ]) {
        copy_tree(&source, &tools, copy_file)
            .with_context(|| format!("copy {} into the generation", source.display()))?;
    }
    if let Some((worktree, listed)) = scripts {
        fs::create_dir_all(&tools).context("create tools dir")?;
        for rel in listed {
            let source = worktree.join(rel);
            if !source.is_file() {
                bail!(
                    "{} is missing; the build did not produce {rel}",
                    source.display()
                );
            }
            let file_name = rel.rsplit('/').next().unwrap_or(rel);
            let copy = tools.join(file_name);
            fs::copy(&source, &copy)
                .with_context(|| format!("copy {} to {}", source.display(), copy.display()))?;
        }
    }
    Ok(())
}

/// Makes `staging` the generation `id` and the live one: renames it into place, repoints `current` at it, links
/// each entry through `current`, and removes the entries the generation does not hold. `previous` is the generation
/// that was live before, which stays kept beside the new one for a running daemon.
pub(crate) fn publish(
    bin_dir: &Path,
    staging: &Path,
    id: &str,
    previous: Option<&str>,
    keep_staged: &[&Path],
) -> Result<()> {
    let root = bin_dir.join(INSTALL_ROOT);
    let generation = root.join(GENERATIONS_DIR).join(id);
    fs::rename(staging, &generation)
        .with_context(|| format!("rename {} to {}", staging.display(), generation.display()))?;
    replace_link(&root.join(CURRENT_LINK), &Path::new(GENERATIONS_DIR).join(id))?;
    let live = Path::new(INSTALL_ROOT).join(CURRENT_LINK);
    for name in BINARIES {
        let entry = bin_dir.join(name);
        if generation.join(name).is_file() {
            replace_link(&entry, &live.join(name))?;
        } else {
            remove_entry(&entry)?;
        }
    }
    for tree in TREES {
        let entry = bin_dir.join(tree);
        if generation.join(tree).is_dir() {
            replace_link(&entry, &live.join(tree))?;
        } else {
            remove_entry(&entry)?;
        }
    }
    prune_generations(
        bin_dir,
        &[Some(id.to_string()), previous.map(str::to_string)],
        keep_staged,
    );
    Ok(())
}

/// Converts an install from before generations, which keeps its binaries and trees flat in `bin_dir`, into the
/// legacy generation and publishes it, so the swap that follows replaces the set it always did. `NAME.prev` files
/// from that layout stay where they are until a rotation replaces them. `keep_staged` names staging dirs that
/// must survive the publish's prune: swap stages its candidate before converting, so that candidate's staging
/// dir is on disk during this prune and must not be removed as an unnamed leftover.
pub(crate) fn convert_flat(bin_dir: &Path, keep_staged: &[&Path]) -> Result<()> {
    let generations = bin_dir.join(INSTALL_ROOT).join(GENERATIONS_DIR);
    let legacy = generations.join(LEGACY_GENERATION);
    let staging = generations.join(format!(".{LEGACY_GENERATION}.{}.new", std::process::id()));
    // Neither is published: current does not name them, so a leftover from an interrupted conversion is stale.
    remove_entry(&legacy)?;
    remove_entry(&staging)?;
    fs::create_dir(&staging).with_context(|| format!("create {}", staging.display()))?;
    for name in BINARIES {
        let flat = bin_dir.join(name);
        if fs::symlink_metadata(&flat).is_ok_and(|meta| meta.is_file()) {
            fs::copy(&flat, staging.join(name))
                .with_context(|| format!("copy {} to the legacy generation", flat.display()))?;
        }
    }
    for tree in TREES {
        let flat = bin_dir.join(tree);
        if fs::symlink_metadata(&flat).is_ok_and(|meta| meta.is_dir()) {
            copy_tree(&flat, &staging.join(tree), copy_file)
                .with_context(|| format!("copy {} to the legacy generation", flat.display()))?;
        }
    }
    publish(bin_dir, &staging, LEGACY_GENERATION, None, keep_staged)
}

/// Whether `bin_dir` holds `frank` as a file of its own, which is how an install from before generations left it.
pub(crate) fn is_flat_install(bin_dir: &Path) -> bool {
    fs::symlink_metadata(bin_dir.join(FRANK_BINARY)).is_ok_and(|meta| meta.is_file())
}

/// `<bin_dir>/.frank-install/writer.lock`, the lock `take_writer_lock` holds for one swap.
pub(crate) fn writer_lock_path(bin_dir: &Path) -> PathBuf {
    bin_dir.join(INSTALL_ROOT).join(WRITER_LOCK)
}

/// Takes the per-prefix writer lock at `writer_lock_path`, creating `<bin_dir>/.frank-install/`
/// first. Blocking, with a waiting line, as `update_cmd::take_lock` does for the agent-wide lock:
/// the flock is released when the holder exits, even when it crashes. Hold the returned file for
/// the whole read-current, stage, publish and prune span; it is not reentrant, so `swap` takes it
/// once and nothing it calls may take it again.
pub(crate) fn take_writer_lock(bin_dir: &Path) -> Result<File> {
    let path = writer_lock_path(bin_dir);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            eprintln!(
                "frank: waiting for another install to finish ({})",
                path.display()
            );
            file.lock()
                .with_context(|| format!("lock {}", path.display()))?;
            Ok(file)
        }
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Writes this process's lease into the generation `exe` runs from, when that generation is under
/// `bin_dir`'s generations directory. The caller passes its canonical exe (`current_exe()`): an
/// installed daemon's exe resolves through `current` to its generation, while a build run from a
/// target directory is outside the prefix and leases nothing. `None` when there is no such
/// generation. The generation the daemon still runs and may exec from on reload then survives
/// `prune_generations` for as long as this pid lives.
pub(crate) fn lease_running_generation(bin_dir: &Path, exe: &Path) -> Result<Option<PathBuf>> {
    let exe = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let Some(dir) = exe.parent() else {
        return Ok(None);
    };
    let generations = bin_dir.join(INSTALL_ROOT).join(GENERATIONS_DIR);
    let generations = fs::canonicalize(&generations).unwrap_or(generations);
    if !dir.starts_with(&generations) {
        return Ok(None);
    }
    frank_machine::generation_lease::lease_in(dir, &generations).map(Some)
}

/// The generation the `current` link names, `None` when there is none.
pub(crate) fn current_generation(bin_dir: &Path) -> Option<String> {
    let target = fs::read_link(bin_dir.join(INSTALL_ROOT).join(CURRENT_LINK)).ok()?;
    target.file_name()?.to_str().map(str::to_string)
}

/// The generation a `NAME.prev` link names, `None` when it is not a link into one.
fn prev_generation(prev: &Path) -> Option<String> {
    let target = fs::read_link(prev).ok()?;
    target.parent()?.file_name()?.to_str().map(str::to_string)
}

/// A generation's directory name: the time it was staged and the pid, so two runs never share one.
pub(crate) fn generation_id() -> String {
    format!("{}-{}", Local::now().format("%Y%m%dT%H%M%S%9f"), std::process::id())
}

/// The first of `candidates` that is a directory.
fn first_dir(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|path| path.is_dir())
}

/// Points `link` at `target` with one rename, so a reader sees the old link or the new one. A real directory at
/// `link`, a tree from before generations, never goes first: it is renamed aside, the staged link is renamed onto
/// its place, and only then is the aside tree removed. If the link rename fails, the aside directory is renamed
/// back, so the name is never missing and never points into a half-removed tree.
pub(crate) fn replace_link(link: &Path, target: &Path) -> Result<()> {
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    let staged = link.with_file_name(format!(".{name}.{}.link", std::process::id()));
    let aside = link.with_file_name(format!(".{name}.old-{}", std::process::id()));
    let is_dir = fs::symlink_metadata(link).is_ok_and(|meta| meta.is_dir());
    if is_dir {
        let _ = remove_entry(&aside);
        fs::rename(link, &aside)
            .with_context(|| format!("rename {} aside to {}", link.display(), aside.display()))?;
    }
    let _ = fs::remove_file(&staged);
    let link_result = (|| -> Result<()> {
        std::os::unix::fs::symlink(target, &staged)
            .with_context(|| format!("link {} to {}", staged.display(), target.display()))?;
        fs::rename(&staged, link)
            .with_context(|| format!("rename {} to {}", staged.display(), link.display()))
    })();
    if let Err(error) = link_result {
        let _ = fs::remove_file(&staged);
        if is_dir && fs::symlink_metadata(link).is_err() {
            let _ = fs::rename(&aside, link);
        }
        return Err(error);
    }
    if is_dir {
        remove_entry(&aside)?;
    }
    Ok(())
}

/// Removes whatever `path` holds: a link, a file or a directory. Nothing there is not an error.
fn remove_entry(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    let removed = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    removed.with_context(|| format!("remove {}", path.display()))
}

/// Copies the tree `from` to a new directory `to`, writing each file with `place`.
pub(crate) fn copy_tree(
    from: &Path,
    to: &Path,
    place: fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target, place)?;
        } else {
            place(&entry.path(), &target)?;
        }
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::copy(from, to).map(drop)
}

/// A hard link to `from`, or a copy when the link cannot be made (another volume, say).
pub(crate) fn link_or_copy(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::hard_link(from, to).or_else(|_| copy_file(from, to))
}

/// Removes every generation except `keep`, the ones `NAME.prev` links name, the ones a live
/// process leases (see `frank_machine::generation_lease`), and any staging dir named in `staged`. Only the generation just published
/// and the one it replaced are in `keep`, which a running daemon may still exec; a leased generation is one a daemon
/// started from and may still exec on reload, which may be neither of those after later installs.
/// A candidate staged before a flat conversion is published by that conversion's prune: its staging dir is named by
/// nothing, yet the publish that follows still needs it. A staging dir an interrupted run left is named and leased
/// by nothing, so it goes too. Warnings only, as `prune` gives.
fn prune_generations(bin_dir: &Path, keep: &[Option<String>], staged: &[&Path]) {
    let generations = bin_dir.join(INSTALL_ROOT).join(GENERATIONS_DIR);
    let Ok(entries) = fs::read_dir(&generations) else {
        return;
    };
    let mut named: Vec<String> = keep.iter().flatten().cloned().collect();
    // A candidate staged before a flat conversion is published by that conversion's prune:
    // its staging dir is named by nothing, yet the publish that follows still needs it.
    named.extend(
        staged
            .into_iter()
            .filter_map(|path| path.file_name()?.to_str().map(str::to_string)),
    );
    named.extend(
        BINARIES
            .iter()
            .filter_map(|name| prev_generation(&bin_dir.join(format!("{name}.prev")))),
    );
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if named.contains(&name) || frank_machine::generation_lease::leased(&entry.path()) {
            continue;
        }
        if let Err(error) = fs::remove_dir_all(entry.path()) {
            eprintln!(
                "frank: warning: remove generation {}: {error}",
                entry.path().display()
            );
        }
    }
    frank_proc::exec_helper::prune_installed(&bin_dir.join(INSTALL_ROOT));
}
