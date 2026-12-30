//! `/review`: runs the review panel over the working tree's uncommitted diff, one reviewer lane
//! per `task.panels.reviewer` entry, each on that entry's model, or one on the seat model when the list
//! is empty. The request text and the `<diff>` block follow oh-my-pi
//! `packages/coding-agent/src/prompts/review-request.md`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_settings::lanes::LanesSettings;
use frank_settings::review::ReviewSettings;
use frank_settings::task::TaskSettings;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_info;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Review,
    timing: Timing::Immediate,
    name: "review",
    description: "Run the review panel over the uncommitted diff",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/review`: starts the reviewer lanes on the uncommitted diff and reports their verdicts when
/// they settle.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    if ui.info_running() {
        let busy = ui.state.texts().info_busy_notice.clone();
        ui.state.push_error(busy);
        return Ok(Next::Idle);
    }
    let setup = match Setup::load(chat.trust_override()) {
        Ok(setup) => setup,
        Err(error) => {
            ui.state.push_error(format!("review: {error:#}"));
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            ui.state.push_error(format!("review: cwd: {error}"));
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
    };
    let diff = match git_diff(cwd.clone()).await {
        Ok(diff) => diff,
        Err(error) => {
            ui.state.push_error(format!("review: {error}"));
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
    };
    if diff.trim().is_empty() {
        ui.state.push_notice(
            "No uncommitted changes to review: `git status` shows the working tree.".to_owned(),
        );
        ui.sync_model_view(chat);
        return Ok(Next::Idle);
    }
    let review = setup.loaded.settings.get::<ReviewSettings>();
    let task = setup.loaded.settings.get::<TaskSettings>();
    let seat = setup.loaded.settings.get::<LanesSettings>().review_seat.clone();
    let panel = task.review_panel(&seat).to_vec();
    // One lane per entry of the review seat's panel (`task.panels.<review seat>`), each on that
    // entry's model; with no entries, one lane on the seat's own model (`None`).
    let models = if panel.is_empty() {
        vec![None]
    } else {
        panel
            .iter()
            .map(|entry| {
                let (id, level) = frank_settings::task_reviewers::split_reviewer(entry);
                Some((id.to_owned(), level))
            })
            .collect::<Vec<_>>()
    };
    // The diff names files from the repository's root, so the text names that folder, not the chat's,
    // which may be below it. The lanes still run in `cwd`.
    let from = cwd.clone();
    let root = tokio::task::spawn_blocking(move || repo_root(&from))
        .await
        .ok()
        .flatten();
    let prompt = request_text(root.as_deref().unwrap_or(&cwd), &diff);
    // The head the working tree sits on (`git rev-parse HEAD`, the same sha `git_diff` bases the
    // diff on): carried onto each reviewer lane's roster row so a task-tool launch on the same
    // head and model sees this panel running and refuses, exactly as a task-spawned reviewer
    // records its head. Read from HEAD itself, never from the prompt text — the prompt embeds
    // the diff, and scanning it for a head would match a diff `index` blob line. A tree with
    // no commit has no HEAD, and the lanes carry no head.
    let review_head = std::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty());
    let started = frank_lane_commands::lane_cmd::spawn_reviewers(
        chat.trust_override(),
        &prompt,
        &cwd,
        &seat,
        &models,
        review_head.as_deref(),
    )
    .await;
    for warning in &started.warnings {
        ui.state.push_notice(format!("review: {warning}"));
    }
    let timeout = Duration::from_secs(review.wait_timeout_secs);
    let n = started.lanes.len();
    if n > 0 {
        let s = if n == 1 { "" } else { "s" };
        ui.state.push_notice(format!(
            "Review pending: {n} reviewer{s} over the uncommitted diff ({}). Their verdicts post here when they settle.",
            started.lanes.join(", ")
        ));
        ui.start_review(chat, started.lanes, timeout);
    }
    if let Some(error) = started.error {
        ui.state.push_error(format!("review: {error}"));
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// The report the review lanes leave in the transcript once they settle: one line per lane, each
/// its VERDICT line, its state when it named none, or its cause when it could not be read.
pub(in crate) fn wait_for(
    trust_override: Option<bool>,
    lanes: Vec<String>,
    timeout: Duration,
) -> tokio::task::JoinHandle<cmd_info::Output> {
    tokio::spawn(async move {
        match frank_lane_commands::lane_cmd::review_verdicts(trust_override, &lanes, timeout).await {
            Ok(rows) => {
                let n = rows.len();
                let s = if n == 1 { "" } else { "s" };
                let mut report = format!("Review: {n} reviewer{s}.");
                // A review whose every lane died cannot look like a finished review: no verdict
                // anywhere is an error, not a notice.
                let settled = rows.iter().any(|row| row.verdict.is_some());
                for row in rows {
                    report.push('\n');
                    let line = match (row.verdict, row.state, row.error) {
                        (Some(verdict), _, _) => verdict,
                        // The daemon fills the row's error for a lane that settled failed, out of
                        // budget or cancelled; a readable row's cause is never mislabeled a read
                        // failure, which only happens when the daemon holds no readable row.
                        (None, Some(state), Some(cause)) => {
                            format!("settled {}: {cause}", state.as_str())
                        }
                        (None, _, Some(error)) => format!("could not be read: {error}"),
                        (None, Some(state), None) if state.as_str() == "running" => {
                            format!("still running after {}s", timeout.as_secs())
                        }
                        (None, Some(state), None) => {
                            format!("settled {} with no VERDICT line", state.as_str())
                        }
                        (None, None, None) => "no verdict and no state".to_owned(),
                    };
                    report.push_str(&format!("{}: {line}", row.lane));
                }
                cmd_info::Output {
                    warnings: Vec::new(),
                    report,
                    error: (!settled).then(|| "no reviewer returned a VERDICT".to_owned()),
                }
            }
            Err(error) => cmd_info::Output {
                warnings: Vec::new(),
                report: String::new(),
                error: Some(format!("review: {error}")),
            },
        }
    })
}

/// The uncommitted diff at `cwd`, read off the async runtime so the chat keeps drawing. HEAD
/// covers staged and unstaged tracked changes alike; a repository with no commits has no HEAD to
/// name, so its staged files are the whole diff.
pub(in crate) async fn git_diff(cwd: PathBuf) -> Result<String, String> {
    let output = tokio::task::spawn_blocking(move || {
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        let base = if head.status.success() {
            "HEAD"
        } else if head.status.code() == Some(128) {
            let cause = String::from_utf8_lossy(&head.stderr);
            let cause = cause.trim();
            return Err(if cause.is_empty() {
                "not a git repository".to_owned()
            } else {
                cause.to_owned()
            });
        } else {
            "--cached"
        };
        std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            // A fixed form whatever the user's git settings say: raw UTF-8 paths, `a/` and `b/`
            // prefixes, paths from the repository root, git's own patch for every file and one
            // ordinary section for a submodule. `/annotate` parses these names.
            .args([
                "--no-optional-locks",
                "-c",
                "core.quotepath=false",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-relative",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                base,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
    if !output.status.success() {
        let cause = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git diff exited {}: {}",
            output.status,
            cause.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The root of the work tree that holds `cwd`, where the paths in `git_diff`'s output start.
/// `None` when git cannot name one.
fn repo_root(cwd: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let mut root = String::from_utf8(output.stdout).ok()?;
    // Only git's line end: a folder name may end in a space.
    if root.ends_with('\n') {
        root.pop();
    }
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// The brief the reviewer lanes run: the repository, the mode, the diff, and the VERDICT line the
/// report must end on.
fn request_text(cwd: &Path, diff: &str) -> String {
    let repo = cwd.display();
    format!(
        "Review the uncommitted changes in this repository and report the bugs the author wants fixed before merge.\n\
         \n\
         Repository: `{repo}` — run version-control commands there and resolve read paths against it.\n\
         Mode: review of the working tree's uncommitted changes.\n\
         \n\
         <diff>\n\
         {diff}\n\
         </diff>\n\
         \n\
         Read the full context of each changed file before you judge it. Do not edit files; the review is read-only.\n\
         End your final message with exactly one line of the form: VERDICT: PASS, FAIL or BLOCKED, then the findings. PASS means no bugs or blockers."
    )
}

