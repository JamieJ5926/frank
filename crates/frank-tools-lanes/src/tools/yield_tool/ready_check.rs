//! The `task.readyCheck` command: run in the lane's worktree when its `READY <sha>` claim passed the git
//! check. Only a command that ran to an exit of its own can fail the claim; one that is missing, cannot
//! start, dies by a signal or overruns its limit never does. The `FLAG ` lines of a command that passed go on
//! the lane's report as advice.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use frank_proc::process_groups::{GroupGuard, Pgid, term_group};
use frank_tool_trait::types::AgentToolResult;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::results::append_report_line;

/// How long the command may run.
pub(super) const TIME_LIMIT: Duration = Duration::from_secs(60);

/// How long the command's shell and its output may take to end once its process group is signalled.
const KILL_WAIT: Duration = Duration::from_millis(500);

/// The characters of a failing command's output that are kept, counted from the end.
const OUTPUT_CHARS: usize = 4000;

/// The `FLAG ` lines of a passing command that go on the report; the rest are counted.
const FLAG_LINES: usize = 20;

#[derive(Debug)]
pub(super) enum Outcome {
    /// The report note that carries the command's `FLAG ` lines, `None` when it printed none.
    Passed(Option<String>),
    /// The command's output.
    Failed(String),
    /// Why there is no verdict, in one line.
    NotRun(String),
}

/// Runs `command` with `sh -c` in `cwd`, in a process group of its own that does not outlive the call.
/// The shell runs under the lane's policy: it unsets `shell_unset` and sets `shell_env`, then does not
/// inherit `agent_dir_env`, the variable that names the agent directory, even if the policy names it.
pub(super) async fn run(
    command: &str,
    cwd: &Path,
    limit: Duration,
    shell_env: &[(String, String)],
    shell_unset: &[String],
    agent_dir_env: &str,
) -> Outcome {
    let mut shell = Command::new("sh");
    shell
        .args(["-c", command])
        .current_dir(cwd)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in shell_unset {
        shell.env_remove(name);
    }
    for (key, value) in shell_env {
        shell.env(key, value);
    }
    if !agent_dir_env.is_empty() {
        shell.env_remove(agent_dir_env);
    }
    let mut child = match shell.spawn() {
        Ok(child) => child,
        Err(error) => return Outcome::NotRun(format!("it could not start: {error}")),
    };
    let Some(pgid) = child.id().and_then(Pgid::new) else {
        return Outcome::NotRun("it could not start: the shell has no process id".to_owned());
    };
    let mut guard = GroupGuard::track(pgid);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (out_pipe, err_pipe) = (child.stdout.take(), child.stderr.take());
    let waited = {
        // Both pipes are read at once, so a command that fills one cannot block on it.
        let reads = async {
            tokio::join!(drain(out_pipe, &mut stdout), drain(err_pipe, &mut stderr));
        };
        tokio::pin!(reads);
        let mut drained = false;
        let waited = tokio::time::timeout(limit, async {
            tokio::select! {
                status = child.wait() => status,
                () = &mut reads => {
                    drained = true;
                    child.wait().await
                }
            }
        })
        .await;
        if waited.is_err() {
            term_group(pgid);
            let _ = tokio::time::timeout(KILL_WAIT, child.wait()).await;
        }
        // A background child of the command may still hold a pipe: ending the group closes it.
        guard.stop_stragglers(Duration::from_millis(800)).await;
        if !drained {
            // One that left the group keeps its pipe, so the output read so far is what there is.
            let _ = tokio::time::timeout(KILL_WAIT, &mut reads).await;
        }
        waited
    };
    let status = match waited {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            return Outcome::NotRun(format!("its exit status could not be read: {error}"));
        }
        Err(_) => {
            return Outcome::NotRun(format!("it did not finish in {}s", limit.as_secs()));
        }
    };
    match status.code() {
        Some(0) => Outcome::Passed(flag_note(&stdout, &stderr)),
        Some(code @ (126 | 127)) => {
            let text = output_text(&stdout, &stderr);
            let last = text.lines().rfind(|line| !line.trim().is_empty());
            Outcome::NotRun(match last {
                Some(line) => format!("exit status {code}: {}", line.trim()),
                None => format!("exit status {code}, no output"),
            })
        }
        Some(code) => {
            let text = output_text(&stdout, &stderr);
            Outcome::Failed(if text.is_empty() {
                format!("exit status {code}, no output")
            } else {
                text
            })
        }
        None => Outcome::NotRun("it was killed by a signal".to_owned()),
    }
}

/// Appends `note` to an accepted `READY` report and stamps the marker `lane_report` reads this result's report by,
/// in place of the call's arguments, which lack the note. `refused` counts the refusals of the failing check the
/// report was accepted over: 0 when the check passed.
pub(super) fn append_ready_note(accepted: &mut AgentToolResult, refused: u32, note: &str) {
    append_report_line(accepted, note);
    let details = accepted.details.get_or_insert_with(|| json!({}));
    details["yield"]["ready_accepted_over"] = json!(refused);
}

/// The report note for the lines of a passing command that start with `FLAG `, at most `FLAG_LINES` of them.
fn flag_note(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let (stdout, stderr) = (
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr),
    );
    let flags: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| line.starts_with("FLAG "))
        .collect();
    if flags.is_empty() {
        return None;
    }
    let mut note =
        "yield: the ready check passed and flagged (advisory, a person decides):".to_owned();
    for flag in flags.iter().take(FLAG_LINES) {
        note.push('\n');
        note.push_str(flag.trim_end());
    }
    if flags.len() > FLAG_LINES {
        note.push_str(&format!(
            "\n... and {} more FLAG line(s)",
            flags.len() - FLAG_LINES
        ));
    }
    Some(note)
}

/// Appends everything `pipe` yields to `into`; what was read stays there when the future is dropped.
async fn drain(pipe: Option<impl AsyncRead + Unpin>, into: &mut Vec<u8>) {
    let Some(mut pipe) = pipe else {
        return;
    };
    while pipe.read_buf(into).await.is_ok_and(|read| read > 0) {}
}

/// Stdout then stderr, trimmed, cut to the last `OUTPUT_CHARS` characters.
fn output_text(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(stderr);
    if !stderr.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(stderr.trim());
    }
    if let Some((start, _)) = text.char_indices().rev().nth(OUTPUT_CHARS - 1) {
        text.drain(..start);
    }
    text
}
