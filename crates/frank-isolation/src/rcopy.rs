//! Portable fallback isolation: a git worktree when the source is a git tree, otherwise a
//! plain recursive copy. Needs no filesystem features, so it is the backend of last resort.
//!
//! A git source is materialised with `git worktree add --detach <merged> HEAD`, then seeded
//! with the live dirty state (staged, unstaged, untracked) so `merged` mirrors what `lower`
//! actually holds. Teardown uses `git worktree remove --force` so the parent repository's
//! worktree list stays consistent. A non-git source is copied recursively, preserving modes
//! and mtimes so the mtime fast path in the default diff stays cheap. The caller pays the full
//! copy cost up front and an `rm -rf` on teardown.

use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;

use super::{BackendKind, IsoError, IsoResult, IsolationBackend, ProbeResult};

pub struct RcopyBackend;

impl IsolationBackend for RcopyBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Rcopy
    }

    fn probe(&self) -> ProbeResult {
        // `git` is not probed here: the plain-copy branch does not need it, and the git branch
        // reports a clear unavailable error when `lower` is a git tree and `git` is missing.
        ProbeResult::available()
    }

    fn start(&self, lower: &Path, merged: &Path) -> IsoResult<()> {
        let lower = canonical_existing_dir(lower)?;
        let merged = absolutize(merged);
        prepare_destination(&merged)?;
        if is_git_worktree(&lower) {
            git_worktree_add(&lower, &merged)?;
            // A fresh worktree is a clean checkout; seed it with lower's live state so the
            // caller sees the same files lower holds, not just HEAD.
            seed_dirty_state(&lower, &merged)
        } else {
            recursive_copy(&lower, &merged)
        }
    }

    fn stop(&self, merged: &Path) -> IsoResult<()> {
        // Never `remove_dir_all` through a symlink: that deletes the link target. Refuse, so the
        // caller keeps the tree for inspection.
        if std::fs::symlink_metadata(merged).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(IsoError::other(format!(
                "refusing to remove symlink tree {}",
                merged.display()
            )));
        }
        if is_git_worktree(merged) {
            // Best effort: a stale registration must not block the rm -rf below.
            let _ = git_worktree_remove(merged);
        }
        match std::fs::remove_dir_all(merged) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(IsoError::other(format!(
                "unable to remove {}: {err}",
                merged.display()
            ))),
        }
    }
}

pub fn canonical_existing_dir(path: &Path) -> IsoResult<PathBuf> {
    let resolved = absolutize(path);
    let meta = std::fs::metadata(&resolved).map_err(|err| {
        IsoError::other(format!(
            "invalid rcopy source {}: {err}",
            resolved.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(IsoError::other(format!(
            "rcopy source {} is not a directory",
            resolved.display()
        )));
    }
    Ok(std::fs::canonicalize(&resolved).unwrap_or(resolved))
}

pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    }
}

pub fn prepare_destination(merged: &Path) -> IsoResult<()> {
    // A symlink destination may point at the source; clearing it would delete the target.
    if std::fs::symlink_metadata(merged).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(IsoError::other(format!(
            "refusing to clear symlink destination {}",
            merged.display()
        )));
    }
    if let Some(parent) = merged.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            IsoError::other(format!("create parent of {}: {err}", merged.display()))
        })?;
    }
    match std::fs::remove_dir_all(merged) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(IsoError::other(format!(
            "unable to clear {} before rcopy: {err}",
            merged.display()
        ))),
    }
}

fn is_git_worktree(path: &Path) -> bool {
    // A regular working tree has `.git` as a directory; a linked worktree has a `gitdir:` file.
    // Presence of either is the signal git itself uses.
    std::fs::symlink_metadata(path.join(".git")).is_ok()
}

fn git_worktree_add(lower: &Path, merged: &Path) -> IsoResult<()> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(lower)
        .args(["worktree", "add", "--detach"])
        .arg(merged)
        .arg("HEAD")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                IsoError::unavailable(
                    "`git` not on PATH; rcopy cannot materialise a worktree from a git source",
                )
            } else {
                IsoError::other(format!("spawn git worktree add: {err}"))
            }
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(IsoError::other(format!(
        "git worktree add (exit {}): {stderr}",
        output.status.code().unwrap_or(-1)
    )))
}

fn git_worktree_remove(merged: &Path) -> IsoResult<()> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(merged)
        .args(["worktree", "remove", "--force"])
        .arg(merged)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|err| IsoError::other(format!("spawn git worktree remove: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(IsoError::other(format!(
        "git worktree remove (exit {}): {stderr}",
        output.status.code().unwrap_or(-1)
    )))
}

