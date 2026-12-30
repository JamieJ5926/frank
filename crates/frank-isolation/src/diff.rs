//! Backend-agnostic change capture.
//!
//! Both modes name candidate paths, compare each one between `lower` and
//! `merged`, and produce a [`Diff`] of [`FileChange`] entries for the paths the
//! lane changed:
//!
//! - **Git mode.** When `merged/.git` exists, git names the candidates: the
//!   tracked files that differ from `HEAD` (the empty tree in a repository with
//!   no commits) and the untracked files, in both trees. The parent's own
//!   uncommitted and untracked files are candidates too, and they drop out of
//!   the comparison because the lane left them as they were.
//! - **Plain mode.** Without `.git`, the candidates are the entries of both
//!   trees.
//!
//! A candidate present on one side only is `Added` or `Removed`. A candidate
//! present on both sides is skipped when unchanged: two regular files match on
//! `(size, mtime at second granularity)` or else on their bytes; two symlinks
//! match on their targets. Anything else is `Modified`. Only regular files
//! whose bytes are UTF-8 and have no NUL in the first 8 KiB get diff text.
//! Symlinks, fifos, sockets, and binary or non-UTF-8 files carry `diff: None`.
//! Directories are not entries.
//!
//! A lane that recorded a [`Baseline`] at start is diffed against that record
//! instead of `lower`. A git lane diffs two tree objects, so uncommitted and
//! untracked files the source already had are not changes. A plain lane diffs
//! against a manifest of size, mtime and SHA-256 per entry, so a source change
//! made during the call is not the lane's change.
//!
//! Binary bytes are never materialized in a patch. Callers that need them read
//! `merged` (for `Added`/`Modified`) or `lower` (for `Removed`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, Metadata},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use sha2::{Digest, Sha256};

use tokio::process::Command;

use crate::{IsoError, IsoResult};

/// Captured changes between a `lower` baseline and a `merged` view.
#[derive(Debug, Clone, Default)]
pub struct Diff {
    pub files: Vec<FileChange>,
}

impl Diff {
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Concatenated unified-diff text for every text-representable entry.
    /// Binary entries are skipped; enumerate [`files`](Self::files) and copy
    /// them out-of-band when their contents are needed.
    pub fn unified_text(&self) -> String {
        let mut out = String::new();
        for file in &self.files {
            let Some(diff) = &file.diff else { continue };
            if diff.is_empty() {
                continue;
            }
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(diff);
        }
        out
    }
}

/// One entry in a [`Diff`].
///
/// `path` is relative to `merged`. `diff = None` means the file is binary or
/// otherwise text-unrepresentable; copy its contents from the tree if needed.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: PathBuf,
    pub op: ChangeKind,
    pub diff: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
}

/// Default backend diff: git names the candidates when `merged` is a git tree,
/// the walk does otherwise. Both trees are compared the same way either way.
pub async fn default_diff(lower: &Path, merged: &Path) -> IsoResult<Diff> {
    if is_git_tree(merged).await {
        git_diff(lower, merged).await
    } else {
        walk_diff(lower, merged).await
    }
}

/// What a lane held when it started. A git tree is pinned as a tree object. A tree without git is
/// recorded as a manifest of every file's size, mtime and content hash. Either way a diff taken
/// later shows only what changed in the lane since, not what the source already had or what the
/// source changed meanwhile.
#[derive(Debug, Clone)]
pub struct Baseline(Start);

#[derive(Debug, Clone)]
enum Start {
    Git(String),
    Plain(BTreeMap<PathBuf, Stamp>),
}

/// Records `merged` as it is now. Call it before the lane's work starts.
pub async fn baseline(merged: &Path) -> IsoResult<Baseline> {
    if is_git_tree(merged).await {
        return Ok(Baseline(Start::Git(git_write_tree(merged).await?)));
    }
    let merged = merged.to_path_buf();
    let stamps = tokio::task::spawn_blocking(move || stamp_tree(&merged))
        .await
        .map_err(|err| IsoError::other(format!("baseline join: {err}")))??;
    Ok(Baseline(Start::Plain(stamps)))
}

