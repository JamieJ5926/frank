//! Actions: read-only commands an advisor note's `DO NOW` lines may run, and the `<fact>` records
//! attached to the advisory.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use frank_agent::hooks::command::{Drained, PIPE_JOIN_LIMIT, drain};
use frank_proc::process_groups::{GroupGuard, Pgid, kill_group};
use frank_settings::actions::{ActionSpec, ActionsSettings};

/// The longest an action may run: one day. Caps the timeout so the deadline cannot overflow `Instant`.
const MAX_ACTION_TIMEOUT_MS: u64 = 86_400_000;

/// One action's run: what ran, how it exited and the output head it produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    pub action: String,
    pub argv: String,
    pub exit: String,
    pub ms: u128,
    pub bytes: usize,
    pub lines: usize,
    pub truncated: bool,
    pub output: String,
}

/// Runs one action's `argv` through the read-only sandbox in `cwd` and records what it did.
/// `poll` is how often the wait loop checks whether the child exited, from `hooks.pollMs`.
pub fn run_action(
    spec: &ActionSpec,
    timeout_ms: u64,
    output_max_bytes: usize,
    cwd: &Path,
    poll: Duration,
) -> Fact {
    // Lifted from crates/frank-extensions/src/command_hooks.rs (fn run, end_group, join_reader)
    let started = Instant::now();
    let argv = spec.argv.join(" ");
    let Some((program, args)) = spec.argv.split_first() else {
        return fact_of(argv, "spawn-error".to_owned(), started, Vec::new(), false);
    };
    let sandbox = frank_sandbox::Sandbox::new(
        frank_sandbox::SandboxMode::ReadOnly,
        cwd,
        &[],
        false,
    );
    // An unsupported sandbox (off macOS, or no sandbox-exec) lands here: its refusal is this
    // action's output, and the reply still goes on.
    let mut command = match sandbox.command(Path::new(program), cwd) {
        Ok(command) => command.into_std(),
        Err(error) => {
            let refusal = format!("{error:#}").into_bytes();
            return fact_of(argv, "spawn-error".to_owned(), started, refusal, false);
        }
    };
    command.args(args).current_dir(cwd).env_clear();
    for name in ["PATH", "HOME", "TMPDIR", "FRANK_CODING_AGENT_DIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return fact_of(argv, "spawn-error".to_owned(), started, Vec::new(), false),
    };
    let Some(pgid) = Pgid::new(child.id()) else {
        let _ = child.kill();
        let _ = child.wait();
        return fact_of(argv, "spawn-error".to_owned(), started, Vec::new(), false);
    };
    // `kill_all` only reaches groups this guard tracks, so a signal to Frank still ends the action.
    let _group = GroupGuard::track(pgid);
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            kill_group(pgid);
            let _ = child.wait();
            return fact_of(argv, "spawn-error".to_owned(), started, Vec::new(), false);
        }
    };
    let reader = drain(stdout, output_max_bytes);
    let timeout = Duration::from_millis(timeout_ms.min(MAX_ACTION_TIMEOUT_MS));
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A background child that outlived the command still holds the pipe until the group dies.
                kill_group(pgid);
                let join_by = deadline.min(Instant::now() + PIPE_JOIN_LIMIT);
                let Some(read) = join_reader(reader, join_by, poll) else {
                    return fact_of(argv, "pipe-open".to_owned(), started, Vec::new(), false);
                };
                let Ok(answered) = read else {
                    return fact_of(argv, "read-error".to_owned(), started, Vec::new(), false);
                };
                let exit = status
                    .code()
                    .map_or_else(|| status.to_string(), |code| code.to_string());
                return fact_of(argv, exit, started, answered.bytes, answered.exceeded);
            }
            Ok(None) if Instant::now() >= deadline => {
                end_group(pgid, &mut child);
                return fact_of(argv, "timeout".to_owned(), started, Vec::new(), false);
            }
            Ok(None) => std::thread::sleep(poll),
            Err(_) => {
                end_group(pgid, &mut child);
                let _ = join_reader(reader, deadline.min(Instant::now() + PIPE_JOIN_LIMIT), poll);
                return fact_of(argv, "wait-error".to_owned(), started, Vec::new(), false);
            }
        }
    }
}

