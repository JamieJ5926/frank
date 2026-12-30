//! The paths under a writable root that git or Frank later runs outside the sandbox: git hooks and
//! config, and the project's Frank settings and hooks. One list, applied by the Seatbelt profile,
//! the bubblewrap argv and the `write`/`edit` check.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use frank_fs::path_utils::resolve_existing_prefix;

use super::write_scope::resolved_target;
use super::{Sandbox, regex_escape, sb_literal};

/// Git dir files that name commands or the directory git reads them from.
const GIT_FILES: [&str; 3] = ["config", "config.worktree", "commondir"];
/// The same in a linked worktree's admin dir, `<git dir>/worktrees/<name>`.
const ADMIN_FILES: [&str; 2] = ["commondir", "config.worktree"];
/// Entries of a project's `.frank` that Frank acts on.
const FRANK_ENTRIES: [&str; 7] = [
    "settings.toml",
    "mcp.json",
    "deny.toml",
    "approvals",
    "extensions",
    "hooks",
    "roles",
];
/// frank-agent's hook event directories; a root `hooks/` loads only when `.frank` exists.
const HOOK_EVENTS: [&str; 5] = ["session-start", "user-prompt-submit", "pre", "post", "stop"];
/// Names per admin-dir regex: many literal filters slow `sandbox-exec`, and one huge regex fails to parse.
const NAMES_PER_REGEX: usize = 32;

#[derive(Default)]
pub(super) struct Protected {
    /// Refused with everything under them.
    trees: Vec<PathBuf>,
    /// Refused themselves (created, moved, replaced or written), not their children.
    literals: Vec<PathBuf>,
    /// Git dirs, which get a `hooks` directory under bubblewrap.
    git_dirs: Vec<PathBuf>,
    /// The `.frank` directories, bound read-only whole under bubblewrap.
    frank_dirs: Vec<PathBuf>,
    /// Each `<git dir>/worktrees` and the admin dir names it holds now; a new one stays creatable.
    worktrees: Vec<(PathBuf, Vec<OsString>)>,
}

/// The git dirs `root` holds or names: `.git`, the root itself, or where a `.git` pointer file leads.
fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        found.push(dot_git);
    } else if let Ok(text) = std::fs::read_to_string(&dot_git)
        && let Some(named) = text.trim().strip_prefix("gitdir:")
    {
        let dir = resolve_existing_prefix(&root.join(named.trim()));
        if dir.join("config").is_file() {
            found.push(dir);
        }
    }
    if root.join("HEAD").is_file() && root.join("config").is_file() {
        found.push(root.to_path_buf());
    }
    found
}

/// Adds where each path really leads, a dangling link's target too.
fn add_real_paths(paths: &mut Vec<PathBuf>) {
    let real: Vec<PathBuf> = paths
        .iter()
        .filter_map(|path| Some(resolve_existing_prefix(path)).filter(|real| real != path))
        .collect();
    paths.extend(real);
}

/// Whether `path` is `base` or below it, ignoring ASCII case as APFS does.
pub(super) fn under(path: &Path, base: &Path) -> bool {
    let mut parts = path.components();
    base.components().all(|base| {
        parts
            .next()
            .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(base.as_os_str()))
    })
}

fn same(path: &Path, other: &Path) -> bool {
    under(path, other) && path.components().count() == other.components().count()
}

fn expressible(path: &Path) -> Result<&str> {
    sb_literal(path).ok_or_else(|| {
        anyhow!(
            "sandbox: a protected path cannot be expressed in a Seatbelt profile: {}",
            path.display()
        )
    })
}

