//! `/tab [label or session id]`: opens a session in a new terminal tab through `chat.newTabCommand`.
//! The picker's new-tab key calls the same opener, `open_session_tab`.

use std::process::{Command as Process, Stdio};

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use crate::state::ChatState;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_runtime::runtime::setup::emit_warning;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Tab,
    timing: Timing::Immediate,
    name: "tab",
    description: "Open a session in a new terminal tab",
    argument_hint: Some("[label or session id]"),
    arguments: no_arguments,
}];

/// `/tab [session]`: opens `session`, else the session the side panel shows, else the chat's own. A root
/// the panel shows, opened with no argument, leaves the panel once its tab has started.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let viewed = crate::tab_mode::lane_view::viewed_session();
    let moves = rest.is_empty() && viewed.is_some();
    let session = if rest.is_empty() {
        viewed.or_else(|| chat.session_id())
    } else {
        Some(rest.to_owned())
    };
    match session {
        Some(session) if moves => {
            open_viewed_tab(ui, &session);
        }
        Some(session) => {
            open_session_tab(&mut ui.state, &ui.prefs.new_tab_command, &session);
        }
        None => ui
            .state
            .push_error("the chat has no session to open in a new tab yet".to_owned()),
    }
    true
}

/// `/tab` on the root session the side panel's view shows, from the view's composer or with no argument.
/// Once its tab started that session's tile leaves the view: the other tiles keep their drafts, and the
/// view hides with its last tile, when the keys go back to the input. A draft stays when the tab did not start.
pub(crate) fn open_viewed_tab(ui: &mut Ui<'_>, session: &str) -> bool {
    let started = open_session_tab(&mut ui.state, &ui.prefs.new_tab_command, session);
    if started {
        frank_sidebar::lane_detail::untile(session);
        if !frank_sidebar::lane_detail::is_open() {
            ui.release_lane_view_keys();
        }
    }
    started
}

/// `/tab [label or session id]` from the side panel's composer or its view's keys. An empty `rest` opens the
/// viewed session as `open_viewed_tab` does; any other label or session opens that session, and its tile in the
/// view leaves once the program started. Says whether the program started.
pub(crate) fn open_from_view(ui: &mut Ui<'_>, rest: &str) -> bool {
    let rest = rest.trim();
    if rest.is_empty() {
        let Some(session) = crate::tab_mode::lane_view::viewed_session() else {
            ui.state
                .push_error("the chat has no session to open in a new tab yet".to_owned());
            return false;
        };
        return open_viewed_tab(ui, &session);
    }
    let started = open_session_tab(&mut ui.state, &ui.prefs.new_tab_command, rest);
    if started {
        frank_sidebar::lane_detail::untile(rest);
        if !frank_sidebar::lane_detail::is_open() {
            ui.release_lane_view_keys();
        }
    }
    started
}

/// Starts `command` for `session` in a new terminal tab and says whether it started, in one line. Each
/// argument has `{cwd}` (the chat's folder) and `{session}` replaced. The program runs with no shell; a
/// thread waits for it, so the chat keeps drawing, and a failed exit comes back as one warning line with
/// the program's stderr. It does not change or stop any session.
pub(crate) fn open_session_tab(state: &mut ChatState, command: &[String], session: &str) -> bool {
    let Some((program, args)) = command.split_first() else {
        state.push_notice(format!(
            "chat.newTabCommand is empty: run `frank --session {session}` in a terminal by hand"
        ));
        return false;
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd.display().to_string(),
        Err(error) => {
            state.push_error(format!("tab: cwd: {error}"));
            return false;
        }
    };
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.replace("{cwd}", &cwd).replace("{session}", session))
        .collect();
    match Process::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => {
            state.push_notice(format!("Started {program} to open {session} in a new tab"));
            let program = program.clone();
            let session = session.to_owned();
            // Waited for on its own thread, so the launcher never leaves a zombie and the chat never waits.
            std::thread::spawn(move || match child.wait_with_output() {
                Ok(output) if !output.status.success() => {
                    let stderr = String::from_utf8_lossy(&output.stderr)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let detail = if stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr}")
                    };
                    emit_warning(&format!(
                        "{program} failed ({}) opening {session}{detail}",
                        output.status
                    ));
                }
                Ok(_) => {}
                Err(error) => emit_warning(&format!(
                    "{program}: waiting for the new-tab command failed: {error}"
                )),
            });
            true
        }
        Err(error) => {
            state.push_error(format!("cannot start {program}: {error}"));
            false
        }
    }
}
