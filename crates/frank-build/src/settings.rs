//! The gate's settings: trunk branch, remote name and the git program. Resolved only from the remote's default
//! branch, the operator's command line and the operator's PATH, never from the repository's stored settings.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::git::Git;
use crate::profile::LoadedProfile;

/// The seconds one git call may run before it is killed and refused `TimedOut`. Also the factory's `--git-timeout`
/// default.
pub const DEFAULT_GIT_TIMEOUT_SECS: u64 = 300;

/// The landing record, relative to the agent directory. The same default as v2's `gate.landingsFile`.
pub const DEFAULT_LANDINGS_FILE: &str = "data/landings.tsv";

/// The gate-steps record, relative to the agent directory: the rows tools/land-branch.sh's `record_step` writes.
pub const DEFAULT_GATE_STEPS_FILE: &str = "data/gate-steps.tsv";

/// The agent directory this process runs against: `FRANK_CODING_AGENT_DIR`, else the grandparent of
/// `FRANK_LANE_DAEMON_SOCKET` or `FRANK_DAEMON_SOCKET` (`<agent dir>/<daemon dir>/daemon.sock`;
/// #1793; the same rule as `frank_config::app::agent_dir_from_socket`, which this L0 crate
/// cannot depend on), else `None`. An empty value is unset, as tools/land-branch.sh's
/// `${FRANK_CODING_AGENT_DIR:-...}` reads it.
pub(crate) fn resolved_agent_dir() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(dir) = set("FRANK_CODING_AGENT_DIR") {
        return Some(PathBuf::from(dir));
    }
    ["FRANK_LANE_DAEMON_SOCKET", "FRANK_DAEMON_SOCKET"]
        .into_iter()
        .find_map(|name| {
            let socket = PathBuf::from(set(name)?);
            if socket.file_name()? != "daemon.sock" {
                return None;
            }
            socket.parent()?.parent().map(Path::to_path_buf)
        })
}

/// The agent directory: `resolved_agent_dir()`, else `~/.frank/agent`. `what` names the file that needs it, for the error.
fn agent_dir(what: &str) -> Result<PathBuf> {
    if let Some(dir) = resolved_agent_dir() {
        return Ok(dir);
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| anyhow!("HOME is not set, so {what} has no default"))?;
    Ok(PathBuf::from(home).join(".frank/agent"))
}

/// The landings file when `--landings` is not given: `data/landings.tsv` under `FRANK_CODING_AGENT_DIR`, else under `~/.frank/agent`.
pub fn default_landings_file() -> Result<PathBuf> {
    Ok(agent_dir("the landings file")?.join(DEFAULT_LANDINGS_FILE))
}

/// The gate-steps file: `data/gate-steps.tsv` under `FRANK_CODING_AGENT_DIR`, else under `~/.frank/agent`.
pub fn default_gate_steps_file() -> Result<PathBuf> {
    Ok(agent_dir("the gate-steps file")?.join(DEFAULT_GATE_STEPS_FILE))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Branch the head merges and lands into.
    pub trunk: String,
    /// Remote for the fetch, the atomic push and the landing. Empty: local refs only.
    pub remote: String,
    /// The git every call of the gate runs. `resolve` sets the operator's git; `for_profiles` replaces it with the
    /// one the trunk's profile names.
    pub git: Git,
    /// Seconds each git call of the gate may run. `gate::run` applies it to `git` on entry.
    pub git_timeout_secs: u64,
    /// The runner words (split on whitespace) placed before `cargo` in each cargo step. `None` until
    /// `with_trunk_gate` resolves it from the caller's flag or the trunk. `Some("")` runs cargo directly.
    pub cargo_runner: Option<String>,
    /// `gate.directRunner` from the trunk: the script a direct cargo step runs through. Empty runs cargo itself.
    pub direct_runner: String,
    /// `gate.reportCheck` from the trunk: the script `land_lane` runs on each head, a path under the trunk's `tools/`.
    /// Empty checks no report.
    pub report_check: String,
    /// The commit identity from `gate.identity` in the trunk's settings, parsed as a name and an email. `None` (the
    /// setting absent or empty) inherits the global git identity, as the gate has always done.
    pub identity: Option<GitIdentity>,
}

