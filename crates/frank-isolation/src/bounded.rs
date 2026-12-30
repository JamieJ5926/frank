//! Bounded local workspace materialization for daemon-owned source trees.
//!
//! A bounded workspace is a copy of the source tree minus the top-level
//! entries named in `excludes` (build outputs, nested workspaces, VCS
//! metadata). The exclusion list is caller data, applied by first path
//! component both when copying and when walking, so a copy and the diff taken
//! against it always agree about which entries exist.
//!
//! The diff compares the workspace with a baseline copied from it before the
//! workload starts, so edits made to the source during a run are not reported
//! as the workspace's changes. The copy goes through `std::fs::copy`, which
//! clones blocks where the file system can (APFS, btrfs, XFS reflink).

use std::collections::BTreeMap;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::diff::{same_file_bytes, sniffed_read};
use crate::rcopy::{absolutize, bounded_copy, canonical_existing_dir, prepare_destination};
use crate::{BackendKind, ChangeKind, Diff, FileChange, IsoError, IsoResult};

/// The backend used by an opt-in bounded workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedWorkspace {
    pub kind: BackendKind,
}

/// Materialize a source tree without the entries named in `excludes`.
pub fn start_bounded_workspace(
    lower: &Path,
    merged: &Path,
    excludes: &[String],
) -> IsoResult<BoundedWorkspace> {
    let lower = canonical_existing_dir(lower)?;
    let merged = checked_destination(merged)?;
    if overlaps(&merged, &lower) {
        return Err(IsoError::other(format!(
            "bounded destination {} overlaps source {}",
            merged.display(),
            lower.display()
        )));
    }
    prepare_destination(&merged)?;
    bounded_copy(&lower, &merged, excludes)?;
    Ok(BoundedWorkspace {
        kind: BackendKind::Rcopy,
    })
}

/// What a bounded workspace held before its workload ran, kept beside it as
/// `<workspace>.baseline`. Dropping it removes the copy.
#[derive(Debug)]
pub struct BoundedBaseline {
    path: PathBuf,
    armed: bool,
    /// Regular files in the copy.
    pub files: usize,
    /// Their total size: the most disk the copy can take.
    pub bytes: u64,
    /// How long the copy took.
    pub took: Duration,
}

impl Drop for BoundedBaseline {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// The line `frank task` prints when it takes the copy.
impl std::fmt::Display for BoundedBaseline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "baseline: {} files in {} ms; up to {} bytes of disk, less where the file system clones",
            self.files,
            self.took.as_millis(),
            self.bytes
        )
    }
}

/// For a bounded workspace, copy `merged` as it stands now, without the entries named in
/// `excludes`; `None` otherwise.
pub fn record_bounded_baseline(
    bounded: bool,
    merged: &Path,
    excludes: &[String],
) -> IsoResult<Option<BoundedBaseline>> {
    if !bounded {
        return Ok(None);
    }
    let began = Instant::now();
    let merged = canonical_existing_dir(merged)?;
    let mut name = merged.clone().into_os_string();
    name.push(".baseline");
    let path = PathBuf::from(name);
    // Claim the directory first, so the drop below never removes one this run did not make.
    std::fs::create_dir(&path).map_err(|err| {
        IsoError::other(format!(
            "claim bounded diff baseline {}: {err}",
            path.display()
        ))
    })?;
    let mut baseline = BoundedBaseline {
        path,
        armed: true,
        files: 0,
        bytes: 0,
        took: Duration::ZERO,
    };
    bounded_copy(&merged, &baseline.path, excludes)?;
    for meta in index_tree(&baseline.path, excludes)?.values() {
        if meta.is_file() {
            baseline.files += 1;
            baseline.bytes += meta.len();
        }
    }
    baseline.took = began.elapsed();
    Ok(Some(baseline))
}