/// Builds a `Fact` from the bytes an action's output pipe kept and whether it ran past the cap.
fn fact_of(argv: String, exit: String, started: Instant, bytes: Vec<u8>, truncated: bool) -> Fact {
    let byte_count = bytes.len();
    let output = String::from_utf8_lossy(&bytes).into_owned();
    Fact {
        action: String::new(),
        argv,
        exit,
        ms: started.elapsed().as_millis(),
        bytes: byte_count,
        lines: output.lines().count(),
        truncated,
        output,
    }
}

/// The facts for the actions whose `advisor_match` is a substring of a `DO NOW` line of `note`,
/// in list order and at most `actions.max_per_note` of them.
pub fn facts_for_note(
    note: &str,
    actions: &ActionsSettings,
    cwd: &Path,
    poll: Duration,
) -> Vec<Fact> {
    if !actions.enabled {
        return Vec::new();
    }
    let do_now: Vec<&str> = note
        .lines()
        .filter(|line| line.trim_start().starts_with("DO NOW"))
        .collect();
    let matched: Vec<(String, &ActionSpec)> = actions
        .list
        .iter()
        .filter(|(_, spec)| {
            // An empty match is a substring of every line, so it would run on every note.
            !spec.advisor_match.is_empty()
                && do_now.iter().any(|line| line.contains(&spec.advisor_match))
        })
        .take(actions.max_per_note)
        .map(|(id, spec)| (id.clone(), spec))
        .collect();
    if matched.is_empty() {
        return Vec::new();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = matched
            .iter()
            .map(|(id, spec)| {
                scope.spawn(move || {
                    let mut fact =
                        run_action(spec, actions.timeout_ms, actions.output_max_bytes, cwd, poll);
                    fact.action = id.clone();
                    fact
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("action thread panicked"))
            .collect()
    })
}

/// The advisory envelope: the note, then one `<fact>` per matched action when `actions.advisor` is on.
/// `poll_ms` is `hooks.pollMs`, the wait loop's check interval (at least 1 ms).
pub fn advisory_text(note: &str, actions: &ActionsSettings, cwd: &Path, poll_ms: u64) -> String {
    let poll = Duration::from_millis(poll_ms.max(1));
    let facts: Vec<String> = if actions.advisor {
        facts_for_note(note, actions, cwd, poll).iter().map(render_fact).collect()
    } else {
        Vec::new()
    };
    if facts.is_empty() {
        format!("<advisory>\n{note}\n</advisory>")
    } else {
        format!("<advisory>\n{note}\n{}\n</advisory>", facts.join("\n"))
    }
}

/// The `<fact>` element an advisory carries for one action's run.
pub fn render_fact(fact: &Fact) -> String {
    format!(
        "<fact action=\"{}\" argv=\"{}\" exit=\"{}\" ms=\"{}\" bytes=\"{}\" lines=\"{}\" truncated=\"{}\">\n{}\n</fact>",
        fact.action,
        fact.argv,
        fact.exit,
        fact.ms,
        fact.bytes,
        fact.lines,
        fact.truncated,
        fact.output,
    )
}

fn end_group(pgid: Pgid, child: &mut std::process::Child) {
    kill_group(pgid);
    let _ = child.wait();
}

/// The drained pipe, or `None` when the pipe is still open at `deadline`.
fn join_reader(
    reader: JoinHandle<std::io::Result<Drained>>,
    deadline: Instant,
    poll: Duration,
) -> Option<std::io::Result<Drained>> {
    while !reader.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(poll);
    }
    reader.join().ok()
}