/// A commit identity parsed from `gate.identity` (`Name <email>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

/// The author and committer environment pairs that stamp `identity` on a commit git makes, so the commit takes it
/// instead of the global git identity. Empty when `identity` is `None`: the commit then inherits the global identity.
pub(crate) fn identity_env(identity: Option<&GitIdentity>) -> Vec<(&'static str, &String)> {
    match identity {
        Some(identity) => vec![
            ("GIT_AUTHOR_NAME", &identity.name),
            ("GIT_AUTHOR_EMAIL", &identity.email),
            ("GIT_COMMITTER_NAME", &identity.name),
            ("GIT_COMMITTER_EMAIL", &identity.email),
        ],
        None => Vec::new(),
    }
}

/// Parses a `gate.identity` value: empty is `None` (inherit the global git identity); otherwise exactly one `<...>`
/// with a nonempty name before it and a nonempty email with no whitespace inside it (spaces in the name are
/// allowed), and nothing after the `>`, or the value is refused naming `gate.identity`.
fn parse_identity(value: &str) -> Result<Option<GitIdentity>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let malformed = || {
        anyhow!(
            "gate.identity must be `Name <email>` with exactly one `<...>` and a nonempty name and a nonempty email with no whitespace, got {value:?}"
        )
    };
    if value.matches('<').count() != 1 || value.matches('>').count() != 1 {
        return Err(malformed());
    }
    let (name, rest) = value.split_once('<').ok_or_else(malformed)?;
    let (email, after) = rest.split_once('>').ok_or_else(malformed)?;
    let (name, email) = (name.trim(), email.trim());
    if name.is_empty() || email.is_empty() || email.contains(char::is_whitespace) || !after.trim().is_empty() {
        return Err(malformed());
    }
    Ok(Some(GitIdentity { name: name.to_string(), email: email.to_string() }))
}

impl Settings {
    /// Resolves the trunk and remote from the remote's default branch and the command line only.
    ///
    /// When a remote exists (explicitly named or `origin` if present), the trunk is the branch the remote's HEAD names,
    /// read with `git ls-remote --symref`; an unreachable remote refuses. If the operator also passes `--trunk`, it must
    /// match the remote's default branch or it is refused. With no remote, the operator must pass `--trunk`.
    ///
    /// `operator_env` names the variables the operator's git keeps from the gate's environment (the `--pass-env` list).
    /// A remote that starts with `-` is refused: it would read as a git option.
    pub fn resolve(
        repo: &Path,
        cli_trunk: Option<&str>,
        cli_remote: Option<&str>,
        operator_env: &[String],
    ) -> Result<Self> {
        Self::resolve_with_git_timeout(repo, cli_trunk, cli_remote, operator_env, DEFAULT_GIT_TIMEOUT_SECS)
    }

    /// `resolve` with every git call bounded to `git_timeout_secs`. The remote and its default branch are read here,
    /// before any settings exist, so the bound must be set on the git these calls run.
    pub fn resolve_with_git_timeout(
        repo: &Path,
        cli_trunk: Option<&str>,
        cli_remote: Option<&str>,
        operator_env: &[String],
        git_timeout_secs: u64,
    ) -> Result<Self> {
        let git = Git::find("git", &std::env::var_os("PATH").unwrap_or_default(), operator_env)?
            .with_timeout(git_timeout_secs);
        let remote = remote_named(repo, &git, cli_remote)?;

        if !remote.is_empty() {
            let remote_trunk = remote_default_branch(repo, &git, &remote)?;
            if let Some(given) = cli_trunk
                && !given.is_empty()
                && given != remote_trunk
            {
                bail!(
                    "--trunk {given} differs from remote {remote}'s default branch {remote_trunk}"
                );
            }
            return Ok(Self {
                trunk: remote_trunk,
                remote,
                git,
                git_timeout_secs,
                cargo_runner: None,
                direct_runner: String::new(),
                report_check: String::new(),
                identity: None,
            });
        }

        match cli_trunk {
            Some(given) if !given.is_empty() => Ok(Self {
                trunk: given.to_string(),
                remote: String::new(),
                git,
                git_timeout_secs,
                cargo_runner: None,
                direct_runner: String::new(),
                report_check: String::new(),
                identity: None,
            }),
            _ => bail!("no remote is configured; pass --trunk <branch> on the command line"),
        }
    }