/// Capture lane changes since `baseline`, ignoring the entries named in `excludes` on both
/// sides, and remove the baseline.
pub async fn diff_bounded_workspace(
    mut baseline: BoundedBaseline,
    merged: &Path,
    excludes: &[String],
) -> IsoResult<Diff> {
    let merged = checked_destination(merged)?;
    let result = compare_trees(&baseline.path, &merged, excludes);
    let cleanup = std::fs::remove_dir_all(&baseline.path);
    match (result, cleanup) {
        (Ok(diff), Ok(())) => {
            baseline.armed = false;
            Ok(diff)
        }
        (Ok(diff), Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            baseline.armed = false;
            Ok(diff)
        }
        (Err(error), _) => Err(error),
        (Ok(_), Err(err)) => Err(IsoError::other(format!(
            "remove bounded diff baseline {}: {err}",
            baseline.path.display()
        ))),
    }
}

fn checked_destination(path: &Path) -> IsoResult<PathBuf> {
    let path = absolutize(path);
    let semantic = semantic_path(&path);
    if std::fs::symlink_metadata(&semantic).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(IsoError::other(format!(
            "refusing bounded symlink destination {}",
            semantic.display()
        )));
    }
    canonicalize_destination(&path)
}

fn compare_trees(lower: &Path, merged: &Path, excludes: &[String]) -> IsoResult<Diff> {
    let left = index_tree(lower, excludes)?;
    let right = index_tree(merged, excludes)?;
    let mut files = Vec::new();
    for (relative, right_meta) in &right {
        match left.get(relative) {
            None => files.push(make_change(merged, relative, ChangeKind::Added, None)?),
            Some(left_meta) => {
                if !same_entry(lower, merged, relative, left_meta, right_meta)? {
                    files.push(make_change(
                        merged,
                        relative,
                        ChangeKind::Modified,
                        Some(lower),
                    )?);
                }
            }
        }
    }
    for relative in left.keys() {
        if !right.contains_key(relative) {
            files.push(make_change(lower, relative, ChangeKind::Removed, None)?);
        }
    }
    files.sort_by(|a: &FileChange, b| a.path.cmp(&b.path));
    Ok(Diff { files })
}

fn index_tree(root: &Path, excludes: &[String]) -> IsoResult<BTreeMap<PathBuf, Metadata>> {
    let mut result = BTreeMap::new();
    walk(root, root, excludes, &mut result)?;
    Ok(result)
}

fn walk(
    root: &Path,
    dir: &Path,
    excludes: &[String],
    result: &mut BTreeMap<PathBuf, Metadata>,
) -> IsoResult<()> {
    let entries = std::fs::read_dir(dir)
        .map_err(|err| IsoError::other(format!("read_dir {}: {err}", dir.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| IsoError::other(format!("dir entry in {}: {err}", dir.display())))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|err| IsoError::other(format!("metadata {}: {err}", path.display())))?;
        let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        if is_excluded(&relative, excludes) {
            continue;
        }
        if meta.file_type().is_symlink() || !meta.is_dir() {
            result.insert(relative, meta);
        } else {
            walk(root, &path, excludes, result)?;
        }
    }
    Ok(())
}

fn same_entry(
    lower: &Path,
    merged: &Path,
    relative: &Path,
    left: &Metadata,
    right: &Metadata,
) -> IsoResult<bool> {
    let left_path = lower.join(relative);
    let right_path = merged.join(relative);
    if left.file_type().is_symlink() || right.file_type().is_symlink() {
        if !(left.file_type().is_symlink() && right.file_type().is_symlink()) {
            return Ok(false);
        }
        let left_target = std::fs::read_link(&left_path)
            .map_err(|err| IsoError::other(format!("read_link {}: {err}", left_path.display())))?;
        let right_target = std::fs::read_link(&right_path)
            .map_err(|err| IsoError::other(format!("read_link {}: {err}", right_path.display())))?;
        return Ok(left_target == right_target);
    }
    if !left.is_file() || !right.is_file() {
        return Ok(left.is_dir() == right.is_dir());
    }
    if left.len() != right.len() {
        return Ok(false);
    }
    same_file_bytes(&left_path, &right_path)
}

