use std::env;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use frank_fmt::text::first_nonblank_line;
use frank_types::hook::{HookOutput, HookRequest};
use tokio_util::sync::CancellationToken;

use frank_proc::process_groups::{GroupGuard, Pgid, kill_group};
use frank_proc::shell_quote;
/// How long a hook's output pipes may stay open after its process group is gone.
/// Role command hooks use the same bound, so a grandchild that left the group cannot
/// hold either runner past the timeout.
pub const PIPE_JOIN_LIMIT: Duration = Duration::from_millis(500);
/// How much of a hook's first stderr line a failure report keeps.
const STDERR_REPORT_CHARS: usize = 200;
/// How many bytes one read of a hook's pipe asks for.
const DRAIN_CHUNK: usize = 8192;
/// The one-shot runner's file name, under `ext-ts/`.
const RUNNER_FILE: &str = "frank-ts-hook-runner.ts";
/// The plugin hook runner's file name, under `ext-ts/`, beside the one-shot runner.
const PLUGIN_RUNNER_FILE: &str = "frank-opencode-hook-runner.ts";

/// What one handler returned for one request.
#[derive(Debug)]
pub enum HandlerOutcome {
    /// The hook answered.
    Output(Box<HookOutput>),
    /// The hook had no opinion.
    NoOutput,
    /// The hook failed. `report` is one line, never a newline.
    Failed { report: String },
    /// The hook ran past its deadline and was killed. The bus treats it as `Failed`.
    TimedOut { report: String },
}

/// The swappable side of the bus. `handle` never panics and never halts the bus.
pub trait Handler: Send + Sync {
    fn name(&self) -> &str;
    fn handle(&self, request: &HookRequest) -> HandlerOutcome;

    /// `handle`, watching `cancel`. A cancel kills a command hook's process group and returns.
    /// The default ignores the token, so a handler that cannot stop still answers.
    fn handle_with(&self, request: &HookRequest, cancel: &CancellationToken) -> HandlerOutcome {
        let _ = cancel;
        self.handle(request)
    }
}

/// `sh -c <command>`, the request JSON on stdin, stdout parsed as the event's `HookOutput`.
pub struct CommandHandler {
    name: String,
    command: String,
    timeout: Duration,
    max_output_bytes: usize,
    /// How often the runner checks whether the child exited.
    poll: Duration,
}

impl CommandHandler {
    pub fn new(
        command: impl Into<String>,
        timeout: Duration,
        max_output_bytes: usize,
        poll: Duration,
    ) -> Self {
        let command = command.into();
        Self::named(command.clone(), command, timeout, max_output_bytes, poll)
    }

    /// A handler that reports itself as `name`, the name `hooks-disabled.txt` matches.
    pub fn named(
        name: impl Into<String>,
        command: impl Into<String>,
        timeout: Duration,
        max_output_bytes: usize,
        poll: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            command: command.into(),
            timeout,
            max_output_bytes,
            poll,
        }
    }
}

impl Handler for CommandHandler {
    fn name(&self) -> &str {
        &self.name
    }

    fn handle(&self, request: &HookRequest) -> HandlerOutcome {
        self.handle_with(request, &CancellationToken::new())
    }

    fn handle_with(&self, request: &HookRequest, cancel: &CancellationToken) -> HandlerOutcome {
        let body = match serde_json::to_vec(request) {
            Ok(body) => body,
            Err(error) => return failed(format!("could not encode the request: {error}")),
        };
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(&self.command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return failed(format!("could not start: {error}")),
        };
        let Some(pgid) = Pgid::new(child.id()) else {
            return failed("could not start: the command has no process group id".to_owned());
        };
        // A hook outliving Frank on a signal is killed by `kill_all`, which only knows tracked
        // groups.
        let _group = GroupGuard::track(pgid);

        // A hook may exit without reading its request. Its exit status decides the outcome, so a
        // failed write is not reported.
        if let Some(mut stdin) = child.stdin.take() {
            thread::spawn(move || {
                let _ = stdin.write_all(&body);
            });
        }
        let stdout = child
            .stdout
            .take()
            .map(|pipe| drain(pipe, self.max_output_bytes));
        let stderr = child
            .stderr
            .take()
            .map(|pipe| drain(pipe, self.max_output_bytes));

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if cancel.is_cancelled() || Instant::now() >= deadline => {
                    kill_group(pgid);
                    let _ = child.wait();
                    if cancel.is_cancelled() {
                        return failed("cancelled".to_owned());
                    }
                    return HandlerOutcome::TimedOut {
                        report: format!("timed out after {} ms", self.timeout.as_millis()),
                    };
                }
                Ok(None) => thread::sleep(self.poll),
                Err(error) => return failed(format!("could not wait for the hook: {error}")),
            }
        };
        // A background child that outlived the hook may still hold the pipes open, so the group
        // goes too before the pipes are drained.
        kill_group(pgid);
        let deadline = Instant::now() + PIPE_JOIN_LIMIT;
        let stdout = match join(stdout, deadline, self.poll) {
            Ok(drained) => drained,
            Err(report) => return failed(report),
        };
        let stderr = match join(stderr, deadline, self.poll) {
            Ok(drained) => drained,
            Err(report) => return failed(report),
        };

        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&stderr.bytes);
            let detail = first_nonblank_line(&stderr_text)
                .map(|line| line.chars().take(STDERR_REPORT_CHARS).collect::<String>())
                .map(|line| format!(": {line}"))
                .unwrap_or_default();
            return failed(match status.code() {
                Some(code) => format!("exited with status {code}{detail}"),
                None => format!("terminated by a signal{detail}"),
            });
        }
        if stdout.exceeded {
            return failed(over_cap_report(self.max_output_bytes));
        }
        let text = String::from_utf8_lossy(&stdout.bytes);
        let text = text.trim();
        if text.is_empty() {
            return HandlerOutcome::NoOutput;
        }
        match serde_json::from_str::<HookOutput>(text) {
            Ok(output) => HandlerOutcome::Output(Box::new(output)),
            Err(error) => failed(format!("stdout is not a hook output: {error}")),
        }
    }
}

