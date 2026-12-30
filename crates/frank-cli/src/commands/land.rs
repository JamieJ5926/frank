// Source: none (new code)
//! `frank land <branch>`: lands a lane's gated head into the trunk through `frank_build::land::land_lane`,
//! the same call `frank-factory land` makes. A project that sets `factory.checkCommand` lands through
//! the project landing in `frank_build::project_land` instead.
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use frank_build::git::Git;
use frank_build::land;
use frank_build::project_land::{self, Finish, Finished, ProjectLanding};
use frank_build::refusal::Refusal;
use frank_build::settings::{DEFAULT_GIT_TIMEOUT_SECS, GitIdentity, Settings};
use frank_runtime::runtime::setup::Setup;
use frank_settings::factory::FactorySettings;
use frank_settings::land::LandSettings;

pub(crate) fn run(
    branch: &str,
    trunk: Option<&str>,
    remote: Option<&str>,
    dry_run: bool,
    operator: &frank_settings::Settings,
    trust_override: Option<bool>,
) -> ExitCode {
    // A land from inside lane tools is refused before any git call: a lane stops at READY and sends root LANDABLE.
    if let Some(why) = frank_build::refusal::lane_land_refusal(
        std::env::var_os(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV).as_deref(),
        std::env::var_os(frank_build::refusal::LAND_FROM_LANE_ENV).as_deref(),
    ) {
        println!("REFUSED {why}");
        return ExitCode::from(3);
    }
    match land_once(branch, trunk, remote, dry_run, operator, trust_override) {
        Ok(code) => code,
        Err(err) => {
            println!("REFUSED {err:#}");
            ExitCode::from(3)
        }
    }
}

fn land_once(
    branch: &str,
    trunk: Option<&str>,
    remote: Option<&str>,
    dry_run: bool,
    operator: &frank_settings::Settings,
    trust_override: Option<bool>,
) -> anyhow::Result<ExitCode> {
    let pass_env = vec!["HOME".to_string(), "PATH".to_string()];
    let cwd = std::env::current_dir()?;
    let git = Git::find("git", &std::env::var_os("PATH").unwrap_or_default(), &pass_env)?.with_timeout(DEFAULT_GIT_TIMEOUT_SECS);
    let repo = PathBuf::from(git.text(&cwd, &["rev-parse", "--show-toplevel"])?);
    // The factory answers come from the main checkout, so a lane's own copy of the settings never judges the lane.
    // The project's own `.frank/settings.toml` is read only when the project is trusted, so the factory keys come from
    // the effective settings, not from the operator's global layer.
    let checkout = frank_fs::git_worktree::linked_worktree(&repo).map_or_else(|| repo.clone(), |linked| linked.main);
    let effective = Setup::read_in(checkout.clone(), trust_override)?;
    let factory = effective.loaded.settings.get::<FactorySettings>();
    if factory.lands_here() {
        return land_here(&checkout, &git, &pass_env, branch, remote, dry_run, factory);
    }
    let settings = Settings::resolve_with_git_timeout(&repo, trunk, remote, &pass_env, DEFAULT_GIT_TIMEOUT_SECS)?;
    if dry_run {
        return Ok(match land::ready_to_land(&repo, &settings, branch) {
            Ok(green) => {
                println!("WOULD LAND {branch} {}: the checks pass", green.head());
                ExitCode::SUCCESS
            }
            Err(refusal) => {
                println!("REFUSED {refusal}");
                ExitCode::from(3)
            }
        });
    }
    let live = operator.get::<LandSettings>();
    match land::land_lane(&repo, &settings, branch, &live.live_command, live.command_timeout_secs) {
        Ok(landed) => {
            println!("LANDED {} {}", landed.target, landed.head);
            Ok(ExitCode::SUCCESS)
        }
        Err(refusal) => {
            println!("REFUSED {refusal}");
            Ok(ExitCode::from(3))
        }
    }
}

