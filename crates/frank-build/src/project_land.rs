//! Lands a lane's finished branch in a project that sets `factory.checkCommand`. The lane's head must carry one reviewer
//! PASS note. The head is merged into a scratch copy of the target, the project's check runs there, and only then is the
//! target moved (`finish` branch) or the branch pushed and a pull request opened (`finish` pullRequest). Nothing outside
//! the scratch copy changes before the review and the check have both passed.

use std::fs::OpenOptions;
use std::path::Path;
use std::process::{Command, Output};

use crate::bounded;
use crate::gate::{Scratch, fetch_objects, head as git_head};
use crate::git::ref_component;
use crate::land::checked_out_at;
use crate::refusal::{Refusal, failed, failed_step};
use crate::settings::Settings;

/// The lines of the check's output a refusal quotes: its last lines, where the failure is.
const CHECK_TAIL_LINES: usize = 40;

/// How a checked lane finishes: `factory.finish`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// Merge into the local branch `branch` and move only that ref.
    Branch,
    /// Push the lane's branch to the remote and open a pull request into `branch`.
    PullRequest,
}

/// The `[factory]` settings a landing reads, as the caller passes them in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLanding {
    /// The shell line the check runs with `sh -c` in the scratch copy.
    pub check: String,
    /// Seconds the check may run before it is killed.
    pub check_timeout_secs: u64,
    pub finish: Finish,
    /// For `Branch`, the local branch merged into. For `PullRequest`, the branch the pull request targets; empty means the
    /// remote's default branch.
    pub branch: String,
}

/// What a landing did, or on a dry run what it would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    /// The target branch now points at `head`.
    Merged { branch: String, head: String },
    /// The lane's branch is on the remote and this pull request holds it.
    PullRequest { url: String },
    /// The review and the check passed and nothing moved: `head` is the merged commit the target would take.
    Checked { branch: String, head: String },
}