fn failed(report: String) -> HandlerOutcome {
    HandlerOutcome::Failed { report }
}

/// What a hook's pipe held: its first `max_output_bytes` bytes, and whether it ran past them.
#[derive(Default)]
pub struct Drained {
    pub bytes: Vec<u8>,
    pub exceeded: bool,
}

/// Reads a hook pipe to its end in chunks and keeps its first `max_output_bytes` bytes. Past that
/// the rest is read and dropped, so the hook never blocks on a full pipe.
pub fn drain<R: Read + Send + 'static>(
    mut pipe: R,
    max_output_bytes: usize,
) -> JoinHandle<io::Result<Drained>> {
    thread::spawn(move || {
        let mut drained = Drained::default();
        let mut chunk = [0u8; DRAIN_CHUNK];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return Ok(drained),
                Ok(read) => {
                    let room = max_output_bytes - drained.bytes.len();
                    drained.exceeded |= read > room;
                    drained.bytes.extend_from_slice(&chunk[..read.min(room)]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    })
}

/// The report a hook gets when its stdout runs past `max_output_bytes`. Both runners give it.
pub fn over_cap_report(max_output_bytes: usize) -> String {
    format!("hook stdout exceeds hooks.outputMaxBytes ({max_output_bytes} bytes)")
}

/// The drained pipe, waiting no later than `deadline`. A pipe still open then, held by a
/// descendant that left the process group, is a failure; so is a read that failed.
fn join(
    reader: Option<JoinHandle<io::Result<Drained>>>,
    deadline: Instant,
    poll: Duration,
) -> Result<Drained, String> {
    let Some(reader) = reader else {
        return Ok(Drained::default());
    };
    while !reader.is_finished() {
        if Instant::now() >= deadline {
            return Err("left its output pipe open".to_owned());
        }
        thread::sleep(poll);
    }
    match reader.join() {
        Ok(Ok(drained)) => Ok(drained),
        Ok(Err(error)) => Err(format!("cannot read the hook's output: {error}")),
        Err(_) => Err("the output reader stopped".to_owned()),
    }
}

/// The command that runs one hook file: the Bun runner for `.ts`/`.js` (the plugin runner for a
/// file with the plugin suffix), `sh <path>` otherwise.
pub fn hook_command(runner: &HookRunner, path: &Path) -> String {
    let quoted = shell_quote(&path.to_string_lossy());
    match path.extension().and_then(OsStr::to_str) {
        Some("ts" | "js") => {
            let script = if has_plugin_suffix(path) {
                runner.runner.with_file_name(PLUGIN_RUNNER_FILE)
            } else {
                runner.runner.clone()
            };
            format!(
                "{} {} {quoted}",
                shell_quote(&runner.bun),
                shell_quote(&script.to_string_lossy()),
            )
        }
        _ => format!("sh {quoted}"),
    }
}

fn has_plugin_suffix(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.ends_with(".opencode.ts"))
}

/// Where the one-shot runner is, and the Bun command that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRunner {
    pub bun: String,
    pub runner: PathBuf,
}

/// Where the one-shot runner is: `FRANK_TS_HOOK_RUNNER` when set, else beside the binary
/// (`<exe dir>/ext-ts/frank-ts-hook-runner.ts`), else the checkout's `assets/ext-ts/`
/// in developer builds only.
pub fn find_hook_runner(bun: &str) -> Option<HookRunner> {
    let runner = env::var_os("FRANK_TS_HOOK_RUNNER")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let beside = env::current_exe()
                .ok()?
                .parent()?
                .join("ext-ts")
                .join(RUNNER_FILE);
            if beside.is_file() {
                return Some(beside);
            }
            #[cfg(not(frank_dist))]
            {
                let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../assets/ext-ts")
                    .join(RUNNER_FILE);
                checkout.is_file().then_some(checkout)
            }
            #[cfg(frank_dist)]
            {
                None
            }
        })?;
    Some(HookRunner {
        bun: bun.to_owned(),
        runner,
    })
}