fn make_change(
    side: &Path,
    relative: &Path,
    op: ChangeKind,
    peer: Option<&Path>,
) -> IsoResult<FileChange> {
    let path = side.join(relative);
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|err| IsoError::other(format!("metadata {}: {err}", path.display())))?;
    let unrepresentable = FileChange {
        path: relative.to_path_buf(),
        op,
        diff: None,
    };
    if !meta.is_file() {
        return Ok(unrepresentable);
    }
    let Some(primary) = sniffed_read(&path)? else {
        return Ok(unrepresentable);
    };
    let (old_bytes, new_bytes) = match op {
        ChangeKind::Added => (Vec::new(), primary),
        ChangeKind::Removed => (primary, Vec::new()),
        ChangeKind::Modified => {
            let peer_root = peer.expect("modified change requires peer root");
            let peer_path = peer_root.join(relative);
            let peer_meta = std::fs::symlink_metadata(&peer_path).map_err(|err| {
                IsoError::other(format!("metadata {}: {err}", peer_path.display()))
            })?;
            if !peer_meta.is_file() {
                return Ok(unrepresentable);
            }
            let Some(peer_bytes) = sniffed_read(&peer_path)? else {
                return Ok(unrepresentable);
            };
            (peer_bytes, primary)
        }
    };
    let (Ok(old_text), Ok(new_text)) = (
        std::str::from_utf8(&old_bytes),
        std::str::from_utf8(&new_bytes),
    ) else {
        return Ok(unrepresentable);
    };
    Ok(FileChange {
        path: relative.to_path_buf(),
        op,
        diff: Some(render_unified(relative, op, old_text, new_text)),
    })
}

fn render_unified(relative: &Path, op: ChangeKind, old: &str, new: &str) -> String {
    let name = relative.to_string_lossy();
    let (from, to) = match op {
        ChangeKind::Added => (String::from("/dev/null"), format!("b/{name}")),
        ChangeKind::Removed => (format!("a/{name}"), String::from("/dev/null")),
        ChangeKind::Modified => (format!("a/{name}"), format!("b/{name}")),
    };
    use std::fmt::Write as _;
    let mut output = String::new();
    let _ = writeln!(output, "diff --git a/{name} b/{name}");
    match op {
        ChangeKind::Added => {
            let _ = writeln!(output, "new file mode 100644");
        }
        ChangeKind::Removed => {
            let _ = writeln!(output, "deleted file mode 100644");
        }
        ChangeKind::Modified => {}
    }
    let body = similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&from, &to)
        .to_string();
    output.push_str(&body);
    if !output.ends_with('\n') {
        output.push('\n');
    }
    output
}

/// Matches any path component: `target` excludes `target/…` and `src/target/…`
/// but not `src/target.rs`.
fn is_excluded(relative: &Path, excludes: &[String]) -> bool {
    relative.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| excludes.iter().any(|excluded| excluded == name))
    })
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn semantic_path(path: &Path) -> PathBuf {
    path.components().collect()
}

pub fn canonicalize_destination(path: &Path) -> IsoResult<PathBuf> {
    let path = absolutize(path);
    let mut ancestor = path.as_path();
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        let name = ancestor.file_name().ok_or_else(|| {
            IsoError::other(format!(
                "no existing ancestor for destination {}",
                path.display()
            ))
        })?;
        suffix.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            IsoError::other(format!(
                "no existing ancestor for destination {}",
                path.display()
            ))
        })?;
    }
    let mut resolved = std::fs::canonicalize(ancestor).map_err(|err| {
        IsoError::other(format!(
            "canonicalize destination ancestor {}: {err}",
            ancestor.display()
        ))
    })?;
    for component in suffix.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}
