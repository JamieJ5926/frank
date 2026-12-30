use std::io::{Read, Write};
use std::process::{Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use frank_fmt::text::first_nonblank_line;
use frank_types::{AssistantContent, Message};

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Copy,
    timing: Timing::Immediate,
    name: "copy",
    description: "Copy last agent message to clipboard",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/copy`: sends the last assistant reply to `chat.copyCommand` on a blocking thread. The loop
/// reports the outcome when the copy ends.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    let Some(text) = last_reply(&chat.branch_messages()) else {
        ui.state
            .push_notice(ui.look.theme.copy_empty_notice.clone());
        return true;
    };
    let command = ui.prefs.copy_command.clone();
    ui.copying_selection = false;
    ui.copy_task = Some(tokio::task::spawn_blocking(move || {
        to_clipboard(&text, &command)
    }));
    true
}

/// The text of the newest assistant reply with a non-blank text block, its non-blank text blocks
/// joined by newlines. Tool calls and thinking do not count, and neither do blank blocks, which
/// the transcript hides.
pub(in crate) fn last_reply(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        let Message::Assistant(reply) = message else {
            return None;
        };
        let texts: Vec<&str> = reply
            .content
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(text) if !text.text.trim().is_empty() => {
                    Some(text.text.as_str())
                }
                _ => None,
            })
            .collect();
        (!texts.is_empty()).then(|| texts.join("\n"))
    })
}

/// Runs `command` with `text` on its stdin, the way `/copy` does. The command splits on spaces
/// into a program and its arguments, with no shell. A run that goes past five seconds is killed.
pub(in crate) fn to_clipboard(text: &str, command: &str) -> Result<(), String> {
    const WAIT: Duration = Duration::from_secs(5);
    const POLL_MS: u64 = 5;
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        return Err("chat.copyCommand is empty".to_owned());
    };
    let mut child = Process::new(program)
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {program}: {error}"))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let text = text.to_owned();
    thread::spawn(move || {
        let _ = stdin.write_all(text.as_bytes());
    });
    // Drained while the child runs, so a copy program that writes more than a pipe buffer to
    // stderr cannot block on it and look hung.
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
    let stderr_reader = thread::spawn(move || {
        let mut stderr = String::new();
        let _ = stderr_pipe.read_to_string(&mut stderr);
        stderr
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let stderr = stderr_reader.join().unwrap_or_default();
                let first = first_nonblank_line(&stderr);
                return Err(
                    first.map_or_else(|| format!("{program} exited with {status}"), str::to_owned)
                );
            }
            Ok(None) if started.elapsed() < WAIT => thread::sleep(Duration::from_millis(POLL_MS)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} did not exit within 5 seconds"));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("waiting for {program} failed: {error}"));
            }
        }
    }
}