/// The changes made in `merged` since `since` was recorded. `lower` is the lane's source; a plain
/// tree reads old file text from it only while it still matches the recorded hash.
pub async fn diff_since(lower: &Path, merged: &Path, since: &Baseline) -> IsoResult<Diff> {
    match &since.0 {
        Start::Git(base) => git_diff_since(merged, base).await,
        Start::Plain(stamps) => {
            let (lower, merged, stamps) =
                (lower.to_path_buf(), merged.to_path_buf(), stamps.clone());
            tokio::task::spawn_blocking(move || diff_against_stamps(&lower, &merged, &stamps))
                .await
                .map_err(|err| IsoError::other(format!("diff_since join: {err}")))?
        }
    }
}

async fn is_git_tree(merged: &Path) -> bool {
    tokio::fs::symlink_metadata(merged.join(".git"))
        .await
        .is_ok()
}

// Git mode.

/// Git names the candidates. Each tree contributes its tracked files that
/// differ from its base and its untracked files, so a file the parent dirtied is
/// a candidate and drops out when the lane's copy matches it.
async fn git_diff(lower: &Path, merged: &Path) -> IsoResult<Diff> {
    let mut candidates = BTreeSet::new();
    for tree in [lower, merged] {
        git_candidates(tree, &mut candidates).await?;
    }
    let lower = lower.to_path_buf();
    let merged = merged.to_path_buf();
    tokio::task::spawn_blocking(move || compare_paths(&lower, &merged, &candidates))
        .await
        .map_err(|err| IsoError::other(format!("git_diff join: {err}")))?
}

async fn git_candidates(tree: &Path, out: &mut BTreeSet<PathBuf>) -> IsoResult<()> {
    let base = git_diff_base(tree).await?;
    let tracked = git_run(
        tree,
        &[
            "-c",
            "core.quotepath=off",
            "diff",
            "--name-only",
            "-z",
            &base,
        ],
    )
    .await?;
    let untracked = git_run(
        tree,
        &[
            "-c",
            "core.quotepath=off",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )
    .await?;
    for listing in [tracked, untracked] {
        out.extend(
            listing
                .split(|b| *b == 0)
                .filter(|s| !s.is_empty())
                .map(path_from_bytes),
        );
    }
    Ok(())
}

const GIT_EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// `HEAD`, or the empty tree in a repository with no commits, so a lane copy of a
/// fresh `git init` diffs like an all-added tree instead of failing on an unborn `HEAD`.
async fn git_diff_base(tree: &Path) -> IsoResult<String> {
    let head = git_spawn(tree, &["rev-parse", "--verify", "--quiet", "HEAD"]).await?;
    Ok(if head.status.success() {
        "HEAD".to_owned()
    } else {
        GIT_EMPTY_TREE.to_owned()
    })
}

async fn git_diff_since(merged: &Path, base: &str) -> IsoResult<Diff> {
    let end = git_write_tree(merged).await?;
    let range = |mode: &[&'static str]| {
        let mut args = vec![
            "-c",
            "core.quotepath=off",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
            "diff",
            "--no-color",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        args.extend_from_slice(mode);
        args.extend([base, end.as_str()]);
        args
    };
    let names = git_run(merged, &range(&["--name-status", "-z"])).await?;
    let patch = git_run(merged, &range(&["--patch"])).await?;
    let mut files = git_changes(&names, &patch)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Diff { files })
}

/// Writes the working tree, untracked files included and ignored ones left out, as a tree object
/// and returns its id. It stages into a throwaway copy of the index, so the lane's own index and
/// the status the child sees stay as they were.
async fn git_write_tree(merged: &Path) -> IsoResult<String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let named = format!(
        "frank-iso-index-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let git_path = |name: String| async move {
        let out = git_run(merged, &["rev-parse", "--git-path", &name]).await?;
        let path = String::from_utf8_lossy(&out).trim().to_owned();
        Ok::<_, IsoError>(merged.join(path))
    };
    let scratch = git_path(named).await?;
    let real = git_path("index".to_owned()).await?;
    if real.exists() {
        tokio::fs::copy(&real, &scratch)
            .await
            .map_err(|err| IsoError::other(format!("copy git index: {err}")))?;
    }
    let staged = git_with_index(merged, &scratch, &["add", "-A"]).await;
    let tree = match staged {
        Ok(_) => git_with_index(merged, &scratch, &["write-tree"]).await,
        Err(err) => Err(err),
    };
    let _ = tokio::fs::remove_file(&scratch).await;
    Ok(String::from_utf8_lossy(&tree?).trim().to_owned())
}

