use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use frank_types::hook::HookEvent;

use super::matcher::Matcher;

/// The directory under a root that holds hook files, and the event each subdirectory feeds.
const EVENT_DIRS: [(&str, HookEvent); 5] = [
    ("session-start", HookEvent::SessionStart),
    ("user-prompt-submit", HookEvent::UserPromptSubmit),
    ("pre", HookEvent::PreToolUse),
    ("post", HookEvent::PostToolUse),
    ("stop", HookEvent::Stop),
];

/// The file that lists disabled hooks, under a root.
pub const DISABLED_FILE: &str = "hooks-disabled.txt";

/// The directory under a hook root whose event directories hold the hook files.
pub const HOOKS_DIR: &str = "hooks";

/// A hook file found under a root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHook {
    /// The file's basename, the name `hooks-disabled.txt` uses.
    pub name: String,
    pub path: PathBuf,
    /// `PreToolUse` under `hooks/pre`, `PostToolUse` under `hooks/post`.
    pub event: HookEvent,
    /// Built from the name without its extension.
    pub matcher: Matcher,
}

/// The hook files under the lifecycle and tool event directories. Each subdirectory is sorted by
/// name, and entries are visited in event order. Hidden entries and directories are skipped.
pub fn discover_in(root: &Path) -> Vec<DiscoveredHook> {
    let mut found = Vec::new();
    for (dir, event) in EVENT_DIRS {
        let Ok(entries) = fs::read_dir(root.join(HOOKS_DIR).join(dir)) else {
            continue;
        };
        let mut names: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let name = entry.file_name().into_string().ok()?;
                (!name.starts_with('.') && path.is_file()).then_some((name, path))
            })
            .collect();
        names.sort();
        found.extend(names.into_iter().map(|(name, path)| DiscoveredHook {
            matcher: Matcher::from_file_name(&name),
            name,
            path,
            event,
        }));
    }
    found
}

/// The hook files under every root, in root order. A file whose canonical path and event match
/// one an earlier root already gave is dropped, so the first root wins.
pub fn discover_roots(roots: &[PathBuf]) -> Vec<DiscoveredHook> {
    let mut seen = HashSet::new();
    roots
        .iter()
        .flat_map(|root| discover_in(root))
        .filter(|hook| {
            let canonical = fs::canonicalize(&hook.path).unwrap_or_else(|_| hook.path.clone());
            seen.insert((canonical, hook.event))
        })
        .collect()
}

/// The disabled list at `<root>/hooks-disabled.txt`. A missing file disables nothing.
pub fn read_disabled(root: &Path) -> DisabledHooks {
    let Ok(text) = fs::read_to_string(root.join(DISABLED_FILE)) else {
        return DisabledHooks::default();
    };
    let mut disabled = DisabledHooks::default();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line == "*" {
            disabled.all = true;
        } else {
            disabled.names.insert(line.to_owned());
        }
    }
    disabled
}

/// The hook names a user disabled. `*` disables every hook.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DisabledHooks {
    names: BTreeSet<String>,
    all: bool,
}

impl DisabledHooks {
    /// True when `*` is listed, or when `name` is.
    pub fn is_disabled(&self, name: &str) -> bool {
        self.all || self.names.contains(name)
    }
}