impl Protected {
    pub(super) fn new<'a>(roots: impl Iterator<Item = &'a PathBuf>) -> Self {
        let mut list = Self::default();
        for root in roots {
            for dir in git_dirs(root) {
                if !list.git_dirs.contains(&dir) {
                    list.git_dirs.push(dir);
                }
            }
            let frank = root.join(".frank");
            list.trees
                .extend(FRANK_ENTRIES.iter().map(|name| frank.join(name)));
            if frank.is_dir() {
                let hooks = root.join("hooks");
                list.trees
                    .extend(HOOK_EVENTS.iter().map(|event| hooks.join(event)));
                list.literals.push(hooks);
                list.frank_dirs.push(resolve_existing_prefix(&frank));
            }
            list.literals.push(root.join(".git"));
            list.literals.push(frank);
        }
        for dir in &list.git_dirs {
            list.trees.push(dir.join("hooks"));
            list.literals.push(dir.clone());
            list.literals
                .extend(GIT_FILES.iter().map(|name| dir.join(name)));
            let worktrees = dir.join("worktrees");
            let Ok(entries) = std::fs::read_dir(&worktrees) else {
                continue;
            };
            let mut names: Vec<OsString> =
                entries.flatten().map(|entry| entry.file_name()).collect();
            if !names.is_empty() {
                names.sort();
                list.worktrees.push((worktrees, names));
            }
        }
        add_real_paths(&mut list.trees);
        add_real_paths(&mut list.literals);
        list
    }

    /// Appends the deny rules. They must follow every allow: the last matching rule wins.
    pub(super) fn deny_sbpl(&self, profile: &mut String) -> Result<()> {
        if !self.trees.is_empty() || !self.literals.is_empty() {
            profile.push_str("(deny file-write*");
            for (filter, paths) in [("subpath", &self.trees), ("literal", &self.literals)] {
                for path in paths {
                    let path = expressible(path)?;
                    profile.push_str(&format!(" ({filter} \"{path}\")"));
                }
            }
            profile.push_str(")\n");
        }
        for (dir, names) in &self.worktrees {
            let dir = expressible(dir)?;
            // Moving `worktrees` aside would take the admin files out of the rules below. `git
            // worktree remove` ignores a failed rmdir of it.
            profile.push_str(&format!("(deny file-write-unlink (literal \"{dir}\"))\n"));
            let dir = regex_escape(dir);
            for chunk in names.chunks(NAMES_PER_REGEX) {
                let mut alternatives = Vec::with_capacity(chunk.len());
                for name in chunk {
                    let Some(name) = name.to_str() else {
                        bail!(
                            "sandbox: a worktree name is not UTF-8: {}",
                            name.to_string_lossy()
                        );
                    };
                    // A quote or newline would end the rule; any one character stands for it.
                    alternatives.push(regex_escape(name).replace(['"', '\n', '\r', '\0'], "."));
                }
                let names = alternatives.join("|");
                profile.push_str(&format!(
                    "(deny file-write-create (regex #\"^{dir}/({names})(/(commondir|config\\.worktree))?$\"))\n"
                ));
                profile.push_str(&format!(
                    "(deny file-write-data (regex #\"^{dir}/({names})/(commondir|config\\.worktree)$\"))\n"
                ));
            }
        }
        Ok(())
    }

    /// Appends the binds, which must follow every writable bind: a later bind wins. A missing path
    /// cannot be bound, so it stays creatable. Only a path under `writable` is bound writable.
    pub(super) fn bind_bwrap(&self, writable: &[&PathBuf], argv: &mut Vec<OsString>) -> Result<()> {
        let is_writable = |path: &Path| writable.iter().any(|root| path.starts_with(root));
        for dir in self.git_dirs.iter().filter(|dir| is_writable(dir)) {
            let hooks = dir.join("hooks");
            if std::fs::symlink_metadata(&hooks).is_err() {
                std::fs::create_dir(&hooks).map_err(|error| {
                    anyhow!("sandbox: cannot create {}: {error}", hooks.display())
                })?;
            }
        }
        // A mount point cannot be renamed, so these keep their names; sorted, parents come first.
        let mut pinned = BTreeSet::new();
        let mut read_only = BTreeSet::new();
        for path in &self.literals {
            let Ok(real) = path.canonicalize() else {
                continue;
            };
            if real.is_dir() && !self.frank_dirs.contains(&real) {
                pinned.insert(real);
            } else {
                read_only.insert(real);
            }
        }
        read_only.extend(
            self.trees
                .iter()
                .filter_map(|path| path.canonicalize().ok()),
        );
        for (dir, names) in &self.worktrees {
            pinned.insert(dir.clone());
            for name in names {
                let admin = dir.join(name);
                for file in ADMIN_FILES {
                    if let Ok(real) = admin.join(file).canonicalize() {
                        pinned.insert(admin.clone());
                        read_only.insert(real);
                    }
                }
            }
        }
        for path in pinned.iter().filter(|path| is_writable(path)) {
            argv.extend(["--bind".into(), path.into(), path.into()]);
        }
        for path in &read_only {
            argv.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
        Ok(())
    }

    fn refuses(&self, target: &Path) -> bool {
        self.trees.iter().any(|tree| under(target, tree))
            // Writing below a missing literal would create it.
            || self
                .literals
                .iter()
                .any(|path| same(target, path) || (!path.is_dir() && under(target, path)))
            || self.worktrees.iter().any(|(dir, names)| {
                ADMIN_FILES.iter().any(|file| {
                    target.file_name().is_some_and(|name| name.eq_ignore_ascii_case(OsStr::new(file)))
                        && names.iter().any(|name| same(target, &dir.join(name).join(file)))
                })
            })
    }
}

impl Sandbox {
    /// Refuses a `write` or `edit` of a protected path, judged on the path to be written and on
    /// where `rel` resolves, so a symlink cannot reach one.
    pub(super) fn refuse_protected(&self, rel: &str, path: &Path) -> Result<()> {
        let protected = Protected::new(
            self.write_roots
                .iter()
                .chain(&self.file_only_roots)
                .chain(self.write_scope.iter().flatten()),
        );
        let resolved = resolved_target(&self.root, rel)?;
        for target in [path, &resolved] {
            if protected.refuses(target) {
                bail!(
                    "{} is protected by the sandbox: git or Frank runs it outside the sandbox",
                    target.display()
                );
            }
        }
        Ok(())
    }
}
