//! The reply a finished command reaches the model in: its exit code, what it printed, and the
//! notice that says what was cut and where the full output is.

use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::AgentToolResult;
use frank_types::{TextContent, UserContent};
use serde_json::json;

use super::output::Output;
use super::{BashTool, NAME};
use frank_fmt::format::OMISSION_MARKER;

pub(crate) enum Stop {
    Aborted,
    TimedOut,
    /// The shell exited before the deadline and a background child kept the output pipes open, so
    /// the deadline ended the drain. The shell's exit status stands.
    CutAtDeadline,
    /// A signal Frank did not send for this call ended the shell, so the command did not finish.
    Signalled,
}

fn append_status(text: String, status: &str) -> String {
    if text.is_empty() {
        status.to_owned()
    } else {
        format!("{text}\n\n{status}")
    }
}

/// The one-line fold a suppressed call replies with. A hook that rewrites a call's arguments, or
/// the `suppressOutput` setting, uses it so a long or noisy command leaves a single row.
pub fn suppressed_output_line(label: &str) -> String {
    let label = label.trim();
    if label.is_empty() {
        "hook output suppressed".to_owned()
    } else {
        format!("hook output suppressed: {label}")
    }
}

pub(crate) fn wall_time_since(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

/// Whether the raw command names a search program: a whole word `grep`, `egrep`, `fgrep`, `rg`,
/// `find` or `fd`, with an optional leading path or backslash, not directly after a single `|`. A
/// search word inside quotes, a comment or a heredoc also counts, which only adds a harmless hint.
fn is_search(command: &str) -> bool {
    let is_separator = |c: char| c.is_ascii_whitespace() || "'\"`;&|()<>{}$=".contains(c);
    let mut start = 0;
    for word in command.split(is_separator) {
        let before = command[..start].trim_end();
        start += word.len() + 1;
        let program = word.rsplit('/').next().unwrap_or(word).trim_start_matches('\\');
        let after_pipe = before.ends_with('|') && !before.ends_with("||");
        if !after_pipe && matches!(program, "grep" | "egrep" | "fgrep" | "rg" | "find" | "fd") {
            return true;
        }
    }
    false
}

/// The sentence a timed-out command's reply ends with. A search takes the grep tool on a narrower path,
/// never a longer deadline; any other command is told only that a build or gate names its own `timeout`.
/// `async` is named only where the caller can start a job: the jobs tool is offered and the command runs
/// here, not on a guest or in a pty.
pub(crate) fn timeout_hint(async_offered: bool, command: &str) -> String {
    let long = if async_offered {
        "`async: true` and its own `timeout` in seconds"
    } else {
        "its own `timeout` in seconds"
    };
    let build = format!("Only a build or gate takes {long}.");
    if is_search(command) {
        format!("A search gets no longer deadline: use the grep tool, which respects .gitignore, on a narrower path. {build}")
    } else {
        build
    }
}

/// The line a failed command that ran in the box gets when its output shows a network failure: the model reruns it with
/// `leaveProject`, which asks the user before the box is let go.
const NETWORK_HINT: &str = "this ran without the network; run it again with leaveProject: true to ask for it";

/// The texts a command prints when its own network call fails, matched case-insensitively. The list is narrow on
/// purpose: a failure that prints none of them gets no hint.
const NETWORK_FAILURES: &[&str] = &[
    "could not resolve host",
    "nodename nor servname",
    "name or service not known",
    "temporary failure in name resolution",
    "network is unreachable",
    "getaddrinfo",
    "enotfound",
    "eai_again",
    "fetch failed",
    "connect eperm",
    "urlopen error",
];

/// Whether a command's printed output shows a failed network call: one of [`NETWORK_FAILURES`], or Python's
/// `[Errno 1] Operation not permitted` on a socket or a connect, which the box's network denial raises.
fn network_failed(output: &Output) -> bool {
    [output.head.as_str(), output.text.as_str()].into_iter().any(|text| {
        let text = text.to_ascii_lowercase();
        NETWORK_FAILURES.iter().any(|needle| text.contains(needle))
            || (text.contains("errno 1] operation not permitted")
                && ["socket", "urllib", "http", "connect"].iter().any(|word| text.contains(word)))
    })
}

/// `text` with the network hint on its own line when `offline`.
fn network_hint(text: String, offline: bool) -> String {
    if offline {
        append_status(text, NETWORK_HINT)
    } else {
        text
    }
}

impl BashTool {
    /// The error a stopped command returns: the abort notice on its first line, then its output so
    /// far, or the one-line fold when the call was quiet. It carries no exit code, because an aborted
    /// job may not have one yet.
    pub(super) fn aborted(&self, output: Output, suppress: bool) -> anyhow::Error {
        let text = self.reply_body(output, suppress, "");
        if text.is_empty() {
            anyhow!("Command aborted")
        } else {
            anyhow!("Command aborted\n\n{text}")
        }
    }

    /// Builds the reply for a finished command: the bail when it was stopped, else its output,
    /// its details and its exit status. `release_offered` is whether the call ran in a box an approval
    /// can release, so a network failure in it gets the hint to rerun with `leaveProject`.
    /// The arguments are the separate parts of one reply, and a struct for them would only move the list.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle(
        &self,
        output: Output,
        stop: Option<Stop>,
        command: &str,
        timeout: Option<f64>,
        code: i32,
        wall_time_seconds: f64,
        suppress: bool,
        async_offered: bool,
        release_offered: bool,
    ) -> Result<AgentToolResult> {
        match stop {
            Some(Stop::Aborted) => return Err(self.aborted(output, suppress)),
            Some(Stop::TimedOut) => {
                let Some(secs) = timeout else {
                    unreachable!("a deadline exists only when a timeout was given")
                };
                let offline = release_offered && network_failed(&output);
                let status = append_status(
                    self.reply_body(output, suppress, ""),
                    &format!(
                        "Command timed out after {secs} seconds. {}",
                        timeout_hint(async_offered, command)
                    ),
                );
                bail!("{}", network_hint(status, offline))
            }
            Some(Stop::CutAtDeadline | Stop::Signalled) | None => {}
        }
        let mut details = json!({
            "truncated": output.truncated,
            "exitCode": code,
            "wallTimeSeconds": wall_time_seconds,
        });
        if let Some(handle) = &output.full_output_handle {
            details["fullOutputHandle"] = json!(handle);
        }
        let is_error = code != 0;
        let offline = is_error && release_offered && network_failed(&output);
        let mut text = self.reply_body(output, suppress, "(no output)");
        if matches!(stop, Some(Stop::CutAtDeadline)) {
            text = append_status(
                text,
                &format!(
                    "Command exited with code {code}; output cut at the deadline because a background process kept the pipe open."
                ),
            );
        } else if matches!(stop, Some(Stop::Signalled)) {
            let signal = crate::jobs::signal_name(code)
                .map_or_else(|| format!("signal {}", code - 128), |name| format!("signal {name}"));
            text = append_status(
                text,
                &format!("Command was ended by {signal} and did not finish (exit code {code})"),
            );
        } else if is_error {
            text = append_status(text, &format!("Command exited with code {code}"));
        }
        text = network_hint(text, offline);
        if suppress {
            details["suppressed"] = json!(true);
        }
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: Some(details),
            is_error,
            terminate: false,
        })
    }

    /// The body of a reply that prints a command's output: the one-line fold when the call was quiet,
    /// else what it printed, with `empty` when there is none. Every reply that prints output goes through
    /// here, so a stopped or timed-out call keeps a quiet call quiet.
    fn reply_body(&self, output: Output, suppress: bool, empty: &str) -> String {
        if suppress {
            suppressed_output_line(NAME.as_str())
        } else {
            self.render(output, empty)
        }
    }

    /// The text the model sees: the surviving tail, or `empty` when there is none, followed by
    /// the notice that says what was cut and where the full output is.
    pub(super) fn render(&self, output: Output, empty: &str) -> String {
        let notice = output.notice(self.limits.max_bytes);
        let mut text = if output.head.is_empty() {
            if output.text.is_empty() {
                empty.to_owned()
            } else {
                output.text
            }
        } else {
            format!("{}{}{}", output.head, OMISSION_MARKER, output.text)
        };
        if let Some(notice) = notice {
            text.push_str(&notice);
        }
        text
    }
}