/// Replicate `lower`'s live working tree on top of a freshly checked-out worktree at `merged`.
/// Three passes mirror what `git status` reports at `lower`:
///
///  1. Staged: `git diff --binary --cached` from lower, applied to both the index and the
///     working tree of `merged`.
///  2. Unstaged: `git diff --binary` from lower, applied to the working tree only.
///  3. Untracked: every path from `git ls-files --others --exclude-standard -z`, copied to the
///     same relative location under `merged`.
fn seed_dirty_state(lower: &Path, merged: &Path) -> IsoResult<()> {
    let staged = git_capture(lower, &["diff", "--binary", "--no-color", "--cached"])?;
    if !staged.is_empty() {
        git_apply(merged, &staged, &["--cached"])?;
        git_apply(merged, &staged, &[])?;
    }

    let unstaged = git_capture(lower, &["diff", "--binary", "--no-color"])?;
    if !unstaged.is_empty() {
        git_apply(merged, &unstaged, &[])?;
    }

    let untracked = git_capture(lower, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for path_bytes in untracked.split(|b| *b == 0) {
        if path_bytes.is_empty() {
            continue;
        }
        let rel = std::str::from_utf8(path_bytes)
            .map_err(|err| IsoError::other(format!("untracked path is not valid UTF-8: {err}")))?;
        let src = lower.join(rel);
        let dst = merged.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| IsoError::other(format!("create {}: {err}", parent.display())))?;
        }
        copy_path(&src, &dst)?;
    }

    Ok(())
}

fn git_capture(cwd: &Path, args: &[&str]) -> IsoResult<Vec<u8>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                IsoError::unavailable(
                    "`git` not on PATH; rcopy cannot seed dirty state from a git source",
                )
            } else {
                IsoError::other(format!(
                    "spawn git {}: {err}",
                    args.first().unwrap_or(&"<args>")
                ))
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(IsoError::other(format!(
            "git {} (exit {}): {stderr}",
            args.join(" "),
            output.status.code().unwrap_or(-1)
        )));
    }
    Ok(output.stdout)
}

fn git_apply(cwd: &Path, patch: &[u8], extra: &[&str]) -> IsoResult<()> {
    use std::io::Write as _;
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["apply", "--binary", "--whitespace=nowarn"])
        .args(extra)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                IsoError::unavailable(
                    "`git` not on PATH; rcopy cannot seed dirty state from a git source",
                )
            } else {
                IsoError::other(format!("spawn git apply: {err}"))
            }
        })?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| IsoError::other("git apply: child stdin was not piped".to_string()))?;
        stdin
            .write_all(patch)
            .map_err(|err| IsoError::other(format!("write patch to git apply: {err}")))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| IsoError::other(format!("wait git apply: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(IsoError::other(format!(
        "git apply (exit {}): {stderr}",
        output.status.code().unwrap_or(-1)
    )))
}

/// Copy a single path (regular file, symlink, or directory) from `src` to `dst`, preserving
/// mode and mtime on supported platforms.
fn copy_path(src: &Path, dst: &Path) -> IsoResult<()> {
    let meta = std::fs::symlink_metadata(src)
        .map_err(|err| IsoError::other(format!("stat {}: {err}", src.display())))?;
    if meta.file_type().is_symlink() {
        copy_symlink(src, dst)
    } else if meta.file_type().is_dir() {
        std::fs::create_dir_all(dst)
            .map_err(|err| IsoError::other(format!("create {}: {err}", dst.display())))?;
        copy_dir_contents(src, dst)?;
        copy_dir_mtime(src, dst);
        Ok(())
    } else {
        std::fs::copy(src, dst).map_err(|err| {
            IsoError::other(format!(
                "copy {} -> {}: {err}",
                src.display(),
                dst.display()
            ))
        })?;
        copy_file_mtime(src, dst);
        Ok(())
    }
}

fn recursive_copy(lower: &Path, merged: &Path) -> IsoResult<()> {
    std::fs::create_dir_all(merged)
        .map_err(|err| IsoError::other(format!("create {}: {err}", merged.display())))?;
    copy_dir_contents(lower, merged)
}

