//! The project a lane belongs to, read from the filesystem (an earlier issue).
//!
//! A lane row names its project so `frank lane list` and `frank status` can tell one project's
//! lanes from another's. The project is the main checkout, not a linked worktree, so every lane of
//! one repository groups together. This is pure `std::fs`, with no `git` subprocess: the daemon
//! calls it on its event loop, and forking git there would block every client.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// The main checkout's root for `dir`. Walks up from `dir` to the first ancestor holding `.git`.
/// A `.git` directory is the common git dir itself. A `.git` file holds `gitdir: <path>` for a
/// linked worktree, and that gitdir's `commondir` file names the common dir. When the common dir
/// is named `.git` its parent is the main checkout; otherwise the ancestor holding the `.git` file
/// is returned. With no `.git` on any ancestor, the canonical `dir` is returned.
pub fn project_root(dir: &Path) -> PathBuf {
    let canonical = resolved(dir);
    for ancestor in canonical.ancestors() {
        let dot_git = frank_fs::git_worktree::dot_git(ancestor);
        if dot_git.is_dir() {
            return common_root(&dot_git, ancestor);
        }
        if let Ok(text) = fs::read_to_string(&dot_git) {
            let Some(gitdir) = text.strip_prefix("gitdir:") else {
                return ancestor.to_path_buf();
            };
            let gitdir = ancestor.join(gitdir.trim());
            let common = fs::read_to_string(gitdir.join("commondir"))
                .map(|text| gitdir.join(text.trim()))
                .unwrap_or(gitdir);
            return common_root(&common, ancestor);
        }
    }
    canonical
}

/// `dir` with its symlinks resolved. A `dir` that is gone resolves its nearest existing ancestor and
/// appends the missing tail as written, so a deleted path still names the same place its rows do.
fn resolved(dir: &Path) -> PathBuf {
    if let Ok(path) = dir.canonicalize() {
        return path;
    }
    let absolute = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    for ancestor in absolute.ancestors().skip(1) {
        if let Ok(real) = ancestor.canonicalize() {
            return match absolute.strip_prefix(ancestor) {
                Ok(tail) => real.join(tail),
                Err(_) => absolute,
            };
        }
    }
    absolute
}

/// The checkout a common git dir belongs to: its parent when it is a `.git`, else `ancestor`.
fn common_root(common: &Path, ancestor: &Path) -> PathBuf {
    let normalized = normalize(common);
    if normalized.file_name().is_some_and(|name| name == ".git")
        && let Some(parent) = normalized.parent()
    {
        return parent.to_path_buf();
    }
    ancestor.to_path_buf()
}

/// `path` with its `.` and `..` parts resolved lexically, so a relative `commondir` such as
/// `../..` yields the real checkout path.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}