/// Lands the lane `lane`'s head in `repo` as `plan` says. `dry_run` stops after the check and moves nothing.
pub fn land_project(repo: &Path, settings: &Settings, lane: &str, plan: &ProjectLanding, dry_run: bool) -> Result<Finished, Refusal> {
    if plan.finish == Finish::PullRequest && settings.remote.is_empty() {
        return Err(Refusal::Failed(
            "this project has no remote, so no pull request can be opened: set factory.finish to branch".to_string(),
        ));
    }
    let git = &settings.git;
    let _lock = take_land_lock(repo, settings)?;
    let sha = git
        .text(repo, &["rev-parse", "--verify", &format!("refs/heads/{lane}^{{commit}}")])
        .map_err(failed)?;
    if !reviewed(repo, settings, &sha)? {
        return Err(Refusal::Failed(format!(
            "{lane} ({}) has no reviewer PASS yet: a second agent must review this exact version first",
            short(&sha)
        )));
    }

    // The target: the branch's tip for `Branch` (`old` is that tip, which the move checks), else the default branch's tip.
    // `PullRequest` reads the base from the remote.
    let (tip, old, name) = match plan.finish {
        Finish::Branch => {
            if plan.branch.is_empty() {
                return Err(Refusal::Failed("factory.branch is not set: run frank factory on in this project".to_string()));
            }
            match branch_tip(repo, settings, &plan.branch)? {
                Some(tip) => (tip.clone(), Some(tip), plan.branch.clone()),
                None => (default_tip(repo, settings)?, None, plan.branch.clone()),
            }
        }
        Finish::PullRequest => {
            let base = pull_request_base(plan, settings);
            (remote_tip(repo, settings, &base)?, None, lane.to_string())
        }
    };

    let scratch = Scratch::at_head(repo, settings, &sha)?;
    let merged = merge_into(scratch.path(), settings, &tip)?;
    run_check(scratch.path(), plan)?;
    if dry_run {
        return Ok(Finished::Checked { branch: name, head: merged });
    }

    match plan.finish {
        Finish::Branch => {
            if merged != sha {
                fetch_objects(repo, scratch.path(), settings, &merged)?;
            }
            let target = format!("refs/heads/{}", plan.branch);
            match checked_out_at(git, repo, &target).map_err(failed)? {
                Some(dir) => {
                    // The branch is checked out in a worktree: that worktree moves, so the person's files follow the merge.
                    let out = git.run(Path::new(&dir), &["merge", "--ff-only", "--no-overwrite-ignore", "--no-autostash", &merged]).map_err(failed)?;
                    if !out.status.success() {
                        return Err(Refusal::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string()));
                    }
                }
                None => {
                    let zero = "0".repeat(sha.len());
                    let expected = old.unwrap_or(zero);
                    let out = git.run(repo, &["update-ref", &target, &merged, &expected]).map_err(failed)?;
                    if !out.status.success() {
                        return Err(Refusal::Moved(format!(
                            "{} moved while landing: {}",
                            plan.branch,
                            String::from_utf8_lossy(&out.stderr).trim()
                        )));
                    }
                }
            }
            Ok(Finished::Merged { branch: plan.branch.clone(), head: merged })
        }
        Finish::PullRequest => {
            let out = git
                .run(repo, &["push", &settings.remote, &format!("{sha}:refs/heads/{lane}")])
                .map_err(failed)?;
            if !out.status.success() {
                return Err(Refusal::Failed(format!(
                    "the push of {lane} to {} was refused: {}",
                    settings.remote,
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            pull_request(repo, settings, lane, &pull_request_base(plan, settings))
        }
    }
}

/// The branch a pull request targets: `factory.branch`, or the remote's default branch when it is empty.
fn pull_request_base(plan: &ProjectLanding, settings: &Settings) -> String {
    if plan.branch.is_empty() { settings.trunk.clone() } else { plan.branch.clone() }
}

/// Whether the note on `sha` holds one reviewer PASS: line 1 is `PASS <sha>` and the case line after it starts `reviewed by`.
/// `record_pass` in frank-tools-lanes writes that note.
fn reviewed(repo: &Path, settings: &Settings, sha: &str) -> Result<bool, Refusal> {
    let out = settings
        .git
        .run(repo, &["notes", "--ref=frank-review", "show", sha])
        .map_err(failed)?;
    if !out.status.success() {
        return Ok(false);
    }
    let note = String::from_utf8_lossy(&out.stdout);
    let mut lines = note.lines();
    let pass = format!("PASS {sha}");
    Ok(lines.next() == Some(pass.as_str()) && lines.next().is_some_and(|case| case.starts_with("reviewed by")))
}

/// Takes the one lock every project landing holds, `frank-land.lock` under the git common dir, so two landings never run at
/// once. The lock is released when the returned file drops.
fn take_land_lock(repo: &Path, settings: &Settings) -> Result<std::fs::File, Refusal> {
    let common = settings
        .git
        .text(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .map_err(failed)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(&common).join("frank-land.lock"))
        .map_err(|err| Refusal::Failed(format!("could not open the landing lock: {err}")))?;
    file.lock().map_err(|err| Refusal::Failed(format!("could not take the landing lock: {err}")))?;
    Ok(file)
}

/// The tip of the local `branch`, or `None` when that branch does not exist yet.
fn branch_tip(repo: &Path, settings: &Settings, branch: &str) -> Result<Option<String>, Refusal> {
    let out = settings
        .git
        .run(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}^{{commit}}")])
        .map_err(failed)?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// The default branch's tip: the remote's default branch when a remote exists, else the branch checked out in `repo`.
fn default_tip(repo: &Path, settings: &Settings) -> Result<String, Refusal> {
    if settings.remote.is_empty() {
        return settings.git.text(repo, &["rev-parse", "--verify", "HEAD^{commit}"]).map_err(failed);
    }
    remote_tip(repo, settings, &settings.trunk)
}

/// The tip of `base` on the remote, fetched into a dedicated ref. `--refmap=` keeps git's own remote-tracking refs out of it.
fn remote_tip(repo: &Path, settings: &Settings, base: &str) -> Result<String, Refusal> {
    let dedicated = format!("refs/frank/land-base/{}", ref_component(base));
    settings
        .git
        .text(
            repo,
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--refmap=",
                &settings.remote,
                &format!("+refs/heads/{base}:{dedicated}"),
            ],
        )
        .map_err(failed)?;
    settings
        .git
        .text(repo, &["rev-parse", "--verify", &format!("{dedicated}^{{commit}}")])
        .map_err(failed)
}

/// Merges `target` into the scratch copy's head and returns the merged commit. A conflict names the conflicting files.
fn merge_into(scratch: &Path, settings: &Settings, target: &str) -> Result<String, Refusal> {
    let git = &settings.git;
    let out = git.run(scratch, &["merge", "--no-edit", target]).map_err(failed)?;
    if !out.status.success() {
        let files = git.text(scratch, &["diff", "--name-only", "--diff-filter=U"]).map_err(failed)?;
        if files.is_empty() {
            return Err(Refusal::Failed(format!(
                "merging {target} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        return Err(Refusal::Failed(format!(
            "merging {target} conflicts in: {}",
            files.lines().collect::<Vec<_>>().join(", ")
        )));
    }
    git_head(scratch, settings)
}

/// Runs the project's check with `sh -c` in the scratch copy, bounded by its timeout. A non-zero exit refuses with the
/// check's last lines.
fn run_check(scratch: &Path, plan: &ProjectLanding) -> Result<(), Refusal> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(&plan.check).current_dir(scratch);
    let out = bounded::run(&mut cmd, None, plan.check_timeout_secs, &plan.check)
        .map_err(|err| failed_step(&err, &Refusal::Failed, "the check"))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(CHECK_TAIL_LINES)..].join("\n");
    let code = out.status.code().map_or_else(|| "none, killed by a signal".to_string(), |code| code.to_string());
    Err(Refusal::Failed(format!("the check failed ({}), exit {code}:\n{tail}", plan.check)))
}

/// Opens the pull request for `lane` into `base`: the existing one when it is open and targets `base`, else a new one.
fn pull_request(repo: &Path, settings: &Settings, lane: &str, base: &str) -> Result<Finished, Refusal> {
    let view = gh(
        repo,
        settings,
        &["pr", "view", lane, "--json", "url,state,baseRefName", "-q", r#".state + "\n" + .baseRefName + "\n" + .url"#],
    )?;
    let text = String::from_utf8_lossy(&view.stdout).into_owned();
    let fields: Vec<&str> = text.lines().collect();
    if view.status.success() && fields.len() == 3 && fields[0] == "OPEN" && fields[1] == base && !fields[2].is_empty() {
        return Ok(Finished::PullRequest { url: fields[2].to_string() });
    }
    let created = gh(repo, settings, &["pr", "create", "--base", base, "--head", lane, "--fill"])?;
    if !created.status.success() {
        return Err(Refusal::Failed(format!(
            "gh pr create for {lane} into {base} failed: {}",
            String::from_utf8_lossy(&created.stderr).trim()
        )));
    }
    Ok(Finished::PullRequest { url: String::from_utf8_lossy(&created.stdout).trim().to_string() })
}

/// Runs `gh` in `repo`, bounded by the git timeout. A `gh` that is not installed is refused with what to do about it.
fn gh(repo: &Path, settings: &Settings, args: &[&str]) -> Result<Output, Refusal> {
    let mut cmd = Command::new("gh");
    cmd.args(args).current_dir(repo);
    bounded::run(&mut cmd, None, settings.git_timeout_secs, "gh").map_err(|err| {
        if err.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) {
            Refusal::Failed("gh is not installed or not on PATH: install gh, or set factory.finish to branch".to_string())
        } else {
            failed_step(&err, &Refusal::Failed, "gh")
        }
    })
}

/// The first eight characters of a sha, or the whole of a shorter one.
fn short(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}
