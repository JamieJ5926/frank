//! A language profile: the commands the gate runs for one language, read from one TOML file
//! committed under `profiles/*.toml` on the trunk ref.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::git::Git;
use crate::settings::Settings;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    /// Changed paths that can change the build. A pattern ending in `/` names a directory, one starting with `*` a suffix,
    /// anything else one exact path. Must be non-empty.
    pub build_inputs: Vec<String>,
    /// Changed paths explicitly ignored by this profile. Any changed path matching neither `buildInputs` nor `ignore`
    /// across the loaded profiles is refused.
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Argv that prints the scope words for `{scope}`. It reads the changed build inputs, one per line, in `FRANK_GATE_CHANGED`.
    /// Run only when `check` names `{scope}`; a profile whose `check` expands no scope may omit it.
    #[serde(default)]
    pub affected: Vec<String>,
    /// Argv run in the worktree. A `{scope}` element expands to the scope words.
    pub check: Vec<String>,
    /// Variables copied from the gate's own environment into every command of the profile and into the profile's git.
    /// A name the gate's environment does not set is not set for the command. Nothing else reaches a command.
    #[serde(default)]
    pub pass_env: Vec<String>,
    /// Lines of a failing command's output the gate reports, counted from its end.
    #[serde(default = "default_failure_tail_lines")]
    pub failure_tail_lines: usize,
    /// Seconds each command of the profile (affected, check) may run before its process group is killed and the
    /// gate refuses `TimedOut`. One limit for the whole profile.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_failure_tail_lines() -> usize {
    40
}

fn default_timeout_secs() -> u64 {
    1800
}

/// One profile loaded from the trunk's committed tree, together with its path and git blob sha.
#[derive(Debug, Clone)]
pub struct LoadedProfile {
    pub path: String,
    pub blob_sha: String,
    pub profile: Profile,
}

impl Profile {
    /// Loads every `profiles/*.toml` committed on the trunk ref. Refuses if the trunk ref does not exist
    /// or holds no profile (no bootstrap fallback to the worktree).
    pub fn load_from_trunk(repo: &Path, settings: &Settings) -> Result<Vec<LoadedProfile>> {
        if settings.trunk.is_empty() {
            bail!("trunk is not set: pass --trunk <branch> or configure a remote default branch");
        }
        let trunk = settings.trunk_ref();
        if !settings.git.ok(repo, &["rev-parse", "--verify", "--quiet", &format!("{trunk}^{{commit}}")])? {
            bail!("{trunk} does not exist: fetch it, or pass a valid --trunk");
        }
        let entries = list_trunk_profiles(&settings.git, repo, &trunk)?;
        if entries.is_empty() {
            bail!("trunk holds no profile (no profiles/*.toml committed on {trunk})");
        }
        let mut loaded = Vec::with_capacity(entries.len());
        for (path, blob_sha) in entries {
            // Read by the sha the listing gave, not by the trunk's name again: the ref may have moved since.
            let text = settings.git.blob(repo, &blob_sha)?;
            let profile = Self::parse(&text, &path)?;
            loaded.push(LoadedProfile {
                path,
                blob_sha,
                profile,
            });
        }
        Ok(loaded)
    }

    /// Lists `(path, blob_sha)` for every `profiles/*.toml` on `trunk_rev`, sorted by path.
    pub fn trunk_profile_shas(git: &Git, repo: &Path, trunk_rev: &str) -> Result<Vec<(String, String)>> {
        list_trunk_profiles(git, repo, trunk_rev)
    }

    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let profile: Profile =
            toml::from_str(text).with_context(|| format!("parse profile {origin}"))?;
        if profile.build_inputs.is_empty() {
            bail!("profile {origin} has empty buildInputs");
        }
        if profile.check.is_empty() {
            bail!("profile {origin} needs a check command");
        }
        if profile.check.iter().any(|arg| arg == "{scope}") && profile.affected.is_empty() {
            bail!("profile {origin} check names {{scope}} but has no affected command");
        }
        if profile.timeout_secs > 86400 {
            bail!("profile {origin} timeoutSecs {} exceeds the 86400s maximum", profile.timeout_secs);
        }
        Ok(profile)
    }

    pub fn is_build_input(&self, path: &str) -> bool {
        matches_any(&self.build_inputs, path)
    }

    pub fn is_ignored(&self, path: &str) -> bool {
        matches_any(&self.ignore, path)
    }
}

fn matches_any(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| {
        if let Some(suffix) = pattern.strip_prefix('*') {
            path.ends_with(suffix)
        } else if pattern.ends_with('/') {
            path.starts_with(pattern.as_str())
        } else {
            path == pattern
        }
    })
}

fn list_trunk_profiles(git: &Git, repo: &Path, trunk_rev: &str) -> Result<Vec<(String, String)>> {
    let out = git.run(repo, &["ls-tree", "-z", trunk_rev, "profiles/"])?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in out.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        // Format: `<mode> <type> <sha>\t<path>`
        let line = String::from_utf8_lossy(entry);
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split_whitespace();
        let _mode = parts.next();
        let kind = parts.next();
        let sha = parts.next();
        if kind == Some("blob")
            && path.ends_with(".toml")
            && let Some(sha) = sha
        {
            // A profile is written as one record line, so a path with a line break or '=' cannot be recorded.
            if path.contains(['\n', '\r', '=']) {
                bail!("profile path {path:?} holds a newline, a carriage return or '=': a profile path must be one record line");
            }
            entries.push((path.to_string(), sha.to_string()));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}
