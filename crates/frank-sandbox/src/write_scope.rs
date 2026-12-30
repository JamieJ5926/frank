//! The seat's write scope: a write is confined to the directories the seat's `write(glob)` entry
//! names, with symlinks resolved. A refusal names the scope, the allowed roots and the nearest one.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use frank_fs::path_utils::{expand_path, lexical_normalize, resolve_existing_prefix};

use super::{MainCheckout, Sandbox, SandboxMode, sb_literal};

/// The entry git keeps at a checkout root: the git dir, or in a linked worktree the file naming it.
const DOT_GIT: &str = ".git";

/// The common git dir of the linked worktree `root`: its `.git` file names the worktree's admin dir
/// (`gitdir:`), and that dir's `commondir` file names the common dir, relative to it. `None` for a
/// main checkout (a `.git` directory), a root with no `.git` file, or a link that does not resolve.
fn linked_git_common_dir(root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(root.join(DOT_GIT)).ok()?;
    let gitdir = root.join(text.trim().strip_prefix("gitdir:")?.trim()).canonicalize().ok()?;
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = gitdir.join(common.trim()).canonicalize().ok()?;
    // A real linked worktree's admin dir is `<common>/worktrees/<name>` and its `gitdir` file names
    // this worktree's `.git`. A lane can write its own `.git`, so a `.git` naming another repo's admin
    // dir fails the back-pointer and grants nothing.
    let back = std::fs::read_to_string(gitdir.join("gitdir")).ok()?;
    let back = PathBuf::from(back.trim()).canonicalize().ok()?;
    (gitdir.parent()? == common.join("worktrees") && back == root.canonicalize().ok()?.join(DOT_GIT))
        .then_some(common)
}

/// The worktree root and the main checkout root of the linked worktree `cwd` is in, both canonical. The
/// worktree is the nearest ancestor of `cwd` with a `.git` entry; the main checkout is the parent of its
/// common git dir when that is a `.git` directory. `None` when `cwd` is in no such linked worktree.
pub fn linked_worktree_roots(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let worktree = cwd.ancestors().find(|dir| dir.join(DOT_GIT).exists())?;
    let common = linked_git_common_dir(worktree)?;
    if common.file_name() != Some(OsStr::new(DOT_GIT)) {
        return None;
    }
    let main_root = common.parent()?;
    Some((worktree.canonicalize().ok()?, main_root.canonicalize().ok()?))
}

/// The git common dir of the checkout `dir` is in: the `.git` directory of the nearest ancestor that is a main checkout,
/// or the common dir of the nearest linked worktree (see [`linked_git_common_dir`]). `None` when `dir` is in no checkout,
/// or when `dir` cannot be canonicalized: its real path, with links followed and `..` taken after them, decides the checkout.
fn checkout_common_dir(dir: &Path) -> Option<PathBuf> {
    let real = dir.canonicalize().ok()?;
    let root = real.ancestors().find(|dir| dir.join(DOT_GIT).exists())?;
    let dot_git = root.join(DOT_GIT);
    if dot_git.is_dir() {
        return dot_git.canonicalize().ok();
    }
    linked_git_common_dir(root)
}

/// Whether `a` and `b` are checkouts of one git repository: a main checkout and its linked worktrees, each read from any
/// folder inside it. False when either is in no checkout.
pub fn same_git_repository(a: &Path, b: &Path) -> bool {
    matches!((checkout_common_dir(a), checkout_common_dir(b)), (Some(x), Some(y)) if x == y)
}

/// `root` canonicalized, refused unless it is a directory the profile can name.
fn expressible_dir(root: &Path) -> Result<PathBuf> {
    let path = root
        .canonicalize()
        .map_err(|error| anyhow::anyhow!("sandbox write root {}: {error}", root.display()))?;
    if !path.is_dir() || sb_literal(&path).is_none() {
        bail!(
            "sandbox write root {} is not an expressible directory",
            root.display()
        );
    }
    Ok(path)
}

impl Sandbox {
    /// Grants writes to the common git dir of the linked worktree `root`, so `git fetch` and
    /// `git worktree` work from it (they write `.git/worktrees/<name>` and the shared refs). Only that
    /// one directory is added, with no socket rules; a root that is not a linked worktree adds nothing.
    pub fn with_git_common_dir(mut self, root: &Path) -> Self {
        if let Some(common) = linked_git_common_dir(root).filter(|dir| sb_literal(dir).is_some()) {
            self.file_only_roots.push(common);
        }
        self
    }

    /// Refuses a write into the main checkout from a lane whose cwd is inside a linked worktree.
    pub fn with_main_checkout_refused(mut self, cwd: &Path) -> Self {
        if let Some((worktree_root, main_root)) = linked_worktree_roots(cwd) {
            self.main_checkout = Some(MainCheckout {
                main_root,
                worktree_root,
            });
        }
        self
    }

    pub fn with_write_roots(mut self, roots: &[String]) -> Result<Self> {
        if !matches!(
            self.mode,
            SandboxMode::WorkspaceWrite | SandboxMode::Bubblewrap
        ) {
            return Ok(self);
        }
        for configured in roots {
            let path = expand_path(configured)?;
            let path =
                self.root.join(path).canonicalize().map_err(|error| {
                    anyhow::anyhow!("sandbox.writeRoots {configured:?}: {error}")
                })?;
            if !path.is_dir() || sb_literal(&path).is_none() {
                bail!("sandbox.writeRoots {configured:?} is not an expressible directory");
            }
            if !self.write_roots.contains(&path) {
                self.write_roots.push(path);
            }
        }
        Ok(self)
    }