    /// The remote a landing uses, with the remote's default branch left unread: `trunk` is empty. For a landing that names
    /// its target branch itself, so it needs no remote call to find the target. Refuses a remote that starts with `-`.
    pub fn resolve_without_trunk(
        repo: &Path,
        cli_remote: Option<&str>,
        operator_env: &[String],
        git_timeout_secs: u64,
    ) -> Result<Self> {
        let git = Git::find("git", &std::env::var_os("PATH").unwrap_or_default(), operator_env)?
            .with_timeout(git_timeout_secs);
        let remote = remote_named(repo, &git, cli_remote)?;
        Ok(Self {
            trunk: String::new(),
            remote,
            git,
            git_timeout_secs,
            cargo_runner: None,
            direct_runner: String::new(),
            report_check: String::new(),
            identity: None,
        })
    }

    /// The settings with the git the trunk's profiles name: `git`, found on the gate's own PATH from the first profile's
    /// (the profiles are sorted by path). The profile's `passEnv` must name PATH, or nothing says where git is: refused.
    pub fn for_profiles(&self, profiles: &[LoadedProfile]) -> Result<Self> {
        let first = profiles
            .first()
            .ok_or_else(|| anyhow!("trunk holds no profile"))?;
        if !first.profile.pass_env.iter().any(|name| name == "PATH") {
            bail!("profile {} does not pass PATH in passEnv, which resolves git", first.path);
        }
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        Ok(Self {
            git: Git::find("git", &path_var, &first.profile.pass_env)?.with_timeout(self.git_timeout_secs),
            ..self.clone()
        })
    }

    /// The settings with the git bounded to `secs` seconds per call. The factory applies its flag here, and the gate
    /// applies the setting on entry, so a git the caller built is bounded too.
    pub fn with_git_timeout(mut self, secs: u64) -> Self {
        self.git_timeout_secs = secs;
        self.git = self.git.with_timeout(secs);
        self
    }

    /// The settings with the `gate` table of the trunk's own `.frank/settings.toml` applied, read from the trunk ref, so
    /// a stale worktree cannot turn it off. `cargo_runner` takes `gate.cargoRunner` unless the caller named one; a
    /// missing file or an empty value means cargo runs directly. Needs the trunk fetched, so `gate::run` calls it after
    /// `fetch_trunk`.
    pub fn with_trunk_gate(&self, repo: &Path) -> Result<Self> {
        let listing = self.git.text(repo, &["ls-tree", &self.trunk_ref(), "--", TRUNK_SETTINGS_FILE])?;
        let gate = match listing.split_whitespace().nth(2) {
            Some(sha) => {
                let text = self.git.blob(repo, sha)?;
                let file: TrunkSettings = toml::from_str(&text)
                    .with_context(|| format!("parse .frank/settings.toml on {}", self.trunk_ref()))?;
                file.gate.unwrap_or_default()
            }
            None => TrunkGate::default(),
        };
        let cargo_runner = match &self.cargo_runner {
            Some(runner) => runner.clone(),
            None => expand_home(&gate.cargo_runner.unwrap_or_default()),
        };
        let identity = parse_identity(gate.identity.as_deref().unwrap_or(""))?;
        Ok(Self {
            cargo_runner: Some(cargo_runner),
            direct_runner: expand_home(&gate.direct_runner.unwrap_or_default()),
            report_check: gate.report_check.unwrap_or_default(),
            identity,
            ..self.clone()
        })
    }

