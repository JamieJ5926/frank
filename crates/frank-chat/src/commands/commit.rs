//! The `/commit` command: commit what is staged, or every tracked change after one keypress.

use std::path::Path;

use anyhow::Result;
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind};
use tokio::sync::mpsc;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Commit,
    timing: Timing::Immediate,
    name: "commit",
    description: "Commit staged changes, or all tracked changes after a confirm",
    argument_hint: Some("[message]"),
    arguments: no_arguments,
}];

/// `/commit [message]`: commits the staged content, or every tracked change after one keypress.
pub(in crate) async fn run(
    ui: &mut Ui<'_>,
    chat: &Chat,
    rest: &str,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Next> {
    let cwd = std::env::current_dir()?;
    match git(&cwd, &["rev-parse", "--is-inside-work-tree"]).await {
        Ok(output) if output.status.success() => {}
        Ok(_) => {
            ui.state
                .push_error("Not in a git repository: /commit works only inside one".to_owned());
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
        Err(error) => {
            ui.state.push_error(format!("{error:#}"));
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
    }
    let status = match git(&cwd, &["--no-optional-locks", "status", "--porcelain=v1"]).await {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        Ok(output) => {
            ui.state
                .push_error(String::from_utf8_lossy(&output.stderr).into_owned());
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
        Err(error) => {
            ui.state.push_error(format!("{error:#}"));
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
    };
    let (mut any, mut staged, mut tracked_unstaged) = (false, false, false);
    for line in status.lines() {
        let bytes = line.as_bytes();
        if bytes.len() < 2 {
            continue;
        }
        any = true;
        let (x, y) = (bytes[0], bytes[1]);
        if x == b'?' {
            continue;
        }
        if x == b' ' {
            tracked_unstaged = true;
        } else {
            staged = true;
        }
        if y != b' ' {
            tracked_unstaged = true;
        }
    }
    if !any {
        ui.state.push_error(
            "Nothing to commit: the tree is clean (run git status for detail)".to_owned(),
        );
        ui.sync_model_view(chat);
        return Ok(Next::Idle);
    }
    if !staged && !tracked_unstaged {
        ui.state.push_error(
            "Nothing to commit: only untracked files (run git status for detail)".to_owned(),
        );
        ui.sync_model_view(chat);
        return Ok(Next::Idle);
    }
    if !staged {
        ui.state.push_notice(
            "Stage and commit every tracked change? y confirms, any other key cancels.".to_owned(),
        );
        // The idle loop draws nothing while it awaits a command, so the prompt is painted here.
        ui.render(chat)?;
        // Only a bare `y` confirms: the Enter that ran the command reaches this receiver too, so
        // Enter is skipped rather than taken as an answer, and `ctrl+y` stays the editor's yank.
        loop {
            match keys.recv().await {
                None => anyhow::bail!("the terminal input closed"),
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    if key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('y')) {
                        break;
                    }
                    if !matches!(key.code, KeyCode::Enter) {
                        ui.state.push_notice("Cancelled".to_owned());
                        ui.sync_model_view(chat);
                        return Ok(Next::Idle);
                    }
                }
                Some(Event::Resize(..)) => {
                    ui.resized = true;
                    ui.render(chat)?;
                }
                Some(_) => {}
            }
        }
        match git(&cwd, &["add", "-u"]).await {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                ui.state
                    .push_error(String::from_utf8_lossy(&output.stderr).into_owned());
                ui.sync_model_view(chat);
                return Ok(Next::Idle);
            }
            Err(error) => {
                ui.state.push_error(format!("{error:#}"));
                ui.sync_model_view(chat);
                return Ok(Next::Idle);
            }
        }
    }
    let message = if rest.is_empty() {
        "chore: commit from frank chat"
    } else {
        rest
    };
    let commit = match git(&cwd, &["commit", "-m", message]).await {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            ui.state
                .push_error(String::from_utf8_lossy(&output.stderr).into_owned());
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
        Err(error) => {
            ui.state.push_error(format!("{error:#}"));
            ui.sync_model_view(chat);
            return Ok(Next::Idle);
        }
    };
    match git(&cwd, &["log", "-1", "--pretty=format:%h%x20%s"]).await {
        Ok(output) if output.status.success() => ui.state.push_notice(format!(
            "Committed {}",
            String::from_utf8_lossy(&output.stdout)
        )),
        _ => ui
            .state
            .push_notice(String::from_utf8_lossy(&commit.stdout).into_owned()),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// One `git -C <cwd>` run off the async runtime, as the chat's other process spawns run.
async fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<std::process::Output> {
    let cwd = cwd.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    Ok(tokio::task::spawn_blocking(move || {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(&args)
            .output()
    })
    .await??)
}

