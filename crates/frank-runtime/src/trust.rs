//! Project trust: whether the project's own config directory may change this run. The rule is
//! pi's `resolveProjectTrusted`: an explicit override wins, a project with nothing that needs
//! trust is trusted, then the stored decision for the cwd or the nearest parent (a linked worktree
//! with none of its own takes its checkout's), then the `defaultProjectTrust` setting. Print mode has no prompt, so an undecided project is not
//! trusted.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frank_agent::hooks::discovery::HOOKS_DIR;
use frank_fs::durable_write::durable_write;
use frank_fs::git_worktree::linked_worktree;
use frank_fs::path_utils::resolve_to_cwd;

use crate::prompt::{APPEND_FILE, SYSTEM_FILE};
use frank_settings::{self, DefaultProjectTrust};

/// The trust store in the agent directory: absolute path to a decision, `null` meaning none.
pub(crate) const STORE_FILE: &str = "trust.json";

/// Files in the project config directory that only load when the project is trusted.
const TRUST_REQUIRING: [&str; 3] = [frank_settings::FILE, SYSTEM_FILE, APPEND_FILE];

pub struct ProjectTrust<'a> {
    pub cwd: &'a Path,
    pub agent_dir: &'a Path,
    /// The project config directory name, relative to the cwd.
    pub config_dir_name: &'a str,
    /// The MCP config file name inside the project config directory, the app document's
    /// `[mcp] configFile`.
    pub mcp_file: &'a str,
    /// Resource directory names inside the project config directory (skills, prompt templates,
    /// subagent seats). A project that has one of them needs trust, as one with a
    /// `TRUST_REQUIRING` file does.
    pub resource_dirs: &'a [&'a str],
    /// Relative `extensions.tsRoots` entries; `ts_root_candidates` in runtime/setup.rs resolves a
    /// relative root against the cwd only when trusted, and `extension/plan.rs` stages only roots
    /// that exist, so an entry counts only when `<cwd>/<entry>` exists.
    pub extension_roots: &'a [String],
    /// Relative `extensions.hookRoots` entries; a root that resolves inside the cwd is
    /// project-scoped and counts only when that directory exists.
    pub hook_roots: &'a [String],
    /// `--approve` or `--no-approve`.
    pub trust_override: Option<bool>,
    /// From the global settings layer only.
    pub default: DefaultProjectTrust,
}

pub fn resolve(input: &ProjectTrust<'_>) -> Result<bool> {
    if let Some(trusted) = input.trust_override {
        return Ok(trusted);
    }
    let cwd = canonical(input.cwd);
    let config_dir = cwd.join(input.config_dir_name);
    // Project hooks run only when the project has a config directory and is trusted
    // (`hooks::project_root`), so a project needs trust when both `config_dir` and `<cwd>/hooks`
    // are directories. Relative extension roots stage only when existing under cwd and load only
    // when trusted (`ts_root_candidates`). Project-scoped hook roots mount only when existing
    // under cwd and load only when trusted (`hooks::hook_roots`).
    let needs_trust = TRUST_REQUIRING
        .iter()
        .copied()
        .chain([input.mcp_file])
        .any(|entry| config_dir.join(entry).exists())
        || input
            .resource_dirs
            .iter()
            .any(|dir| config_dir.join(dir).exists())
        || (config_dir.is_dir() && cwd.join(HOOKS_DIR).is_dir())
        || input
            .extension_roots
            .iter()
            .any(|dir| cwd.join(dir).is_dir())
        || input.hook_roots.iter().any(|entry| {
            resolve_to_cwd(entry, &cwd)
                .map(|path| path.starts_with(&cwd) && path.is_dir())
                .unwrap_or(false)
        });
    if !needs_trust {
        return Ok(true);
    }
    if let Some(decision) = stored_decision(input.agent_dir, &cwd)? {
        return Ok(decision);
    }
    Ok(input.default == DefaultProjectTrust::Always)
}

fn canonical(cwd: &Path) -> PathBuf {
    fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned())
}

/// The trust store's entries: canonical directory to decision, `None` meaning no decision. A missing
/// store is empty.
fn read_store(agent_dir: &Path) -> Result<BTreeMap<String, Option<bool>>> {
    let store = agent_dir.join(STORE_FILE);
    let text = match fs::read_to_string(&store) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", store.display())),
    };
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("invalid trust store {}", store.display()))
}

/// The decision stored for `cwd` or its nearest parent that has one. A linked worktree with none of
/// its own takes the decision for the checkout it was made from, so a lane's worktree is trusted
/// when its repository is.
pub fn stored_decision(agent_dir: &Path, cwd: &Path) -> Result<Option<bool>> {
    let entries = read_store(agent_dir)?;
    let nearest = |start: &Path| {
        start.ancestors().find_map(|dir| {
            entries
                .get(dir.to_string_lossy().as_ref())
                .copied()
                .flatten()
        })
    };
    let cwd = canonical(cwd);
    Ok(nearest(&cwd).or_else(|| linked_worktree(&cwd).and_then(|linked| nearest(&linked.main))))
}

/// Stores `decision` for `cwd` in the trust store, keeping every other entry. It applies when the
/// project next loads (`Setup::load` calls [`resolve`]).
pub fn write_decision(agent_dir: &Path, cwd: &Path, decision: bool) -> Result<()> {
    let mut entries = read_store(agent_dir)?;
    entries.insert(
        canonical(cwd).to_string_lossy().into_owned(),
        Some(decision),
    );
    let mut text = serde_json::to_string_pretty(&entries)?;
    text.push('\n');
    durable_write(&agent_dir.join(STORE_FILE), text.as_bytes())
}
