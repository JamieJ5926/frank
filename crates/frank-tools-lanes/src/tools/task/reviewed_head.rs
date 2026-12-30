//! The reviewed head of a landing claim: the claim itself, or the commit below the
//! mechanical commits the gate made after the review.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::brief_check;

/// The commit a reviewer must have read for `sha` to pass: `sha` itself, or the newest commit below
/// it that is not mechanical. The gate makes two kinds of commit after a review, a merge of
/// `trunk` and a rustfmt pass (`fmt_commit`), so the head a reviewer read is the last commit
/// below them. A commit with a change no reviewer saw is not mechanical, so it stays the reviewed
/// head and no reviewer started after it.
pub(super) fn reviewed_head(cwd: &Path, sha: &str, trunk: &str) -> String {
    let mut head = sha.to_owned();
    while let Some(parent) = mechanical_parent(cwd, &head, trunk) {
        head = parent;
    }
    head
}

/// The first parent of `commit` when `commit` is mechanical, else `None`. A mechanical commit adds
/// nothing a reviewer must read: a merge of `trunk` that took no hand-resolved hunk, or a commit
/// whose every changed file is `.rs` text that rustfmt makes of its parent's text.
fn mechanical_parent(cwd: &Path, commit: &str, trunk: &str) -> Option<String> {
    let line = brief_check::git(cwd, &["rev-list", "--parents", "-n1", commit])?;
    let line = String::from_utf8_lossy(&line).into_owned();
    let parents: Vec<&str> = line.split_whitespace().skip(1).collect();
    let (parent, rest) = parents.split_first()?;
    let mechanical = match rest {
        [] => docs_only(cwd, parent, commit) || rustfmt_only(cwd, parent, commit),
        [merged] => merges_trunk_cleanly(cwd, commit, merged, trunk),
        _ => false,
    };
    mechanical.then(|| (*parent).to_owned())
}

/// Whether `commit` merges `merged`, a commit of `trunk`, into its first parent without a hunk
/// the merge wrote itself: `git diff-tree --cc` prints nothing for a clean merge.
fn merges_trunk_cleanly(cwd: &Path, commit: &str, merged: &str, trunk: &str) -> bool {
    brief_check::git(cwd, &["merge-base", "--is-ancestor", merged, trunk])
    .is_some()
        && brief_check::git(cwd, &["diff-tree", "--cc", "--no-commit-id", "-r", commit])
            .is_some_and(|out| out.is_empty())
}

/// Whether `commit` changes at least one file and every changed file is under `docs/`. Prose a
/// reviewer need not re-read keeps an earlier PASS (user request, 2026-12-10).
fn docs_only(cwd: &Path, parent: &str, commit: &str) -> bool {
    brief_check::git(cwd, &["diff", "--name-only", "--no-renames", parent, commit]).is_some_and(
        |out| {
            let out = String::from_utf8_lossy(&out);
            let mut paths = out.lines().peekable();
            paths.peek().is_some() && paths.all(|path| path.starts_with("docs/"))
        },
    )
}

/// Whether `commit` changes only `.rs` files, and rustfmt turns each one's text in `parent` into its
/// text in `commit`. The edition is the workspace's, read from the root manifest at `parent`.
fn rustfmt_only(cwd: &Path, parent: &str, commit: &str) -> bool {
    let Some(changes) = brief_check::git(
        cwd,
        &["diff", "--name-status", "--no-renames", parent, commit],
    ) else {
        return false;
    };
    let Some(manifest) = brief_check::git(cwd, &["show", &format!("{parent}:Cargo.toml")]) else {
        return false;
    };
    let Some(edition) = String::from_utf8_lossy(&manifest)
        .lines()
        .find_map(|line| line.strip_prefix("edition = \"")?.strip_suffix('"'))
        .map(str::to_owned)
    else {
        return false;
    };
    let Some(top) = brief_check::git(cwd, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    let out = String::from_utf8_lossy(&top);
    let top = PathBuf::from(out.strip_suffix('\n').unwrap_or(&out));
    String::from_utf8_lossy(&changes).lines().all(|change| {
        change.strip_prefix("M\t").is_some_and(|path| {
            path.ends_with(".rs") && rustfmt_matches(cwd, &top, parent, commit, path, &edition)
        })
    })
}

/// Whether rustfmt, run in the file's own directory so that directory's rustfmt.toml applies, prints
/// `commit`'s text of `path` for `parent`'s text of it. `path` is repo-relative, so its directory is
/// joined onto `top`, the repo top, not onto `cwd`, which may be a subdirectory of the repo.
fn rustfmt_matches(
    cwd: &Path,
    top: &Path,
    parent: &str,
    commit: &str,
    path: &str,
    edition: &str,
) -> bool {
    let (Some(before), Some(after)) = (
        brief_check::git(cwd, &["show", &format!("{parent}:{path}")]),
        brief_check::git(cwd, &["show", &format!("{commit}:{path}")]),
    ) else {
        return false;
    };
    let dir = top.join(Path::new(path).parent().unwrap_or(Path::new("")));
    let Ok(mut child) = std::process::Command::new("rustfmt")
        .args(["--edition", edition, "--emit", "stdout"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let fed = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(&before).is_ok());
    child
        .wait_with_output()
        .is_ok_and(|out| fed && out.status.success() && out.stdout == after)
}