    /// The settings with `{gate}` in `cargo_runner` replaced by this run's identifier: the head's short sha and the
    /// process id, so each gate run owns its build-slot holder. A runner without the placeholder is unchanged.
    pub fn with_gate_holder(&self, head: &str) -> Self {
        let Some(runner) = self.cargo_runner.as_deref() else {
            return self.clone();
        };
        let id = format!("{}-{}", &head[..head.len().min(12)], std::process::id());
        Self { cargo_runner: Some(runner.replace("{gate}", &id)), ..self.clone() }
    }

    /// The fully qualified ref the trunk is read from: the local branch when there is no remote, else the copy
    /// `fetch_trunk` writes. Qualified, so a tag or another ref with the trunk's short name cannot be read in its place.
    pub fn trunk_ref(&self) -> String {
        if self.remote.is_empty() {
            format!("refs/heads/{}", self.trunk)
        } else {
            format!("refs/frank/fetched/{}", crate::git::ref_component(&self.trunk))
        }
    }

    /// Fetches the remote's trunk into `trunk_ref()`. The refspec is named here, not read from the clone's
    /// `remote.<name>.fetch`, so a clone whose refspec leaves `origin/main` alone still sees the trunk's current tip.
    pub fn fetch_trunk(&self, repo: &Path) -> Result<()> {
        if self.remote.is_empty() {
            return Ok(());
        }
        self.git.text(
            repo,
            &[
                "fetch",
                "-q",
                "--no-tags",
                &self.remote,
                &format!("+refs/heads/{}:{}", self.trunk, self.trunk_ref()),
            ],
        )?;
        Ok(())
    }
}

/// The trunk's settings file, read for the `gate` table.
const TRUNK_SETTINGS_FILE: &str = ".frank/settings.toml";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrunkSettings {
    gate: Option<TrunkGate>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrunkGate {
    cargo_runner: Option<String>,
    direct_runner: Option<String>,
    report_check: Option<String>,
    identity: Option<String>,
}

/// A runner whose first word starts with `~/` gets HOME in its place, as the shell would give it. HOME is the
/// factory's own, read before the gate clears the environment of the commands it runs.
pub fn expand_home(runner: &str) -> String {
    let Some(rest) = runner.strip_prefix('~').and_then(|rest| rest.strip_prefix('/')) else {
        return runner.to_string();
    };
    let Some(home) = std::env::var_os("HOME").and_then(|home| home.into_string().ok()) else {
        return runner.to_string();
    };
    format!("{home}/{rest}")
}

/// The remote named by `cli_remote`, else the default remote. Empty when there is none to use.
fn remote_named(repo: &Path, git: &Git, cli_remote: Option<&str>) -> Result<String> {
    match cli_remote {
        Some(r) if r.starts_with('-') => {
            bail!("remote {r} starts with '-', so it would read as a git option; it is refused")
        }
        Some(r) if !r.is_empty() => Ok(r.to_string()),
        _ => default_remote(repo, git),
    }
}

fn default_remote(repo: &Path, git: &Git) -> Result<String> {
    let out = git.run(repo, &["remote"])?;
    if !out.status.success() {
        return Ok(String::new());
    }
    let remotes: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if remotes.contains(&"origin") {
        Ok("origin".to_string())
    } else if remotes.len() == 1 {
        Ok(remotes[0].to_string())
    } else {
        Ok(String::new())
    }
}

/// The default branch the remote itself names. The clone's cached `refs/remotes/<remote>/HEAD` is not read: it goes
/// stale when the remote changes its default, and it answers when the remote is down.
fn remote_default_branch(repo: &Path, git: &Git, remote: &str) -> Result<String> {
    let out = git.run(repo, &["ls-remote", "--symref", remote, "HEAD"])?;
    if !out.status.success() {
        bail!(
            "remote {remote} cannot be reached, so its default branch is unknown: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let listing = String::from_utf8_lossy(&out.stdout).into_owned();
    listing
        .lines()
        .find_map(|line| {
            line.strip_prefix("ref: refs/heads/")?
                .split_whitespace()
                .next()
                .map(str::to_string)
        })
        .ok_or_else(|| anyhow!("remote {remote} does not name a default branch for HEAD: {}", listing.trim()))
}