async fn git_with_index(cwd: &Path, index: &Path, args: &[&str]) -> IsoResult<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .stdin(std::process::Stdio::null());
    let output = cmd
        .output()
        .await
        .map_err(|err| IsoError::other(format!("spawn git: {err}")))?;
    if !output.status.success() {
        return Err(git_failure(args, &output));
    }
    Ok(output.stdout)
}

async fn git_run(cwd: &Path, args: &[&str]) -> IsoResult<Vec<u8>> {
    let output = git_spawn(cwd, args).await?;
    if !output.status.success() {
        return Err(git_failure(args, &output));
    }
    Ok(output.stdout)
}

fn git_failure(args: &[&str], output: &std::process::Output) -> IsoError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let code = output
        .status
        .code()
        .map_or_else(|| "?".into(), |c| c.to_string());
    IsoError::other(format!("git {} (exit {code}): {stderr}", args.join(" ")))
}

async fn git_spawn(cwd: &Path, args: &[&str]) -> IsoResult<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).args(args);
    cmd.stdin(std::process::Stdio::null());
    cmd.output().await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            IsoError::unavailable("`git` not on PATH; cannot capture diff for git-tracked tree")
        } else {
            IsoError::other(format!("spawn git: {err}"))
        }
    })
}

/// A path from git's `-z` output. Those bytes are the name as stored, so on
/// unix they become the path unchanged, whatever their encoding.
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Pairs `git diff --name-status -z` with the per-file blocks of the patch for the same range.
/// Both list the changed paths in path order, so the nth status is the nth `diff --git` block.
/// A block is kept as the bytes git wrote, so `git apply` reproduces it downstream; one that is
/// binary or not valid UTF-8 carries `diff: None`.
fn git_changes(names: &[u8], patch: &[u8]) -> IsoResult<Vec<FileChange>> {
    let mut fields = names.split(|b| *b == 0).filter(|s| !s.is_empty());
    let mut blocks = patch_blocks(patch).into_iter();
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let path = fields
            .next()
            .ok_or_else(|| IsoError::other("git diff --name-status: status without a path"))?;
        let block = blocks
            .next()
            .ok_or_else(|| IsoError::other("git diff: fewer patch blocks than changed paths"))?;
        let op = match status {
            b"A" => ChangeKind::Added,
            b"D" => ChangeKind::Removed,
            _ => ChangeKind::Modified,
        };
        let binary = block.split(|b| *b == b'\n').any(|line| {
            line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch")
        });
        let diff = if binary {
            None
        } else {
            std::str::from_utf8(block).ok().map(str::to_owned)
        };
        files.push(FileChange {
            path: path_from_bytes(path),
            op,
            diff,
        });
    }
    if blocks.next().is_some() {
        return Err(IsoError::other(
            "git diff: more patch blocks than changed paths",
        ));
    }
    Ok(files)
}

/// The patch cut at each line that starts a `diff --git ` header. A line inside a hunk starts with
/// a space, `+`, `-` or `\`, so it never looks like one.
fn patch_blocks(patch: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut at = 0;
    for line in patch.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(at);
        }
        at += line.len();
    }
    starts.push(patch.len());
    starts.windows(2).map(|w| &patch[w[0]..w[1]]).collect()
}

// Plain mode.

async fn walk_diff(lower: &Path, merged: &Path) -> IsoResult<Diff> {
    let lower = lower.to_path_buf();
    let merged = merged.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut candidates = index_tree(&lower)?;
        candidates.extend(index_tree(&merged)?);
        compare_paths(&lower, &merged, &candidates)
    })
    .await
    .map_err(|err| IsoError::other(format!("walk_diff join: {err}")))?
}

/// Compares every candidate in path order and keeps the ones the lane changed.
fn compare_paths(lower: &Path, merged: &Path, candidates: &BTreeSet<PathBuf>) -> IsoResult<Diff> {
    let mut files = Vec::new();
    for rel in candidates {
        if let Some(change) = compare_entry(lower, merged, rel)? {
            files.push(change);
        }
    }
    Ok(Diff { files })
}

fn metas_equal(a: &Metadata, b: &Metadata) -> bool {
    if a.len() != b.len() {
        return false;
    }
    match (a.modified(), b.modified()) {
        (Ok(ma), Ok(mb)) => systime_eq(ma, mb),
        _ => false,
    }
}