/// Lands `lane` in a project that sets `factory.checkCommand`, through the project landing.
fn land_here(
    repo: &Path,
    git: &Git,
    pass_env: &[String],
    lane: &str,
    remote: Option<&str>,
    dry_run: bool,
    factory: &FactorySettings,
) -> anyhow::Result<ExitCode> {
    let settings = project_settings(repo, git, pass_env, remote, reads_remote_default(repo, git, factory)?)?;
    let plan = ProjectLanding {
        check: factory.check_command.clone(),
        check_timeout_secs: factory.check_timeout_secs,
        finish: if factory.finish == "pullRequest" { Finish::PullRequest } else { Finish::Branch },
        branch: factory.branch.clone(),
    };
    match project_land::land_project(repo, &settings, lane, &plan, dry_run) {
        Ok(Finished::Merged { branch, head }) => println!("LANDED {branch} {head}"),
        Ok(Finished::PullRequest { url }) => println!("PULL REQUEST {url}"),
        Ok(Finished::Checked { branch, head }) => println!("WOULD LAND {branch} {head}: the check and the review pass"),
        Err(refusal) => {
            println!("REFUSED {}", words(&refusal));
            return Ok(ExitCode::from(3));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether the project landing reads the remote's default branch, which is a remote call: a pull request with no
/// `factory.branch` (the base is the default branch), or a branch to merge into that is not a local branch yet (it starts at
/// the default branch). A branch that exists locally needs no remote call. Mirrors `project_land::land_project`.
fn reads_remote_default(repo: &Path, git: &Git, factory: &FactorySettings) -> anyhow::Result<bool> {
    if factory.finish == "pullRequest" {
        return Ok(factory.branch.is_empty());
    }
    if factory.branch.is_empty() {
        return Ok(false);
    }
    let local = git.run(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}^{{commit}}", factory.branch)])?;
    Ok(!local.status.success())
}

/// The settings a project landing runs with. The remote is the `--remote` flag, else the one `git remote` names: `origin`,
/// or the only remote. With no remote the landing uses local refs only. `Settings::resolve` is not used here, because it
/// refuses a project with no remote unless `--trunk` is given. `reads_default` says whether the landing reads the remote's
/// default branch; when it does not, the remote is named without that call.
fn project_settings(
    repo: &Path,
    git: &Git,
    pass_env: &[String],
    remote: Option<&str>,
    reads_default: bool,
) -> anyhow::Result<Settings> {
    let remote = match remote {
        Some(name) => name.to_string(),
        None => default_remote(repo, git)?,
    };
    let mut settings = if remote.is_empty() {
        Settings {
            trunk: String::new(),
            remote,
            git: git.clone(),
            git_timeout_secs: DEFAULT_GIT_TIMEOUT_SECS,
            cargo_runner: None,
            direct_runner: String::new(),
            report_check: String::new(),
            identity: None,
        }
    } else if reads_default {
        Settings::resolve_with_git_timeout(repo, None, Some(&remote), pass_env, DEFAULT_GIT_TIMEOUT_SECS)?
    } else {
        Settings::resolve_without_trunk(repo, Some(&remote), pass_env, DEFAULT_GIT_TIMEOUT_SECS)?
    };
    if settings.identity.is_none() {
        settings.identity = project_identity(repo, git)?;
    }
    Ok(settings)
}

/// The identity the project's own git config names: `user.name` and `user.email` both set. The scratch copy is a fresh
/// clone that lacks that config, so `Scratch::at_head` writes this identity into it for the merge commit.
fn project_identity(repo: &Path, git: &Git) -> anyhow::Result<Option<GitIdentity>> {
    let name = config_value(repo, git, "user.name")?;
    let email = config_value(repo, git, "user.email")?;
    Ok(match (name, email) {
        (Some(name), Some(email)) => Some(GitIdentity { name, email }),
        _ => None,
    })
}

/// The value of git config `key` in `repo`, `None` when it is unset or empty.
fn config_value(repo: &Path, git: &Git, key: &str) -> anyhow::Result<Option<String>> {
    let out = git.run(repo, &["config", key])?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|value| !value.is_empty()))
}

/// The remote a project landing uses when `--remote` is not given: `origin` when it exists, else the only remote, else none.
fn default_remote(repo: &Path, git: &Git) -> anyhow::Result<String> {
    let listed = git.text(repo, &["remote"])?;
    let names: Vec<&str> = listed.lines().map(str::trim).filter(|name| !name.is_empty()).collect();
    Ok(if names.contains(&"origin") {
        "origin".to_string()
    } else if names.len() == 1 {
        names[0].to_string()
    } else {
        String::new()
    })
}

/// The text a `REFUSED` line prints: a refusal's own words, without the word its kind adds in front.
fn words(refusal: &Refusal) -> String {
    match refusal {
        Refusal::Failed(why) => why.clone(),
        other => other.to_string(),
    }
}
