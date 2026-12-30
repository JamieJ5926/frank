//! Recognising a linked git worktree from what is on disk, without asking git.

use std::fs;
use std::path::{Path, PathBuf};

const DOT_GIT: &str = ".git";

/// The `.git` entry of a directory: a file in a linked worktree, a directory in a checkout.
pub fn dot_git(dir: &Path) -> PathBuf {
    dir.join(DOT_GIT)
}

/// A linked worktree and the checkout it was made from.
pub struct LinkedWorktree {
    /// The worktree's root: the directory holding the `.git` file.
    pub root: PathBuf,
    /// The main checkout's root.
    pub main: PathBuf,
}

/// The linked worktree `cwd` is in, when the two sides of git's registration name each other. Git
/// is never asked, and no environment variable is read: git's toplevel, common dir and
/// `core.worktree` come from config that the directory's own content can write, so git can name a
/// trusted lane for a directory that is not that lane. Instead the nearest ancestor-or-self of `cwd`
/// with a `.git` entry decides. A directory there is a main checkout and is not linked, and so is
/// anything but a regular file, a symlink included. The regular file must read `gitdir: <admin dir>`,
/// the admin dir must be `<checkout>/.git/worktrees/<name>` under a real `.git` directory, and that
/// admin dir's `gitdir` must name this `.git` file back. Only the checkout's own git writes its admin
/// dir, so that back-pointer is the proof. `cwd` is canonical, so its ancestors are real directories.
pub fn linked_worktree(cwd: &Path) -> Option<LinkedWorktree> {
    let dir = cwd
        .ancestors()
        .find(|dir| dot_git(dir).symlink_metadata().is_ok())?;
    let dot_git = dot_git(dir);
    if !dot_git.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let gitfile = fs::read_to_string(&dot_git).ok()?;
    let target = gitfile.trim_end().strip_prefix("gitdir: ")?;
    let admin = fs::canonicalize(dir.join(target)).ok()?;
    let worktrees = admin.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees"
        || common.file_name()? != DOT_GIT
        || !common.symlink_metadata().ok()?.is_dir()
    {
        return None;
    }
    // A relative back-pointer is relative to the admin dir that holds it.
    let back = fs::read_to_string(admin.join("gitdir")).ok()?;
    let named = fs::canonicalize(admin.join(back.trim())).ok()?;
    if named != fs::canonicalize(&dot_git).ok()? {
        return None;
    }
    Some(LinkedWorktree {
        root: dir.to_path_buf(),
        main: common.parent()?.to_path_buf(),
    })
}