fn systime_eq(a: SystemTime, b: SystemTime) -> bool {
    // Filesystems keep mtime at different resolutions (HFS+ seconds, APFS
    // nanoseconds, FAT two seconds). Comparing whole seconds keeps a
    // metadata-preserving copy that passed through a coarse layer from looking
    // modified.
    let to_secs = |t: SystemTime| {
        t.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    };
    to_secs(a) == to_secs(b)
}

/// Relative paths of every non-directory entry under `root`. Symlinks are
/// entries and are not followed.
fn index_tree(root: &Path) -> IsoResult<BTreeSet<PathBuf>> {
    let mut out = BTreeSet::new();
    if !root.exists() {
        return Ok(out);
    }
    walk(root, root, &mut out)?;
    Ok(out)
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) -> IsoResult<()> {
    let entries = std::fs::read_dir(dir)
        .map_err(|err| IsoError::other(format!("read_dir {}: {err}", dir.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| IsoError::other(format!("dir entry in {}: {err}", dir.display())))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|err| IsoError::other(format!("file type {}: {err}", path.display())))?;
        if file_type.is_dir() {
            walk(root, &path, out)?;
        } else {
            out.insert(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
        }
    }
    Ok(())
}

/// One side of a candidate: its path and its own metadata (a symlink is not
/// followed).
struct Entry {
    path: PathBuf,
    meta: Metadata,
}

impl Entry {
    fn is_file(&self) -> bool {
        self.meta.is_file()
    }

    fn is_symlink(&self) -> bool {
        self.meta.is_symlink()
    }
}

/// The entry at `side/rel`. A missing path, a path whose parent is a file on
/// this side, or a directory is `None`: directories are not entries.
fn entry_at(side: &Path, rel: &Path) -> IsoResult<Option<Entry>> {
    let path = side.join(rel);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_dir() => Ok(None),
        Ok(meta) => Ok(Some(Entry { path, meta })),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(err) => Err(IsoError::other(format!(
            "metadata {}: {err}",
            path.display()
        ))),
    }
}

/// Every entry under `root` keyed by relative path, with its own metadata.
fn index_entries(root: &Path) -> IsoResult<BTreeMap<PathBuf, Entry>> {
    let mut out = BTreeMap::new();
    for rel in index_tree(root)? {
        if let Some(entry) = entry_at(root, &rel)? {
            out.insert(rel, entry);
        }
    }
    Ok(out)
}

/// How `rel` differs between the trees; `None` when the lane left it as it was.
fn compare_entry(lower: &Path, merged: &Path, rel: &Path) -> IsoResult<Option<FileChange>> {
    let old = entry_at(lower, rel)?;
    let new = entry_at(merged, rel)?;
    let op = match (&old, &new) {
        (None, None) => return Ok(None),
        (None, Some(_)) => ChangeKind::Added,
        (Some(_), None) => ChangeKind::Removed,
        (Some(old), Some(new)) => {
            if same_entry(old, new)? {
                return Ok(None);
            }
            ChangeKind::Modified
        }
    };
    let old_bytes = side_bytes(old.as_ref())?;
    let new_bytes = side_bytes(new.as_ref())?;
    Ok(Some(change_from_bytes(
        rel,
        op,
        old_bytes.as_deref(),
        new_bytes.as_deref(),
    )))
}

/// Whether two present entries hold the same thing. Symlinks match on their
/// targets. Regular files match on size and mtime, or else on their bytes. Any
/// other entry matches on size and mtime.
fn same_entry(old: &Entry, new: &Entry) -> IsoResult<bool> {
    match (old.is_symlink(), new.is_symlink()) {
        (true, true) => return Ok(read_link(old)? == read_link(new)?),
        (false, false) => {}
        _ => return Ok(false),
    }
    if metas_equal(&old.meta, &new.meta) {
        return Ok(true);
    }
    if !(old.is_file() && new.is_file()) || old.meta.len() != new.meta.len() {
        return Ok(false);
    }
    same_file_bytes(&old.path, &new.path)
}

/// The bytes one side contributes to a diff. An absent side is empty. `None`
/// marks a side that is not a regular file, so it has no text.
fn side_bytes(side: Option<&Entry>) -> IsoResult<Option<Vec<u8>>> {
    let Some(entry) = side else {
        return Ok(Some(Vec::new()));
    };
    if !entry.is_file() {
        return Ok(None);
    }
    sniffed_read(&entry.path)
}