    /// Adds the lane's own folder as a write root in the workspace-write and bubblewrap modes
    /// when it exists as an expressible directory. A folder that does not exist yet adds nothing,
    /// so a run whose lane folder is not on disk still builds.
    pub fn with_lane_write_root(mut self, root: &Path) -> Self {
        if !matches!(
            self.mode,
            SandboxMode::WorkspaceWrite | SandboxMode::Bubblewrap
        ) || !root.is_dir()
        {
            return self;
        }
        if let Ok(path) = root.canonicalize()
            && path.is_dir()
            && sb_literal(&path).is_some()
            && !self.write_roots.contains(&path)
        {
            self.write_roots.push(path);
        }
        self
    }

    /// Replaces the write roots with exactly `roots`. Unlike `with_write_roots` this adds nothing
    /// to them: the command's working directory is writable only when it is listed. Each root must
    /// exist as a directory that the profile can name.
    pub fn with_exact_write_roots(mut self, roots: &[PathBuf]) -> Result<Self> {
        let mut write_roots = Vec::with_capacity(roots.len());
        for root in roots {
            write_roots.push(expressible_dir(root)?);
        }
        self.write_roots = write_roots;
        self.exact_roots = true;
        Ok(self)
    }

    /// Adds `roots` as writable directories that get no unix-socket rules, so a root such as the
    /// darwin user temp dir takes writes without letting the seat bind sockets across it. Each root
    /// must exist as a directory that the profile can name.
    pub fn with_file_write_roots(mut self, roots: &[PathBuf]) -> Result<Self> {
        for root in roots {
            self.file_only_roots.push(expressible_dir(root)?);
        }
        Ok(self)
    }

    /// `with_file_write_roots` for a temp dir Frank also stages code and sockets in: under
    /// Seatbelt, a top-level entry named `frank-*` or `frank_*` stays refused unless another grant
    /// covers it.
    pub fn with_temp_write_roots(mut self, roots: &[PathBuf]) -> Result<Self> {
        for root in roots {
            self.temp_roots.push(expressible_dir(root)?);
        }
        Ok(self)
    }

    /// Lets `check_scope` accept a scratch write in the temp folder that the shell's temp exception
    /// already allows, using the shared predicate over its spelled and physical paths.
    pub fn with_temp_scratch(mut self, predicate: fn(&str, &str) -> bool) -> Self {
        self.temp_scratch = Some(predicate);
        self
    }

    /// Confines `check_write` to these directories, each canonicalized; `None` lifts the confinement.
    pub fn with_write_scope(mut self, scope: Option<Vec<PathBuf>>) -> Self {
        self.write_scope = scope.map(|roots| {
            roots.iter().map(|root| resolve_existing_prefix(root)).collect()
        });
        self
    }

    /// Refuses a write whose target, symlinks resolved, lies under none of the seat's scope roots,
    /// unless the shared temp-folder predicate allows its spelled and physical paths. Returns `true`
    /// when a scope root matched, `false` when only the temp-folder predicate allowed it, so the
    /// caller still applies the main-checkout refusal to a temp-hosted checkout.
    /// The refusal names the scope, the allowed roots and the nearest allowed path.
    pub(super) fn check_scope(&self, scope: &[PathBuf], rel: &str) -> Result<bool> {
        let target = resolved_target(&self.root, rel)?;
        if scope.iter().any(|root| target.starts_with(root)) {
            return Ok(true);
        }
        if let Some(in_temp_scratch) = self.temp_scratch {
            let expanded = expand_path(rel)?;
            let spelled = lexical_normalize(&if expanded.is_absolute() {
                expanded
            } else {
                self.root.join(expanded)
            });
            if in_temp_scratch(&spelled.to_string_lossy(), &target.to_string_lossy()) {
                return Ok(false);
            }
        }
        let shared = |root: &&PathBuf| {
            root.components()
                .zip(target.components())
                .take_while(|(a, b)| a == b)
                .count()
        };
        let nearest = scope
            .iter()
            .max_by_key(shared)
            .map_or_else(String::new, |root| root.display().to_string());
        let roots = scope
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "path is outside the write scope: {rel}; allowed scope roots: [{roots}]; nearest allowed path: {nearest}"
        )
    }

    /// Refuses a write into the main checkout from a lane whose cwd is a linked worktree, judged on
    /// the same resolved target `check_scope` uses.
    pub(super) fn check_main_checkout(&self, rel: &str) -> Result<()> {
        let Some(checkout) = &self.main_checkout else {
            return Ok(());
        };
        let target = resolved_target(&self.root, rel)?;
        if let Ok(relative) = target.strip_prefix(&checkout.main_root)
            && !target.starts_with(&checkout.worktree_root)
        {
            bail!(
                "{} is in the main checkout {}, which this lane may not write; write {} in its own worktree instead",
                target.display(),
                checkout.main_root.display(),
                checkout.worktree_root.join(relative).display(),
            );
        }
        Ok(())
    }
}

/// The write target `rel` names from `root`: expanded, joined onto `root` when relative, lexically
/// normalized and its existing prefix canonicalized.
pub(super) fn resolved_target(root: &Path, rel: &str) -> Result<PathBuf> {
    let expanded = expand_path(rel)?;
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    Ok(resolve_existing_prefix(&lexical_normalize(&joined)))
}