fn copy_dir_contents(src: &Path, dst: &Path) -> IsoResult<()> {
    let entries = std::fs::read_dir(src)
        .map_err(|err| IsoError::other(format!("read_dir {}: {err}", src.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| IsoError::other(format!("dir entry in {}: {err}", src.display())))?;
        let file_type = entry.file_type().map_err(|err| {
            IsoError::other(format!("file_type {}: {err}", entry.path().display()))
        })?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_symlink() {
            copy_symlink(&src_path, &dst_path)?;
        } else if file_type.is_dir() {
            std::fs::create_dir_all(&dst_path)
                .map_err(|err| IsoError::other(format!("create {}: {err}", dst_path.display())))?;
            copy_dir_contents(&src_path, &dst_path)?;
            copy_dir_mtime(&src_path, &dst_path);
        } else {
            std::fs::copy(&src_path, &dst_path).map_err(|err| {
                IsoError::other(format!(
                    "copy {} -> {}: {err}",
                    src_path.display(),
                    dst_path.display()
                ))
            })?;
            copy_file_mtime(&src_path, &dst_path);
        }
    }
    Ok(())
}

/// Recursive copy for bounded workspaces. Entries whose name is in `excludes` are skipped at
/// every depth, and sockets, FIFOs and device nodes are skipped rather than copied.
pub fn bounded_copy(lower: &Path, merged: &Path, excludes: &[String]) -> IsoResult<()> {
    std::fs::create_dir_all(merged)
        .map_err(|err| IsoError::other(format!("create {}: {err}", merged.display())))?;
    copy_filtered_dir(lower, merged, excludes)
}

fn copy_filtered_dir(src: &Path, dst: &Path, excludes: &[String]) -> IsoResult<()> {
    let entries = std::fs::read_dir(src)
        .map_err(|err| IsoError::other(format!("read_dir {}: {err}", src.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| IsoError::other(format!("dir entry in {}: {err}", src.display())))?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| excludes.iter().any(|excluded| excluded == name))
        {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|err| IsoError::other(format!("file_type {}: {err}", src_path.display())))?;
        if file_type.is_symlink() {
            copy_symlink(&src_path, &dst_path)?;
        } else if file_type.is_dir() {
            std::fs::create_dir_all(&dst_path)
                .map_err(|err| IsoError::other(format!("create {}: {err}", dst_path.display())))?;
            copy_filtered_dir(&src_path, &dst_path, excludes)?;
            copy_dir_mtime(&src_path, &dst_path);
        } else if file_type.is_file() {
            std::fs::copy(&src_path, &dst_path).map_err(|err| {
                IsoError::other(format!(
                    "copy {} -> {}: {err}",
                    src_path.display(),
                    dst_path.display()
                ))
            })?;
            copy_file_mtime(&src_path, &dst_path);
        } else if !is_skipped_non_regular(&file_type) {
            return Err(IsoError::other(format!(
                "unsupported non-regular bounded source entry {}",
                src_path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_skipped_non_regular(file_type: &std::fs::FileType) -> bool {
    file_type.is_socket()
        || file_type.is_fifo()
        || file_type.is_block_device()
        || file_type.is_char_device()
}

#[cfg(not(unix))]
fn is_skipped_non_regular(_file_type: &std::fs::FileType) -> bool {
    false
}

#[cfg(unix)]
fn copy_symlink(src: &Path, dst: &Path) -> IsoResult<()> {
    let target = std::fs::read_link(src)
        .map_err(|err| IsoError::other(format!("read_link {}: {err}", src.display())))?;
    std::os::unix::fs::symlink(target, dst)
        .map_err(|err| IsoError::other(format!("symlink {}: {err}", dst.display())))
}

#[cfg(windows)]
fn copy_symlink(src: &Path, dst: &Path) -> IsoResult<()> {
    let target = std::fs::read_link(src)
        .map_err(|err| IsoError::other(format!("read_link {}: {err}", src.display())))?;
    let meta = std::fs::symlink_metadata(src)
        .map_err(|err| IsoError::other(format!("symlink_metadata {}: {err}", src.display())))?;
    let res = if meta.file_type().is_dir() {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    };
    res.map_err(|err| IsoError::other(format!("symlink {}: {err}", dst.display())))
}

#[cfg(not(any(unix, windows)))]
fn copy_symlink(_src: &Path, _dst: &Path) -> IsoResult<()> {
    Err(IsoError::other("symlink copy unsupported on this platform"))
}

/// Mirror `src`'s mtime onto `dst`. Failures are ignored: the mtime is a fast-path hint for the
/// diff, and content comparison stays the arbiter.
fn copy_file_mtime(src: &Path, dst: &Path) {
    let Ok(meta) = std::fs::metadata(src) else {
        return;
    };
    let Ok(mtime) = meta.modified() else { return };
    let _ = filetime_set(dst, mtime);
}

fn copy_dir_mtime(src: &Path, dst: &Path) {
    let Ok(meta) = std::fs::metadata(src) else {
        return;
    };
    let Ok(mtime) = meta.modified() else { return };
    let _ = filetime_set(dst, mtime);
}

#[cfg(unix)]
fn filetime_set(path: &Path, mtime: std::time::SystemTime) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let dur = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let times = [
        libc::timespec {
            tv_sec: dur.as_secs() as libc::time_t,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: dur.as_secs() as libc::time_t,
            tv_nsec: dur.subsec_nanos() as libc::c_long,
        },
    ];
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c_path` and `times` outlive the syscall; the kernel does not retain the pointers.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn filetime_set(_path: &Path, _mtime: std::time::SystemTime) -> std::io::Result<()> {
    // Without a windows-sys dependency the mtime hint is skipped; the diff's content comparison
    // does not depend on it.
    Ok(())
}