/// Reads a file for a diff. The first [`BINARY_SNIFF_WINDOW`] bytes are read first, and the rest
/// only when that window has no NUL. `None` means the file is binary, so its rest is never read.
pub(crate) fn sniffed_read(path: &Path) -> IsoResult<Option<Vec<u8>>> {
    let mut file = File::open(path).map_err(|err| read_error(path, err))?;
    let mut head = vec![0u8; BINARY_SNIFF_WINDOW];
    let filled = fill(&mut file, &mut head).map_err(|err| read_error(path, err))?;
    head.truncate(filled);
    if looks_binary(&head) {
        return Ok(None);
    }
    file.read_to_end(&mut head)
        .map_err(|err| read_error(path, err))?;
    Ok(Some(head))
}

/// Whether two regular files hold the same bytes. They are compared one window at a time, and the
/// comparison stops at the first window that differs, so a pair that differs early never reads the
/// rest. Equal files are read to the end, because no window proves that they match.
pub(crate) fn same_file_bytes(left: &Path, right: &Path) -> IsoResult<bool> {
    let mut left_file = File::open(left).map_err(|err| read_error(left, err))?;
    let mut right_file = File::open(right).map_err(|err| read_error(right, err))?;
    let mut left_buf = vec![0u8; BINARY_SNIFF_WINDOW];
    let mut right_buf = vec![0u8; BINARY_SNIFF_WINDOW];
    loop {
        let n = fill(&mut left_file, &mut left_buf).map_err(|err| read_error(left, err))?;
        let m = fill(&mut right_file, &mut right_buf).map_err(|err| read_error(right, err))?;
        if n != m || left_buf[..n] != right_buf[..m] {
            return Ok(false);
        }
        if n < BINARY_SNIFF_WINDOW {
            return Ok(true);
        }
    }
}

/// Reads into `buf` until it is full or the file ends, so a short read never splits a window.
fn fill(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn read_error(path: &Path, err: std::io::Error) -> IsoError {
    IsoError::other(format!("read {}: {err}", path.display()))
}

fn read_link(entry: &Entry) -> IsoResult<PathBuf> {
    std::fs::read_link(&entry.path)
        .map_err(|err| IsoError::other(format!("read_link {}: {err}", entry.path.display())))
}

/// A [`FileChange`] from the bytes on each side. `None` on either side means that side has no
/// text to show, so the entry carries no diff.
fn change_from_bytes(
    rel: &Path,
    op: ChangeKind,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
) -> FileChange {
    let text = || {
        let (old, new) = (old?, new?);
        if looks_binary(old) || looks_binary(new) {
            return None;
        }
        let (old, new) = (
            std::str::from_utf8(old).ok()?,
            std::str::from_utf8(new).ok()?,
        );
        Some(render_unified(rel, op, old, new))
    };
    FileChange {
        path: rel.to_path_buf(),
        op,
        diff: text(),
    }
}

fn render_unified(rel: &Path, op: ChangeKind, old: &str, new: &str) -> String {
    let rel_str = rel.to_string_lossy();
    let (from_label, to_label) = match op {
        ChangeKind::Added => (String::from("/dev/null"), format!("b/{rel_str}")),
        ChangeKind::Removed => (format!("a/{rel_str}"), String::from("/dev/null")),
        ChangeKind::Modified => (format!("a/{rel_str}"), format!("b/{rel_str}")),
    };
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "diff --git a/{rel_str} b/{rel_str}");
    match op {
        ChangeKind::Added => {
            let _ = writeln!(out, "new file mode 100644");
        }
        ChangeKind::Removed => {
            let _ = writeln!(out, "deleted file mode 100644");
        }
        ChangeKind::Modified => {}
    }
    let body = similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&from_label, &to_label)
        .to_string();
    out.push_str(&body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// How much of each side the binary test reads: the first 8 KiB.
///
/// This is the sniff window the module doc promises ("no NUL in the first 8 KiB"). It is one
/// page of a file, which is past the header of every text format a lane reports on, and it keeps
/// the test from reading a whole multi-megabyte file to learn it has no diff text.
pub const BINARY_SNIFF_WINDOW: usize = 8 * 1024;

/// Whether a side has no diff text: a NUL anywhere in its first [`BINARY_SNIFF_WINDOW`] bytes.
///
/// This is the one binary test in `crate`, so the plain diff, the bounded workspace and
/// the ssh comparison cannot disagree about which files carry a patch.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_SNIFF_WINDOW).any(|&b| b == 0)
}

/// What one file in a plain lane looked like at the start. `hash` is the SHA-256 of the file, or
/// of the link target for a symlink, or of the kind name for a socket, FIFO or device.
#[derive(Debug, Clone)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    symlink: bool,
    special: bool,
    hash: [u8; 32],
}

impl Stamp {
    fn of(path: &Path, meta: &Metadata) -> IsoResult<Self> {
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            symlink: meta.is_symlink(),
            special: !meta.is_symlink() && !meta.is_file(),
            hash: content_hash(path, meta)?,
        })
    }

    /// Same size and exact mtime as at the start, so the file is taken as untouched without
    /// reading it again.
    fn same_metadata(&self, meta: &Metadata) -> bool {
        self.len == meta.len()
            && self.symlink == meta.is_symlink()
            && self.modified.is_some()
            && self.modified == meta.modified().ok()
    }
}

/// Hash of what a path holds without opening anything but a regular file. A symlink hashes its
/// target. A socket, FIFO or device hashes its type name, since opening a FIFO blocks and a
/// socket cannot be opened.
fn content_hash(path: &Path, meta: &Metadata) -> IsoResult<[u8; 32]> {
    let read_err = |err: std::io::Error| IsoError::other(format!("read {}: {err}", path.display()));
    let mut hasher = Sha256::new();
    if meta.is_symlink() {
        let target = std::fs::read_link(path).map_err(read_err)?;
        hasher.update(target.as_os_str().as_encoded_bytes());
    } else if meta.is_file() {
        let mut file = std::fs::File::open(path).map_err(read_err)?;
        std::io::copy(&mut file, &mut hasher).map_err(read_err)?;
    } else {
        hasher.update(special_kind(meta).as_bytes());
    }
    Ok(hasher.finalize().into())
}

fn special_kind(meta: &Metadata) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let ty = meta.file_type();
        if ty.is_socket() {
            return "socket";
        }
        if ty.is_fifo() {
            return "fifo";
        }
        if ty.is_block_device() {
            return "block-device";
        }
        if ty.is_char_device() {
            return "char-device";
        }
    }
    "special"
}

fn stamp_tree(root: &Path) -> IsoResult<BTreeMap<PathBuf, Stamp>> {
    index_entries(root)?
        .into_iter()
        .map(|(rel, entry)| Ok((rel, Stamp::of(&entry.path, &entry.meta)?)))
        .collect()
}

/// The changes in `merged` since `stamps` were taken from it. A file's old text comes from `lower`
/// while `lower` still holds the bytes the stamp hashed; when the source has since changed that
/// file, the entry carries no diff text.
fn diff_against_stamps(
    lower: &Path,
    merged: &Path,
    stamps: &BTreeMap<PathBuf, Stamp>,
) -> IsoResult<Diff> {
    let now = index_entries(merged)?;
    let mut files = Vec::new();
    for (rel, entry) in &now {
        let (op, old) = match stamps.get(rel) {
            None => (ChangeKind::Added, Some(Vec::new())),
            Some(stamp) => {
                if stamp.same_metadata(&entry.meta)
                    || stamp.hash == content_hash(&entry.path, &entry.meta)?
                {
                    continue;
                }
                (ChangeKind::Modified, stamped_bytes(lower, rel, stamp))
            }
        };
        let new = side_bytes(Some(entry))?;
        files.push(change_from_bytes(rel, op, old.as_deref(), new.as_deref()));
    }
    for (rel, stamp) in stamps {
        if !now.contains_key(rel) {
            let old = stamped_bytes(lower, rel, stamp);
            files.push(change_from_bytes(
                rel,
                ChangeKind::Removed,
                old.as_deref(),
                Some(&[]),
            ));
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Diff { files })
}

/// The bytes `lower` holds at `rel` if they are the ones `stamp` hashed. A path that is not a
/// regular file in `lower` is never opened, so a FIFO or device that replaced it cannot block.
fn stamped_bytes(lower: &Path, rel: &Path, stamp: &Stamp) -> Option<Vec<u8>> {
    if stamp.symlink || stamp.special {
        return None;
    }
    let path = lower.join(rel);
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    (<[u8; 32]>::from(Sha256::digest(&bytes)) == stamp.hash).then_some(bytes)
}
