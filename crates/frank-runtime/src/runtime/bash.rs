//! The `!` and `!!` runs: a command the user types into the chat input, run in the bash shell
//! without a model turn. Its output is kept as a head and a tail and recorded as one
//! `bash_execution` entry.

use frank_settings::bash::BashSettings;
use std::collections::VecDeque;
use std::pin::pin;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use frank_types::hook::{UserBashInput, UserBashResult};
use frank_proc::process_groups::{GroupGuard, Pgid, kill_group, new_session};
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

use super::{Chat, bash_config_for_settings};
use frank_machine::host::shell::{exit_code, find_on_path, resolve_shell};
use frank_sandbox::{Sandbox, SandboxMode};
use frank_session::session::entries::BashRun;
use frank_tools::jobs::JobRequest;

impl Chat {
    /// Runs `command` in the app's bash shell from the chat's working directory, streaming each
    /// chunk of output to `on_chunk`, and records one `bash_execution` entry as a child of the leaf.
    /// `exclude_from_context` is `!!`: the entry is still written, but yields no context message.
    /// Cancelling `cancel` kills the shell's process group and leaves exit_code None, cancelled true.
    /// The `user_bash` hooks run first: the first that answers stands in for the shell, and one
    /// that fails means the command is not run.
    /// A line that ends in one `&` starts a background job and returns at once with its id as the output.
    pub async fn run_bash(
        &self,
        command: &str,
        exclude_from_context: bool,
        on_chunk: &mut dyn FnMut(&str),
        cancel: &CancellationToken,
    ) -> Result<BashRun> {
        let generation = self.shared.generation();
        let setup = &generation.setup;
        let hooks = self.registry.hooks(&self.root);
        if !hooks.session.is_empty() {
            let input = UserBashInput {
                command: command.to_owned(),
                exclude_from_context,
                cwd: setup.cwd.display().to_string(),
            };
            let answer: Result<Option<UserBashResult>, String> = self
                .while_serving(async {
                    for hook in hooks.session.iter() {
                        if cancel.is_cancelled() {
                            break;
                        }
                        if let Some(result) = hook.user_bash(&input, cancel).await? {
                            return Ok(Some(result));
                        }
                    }
                    Ok::<_, String>(None)
                })
                .await;
            let run = if cancel.is_cancelled() {
                Some(BashRun {
                    command: input.command,
                    output: String::new(),
                    exit_code: None,
                    cancelled: true,
                    exclude_from_context,
                    truncated: false,
                })
            } else {
                answer.map_err(|text| anyhow!(text))?.map(|result| {
                    let mut output = result.output;
                    if let Some(path) = result.full_output_path {
                        if !output.is_empty() && !output.ends_with('\n') {
                            output.push('\n');
                        }
                        output.push_str(&format!("[Full output: {path}]"));
                    }
                    if !output.is_empty() {
                        on_chunk(&output);
                    }
                    BashRun {
                        command: input.command,
                        output,
                        exit_code: result.exit_code,
                        cancelled: result.cancelled,
                        exclude_from_context,
                        truncated: result.truncated,
                    }
                })
            };
            if let Some(run) = run {
                self.record_bash(&run)?;
                return Ok(run);
            }
        }
        let daemon_env = super::chat::daemon_socket_env(setup);
        let bash = bash_config_for_settings(
            &setup.bash,
            setup.loaded.settings.shell_path.as_deref(),
            setup.loaded.settings.get::<BashSettings>(),
            setup
                .loaded
                .settings
                .get::<frank_settings::pretty::PrettySettings>(),
            &setup.app.agent_dir_env,
            &daemon_env,
        )?;
        let shell = resolve_shell(&bash.shell, |path| path.exists(), find_on_path)?;
        if let Some(job) = background_command(command) {
            let config = self.jobs.config();
            let request = JobRequest {
                command: job.to_owned(),
                raw_command: command.to_owned(),
                shell,
                shell_flag: bash.shell_flag,
                cwd: setup.cwd.clone(),
                env: bash.daemon_env,
                unset: Some(bash.agent_dir_env).filter(|name| !name.is_empty()).into_iter().collect(),
                // The deadline of a foreground run: `bash.defaultTimeoutSecs` is for the agent's calls.
                timeout: Some(Duration::from_secs_f64(bash.max_timeout_secs)),
                handover_on_timeout: false,
                stdin: false,
                proc_headroom: config.proc_headroom,
                tool_nice: config.tool_nice,
                read_chunk_bytes: bash.read_chunk_bytes,
                sandbox: Sandbox::new(SandboxMode::Off, &setup.cwd, &[], false),
                settle: None,
                uncounted: false,
                pty: None,
                suppress: false,
            };
            let id = self.jobs.start_cancellable(request, cancel).await?;
            if exclude_from_context {
                self.jobs.disown(&id)?;
            }
            let run = BashRun {
                command: command.to_owned(),
                output: format!("Started background job {id}"),
                exit_code: None,
                cancelled: false,
                exclude_from_context,
                truncated: false,
            };
            on_chunk(&run.output);
            self.record_bash(&run)?;
            return Ok(run);
        }

        let mut spec = Command::new(&shell);
        if !bash.agent_dir_env.is_empty() {
            spec.env_remove(&bash.agent_dir_env);
        }
        spec.envs(bash.daemon_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        spec.arg(&bash.shell_flag).arg(command).current_dir(&setup.cwd);
        let mut process = new_session(
            spec,
            self.jobs.config().proc_headroom,
            self.jobs.config().tool_nice,
        )
        .with_context(|| format!("starting shell {}", shell.display()))?;
        process
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process
            .spawn()
            .with_context(|| format!("starting shell {}", shell.display()))?;

        let pgid = child
            .id()
            .and_then(Pgid::new)
            .context("the shell exited before it was tracked")?;
        let mut group = GroupGuard::track(pgid);
        let mut stdout = child
            .stdout
            .take()
            .context("the shell's stdout was not piped")?;
        let mut stderr = child
            .stderr
            .take()
            .context("the shell's stderr was not piped")?;
        let exit_grace = Duration::from_millis(bash.exit_grace_ms);
        let mut deadline = pin!(sleep(Duration::from_secs_f64(bash.max_timeout_secs)));
        let mut grace = pin!(sleep(exit_grace));
        let mut output = Output::new(bash.stream_head_bytes, bash.stream_tail_bytes);
        let mut out_chunk = vec![0u8; bash.read_chunk_bytes];
        let mut err_chunk = vec![0u8; bash.read_chunk_bytes];
        let (mut stdout_open, mut stderr_open, mut grace_over) = (true, true, false);
        let mut exit: Option<ExitStatus> = None;
        let mut killed = false;
        let mut cancelled = false;

        let status = loop {
            if let Some(status) = exit
                && (grace_over || (!stdout_open && !stderr_open))
            {
                break status;
            }
            tokio::select! {
                read = stdout.read(&mut out_chunk), if stdout_open => match read {
                    Ok(n) if n > 0 => {
                        output.append(Stream::Out, &out_chunk[..n], on_chunk);
                        if !killed {
                            grace.as_mut().reset(Instant::now() + exit_grace);
                        }
                    }
                    _ => stdout_open = false,
                },
                read = stderr.read(&mut err_chunk), if stderr_open => match read {
                    Ok(n) if n > 0 => {
                        output.append(Stream::Err, &err_chunk[..n], on_chunk);
                        if !killed {
                            grace.as_mut().reset(Instant::now() + exit_grace);
                        }
                    }
                    _ => stderr_open = false,
                },
                waited = child.wait(), if exit.is_none() => {
                    exit = Some(waited.context("waiting for the shell")?);
                    grace.as_mut().reset(Instant::now() + exit_grace);
                }
                // Reset by each chunk and by the exit, but not after a kill: a writer outside the
                // group must not keep the run busy once it has been stopped.
                () = &mut grace, if exit.is_some() => grace_over = true,
                () = &mut deadline, if !killed => {
                    kill_group(pgid);
                    killed = true;
                    cancelled = true;
                }
                () = cancel.cancelled(), if !killed => {
                    kill_group(pgid);
                    killed = true;
                    cancelled = true;
                }
            }
        };

        group
            .stop_stragglers(Duration::from_millis(self.jobs.config().kill_grace_ms))
            .await;
        let (text, truncated) = output.finish(on_chunk);
        let run = BashRun {
            command: command.to_owned(),
            output: text,
            exit_code: (!cancelled).then(|| exit_code(status)),
            cancelled,
            exclude_from_context,
            truncated,
        };
        self.record_bash(&run)?;
        Ok(run)
    }

    /// Records `run` as one entry and rebuilds the agent's transcript with it.
    fn record_bash(&self, run: &BashRun) -> Result<()> {
        self.session.borrow_mut().append_bash_execution(run)?;
        let context = self
            .session
            .borrow()
            .build_session_context(Some(self.bash_run_context_bytes()))?;
        self.agent.replace_messages(context.messages)?;
        Ok(())
    }
}

/// The command of a line that ends in one `&`, without that `&`; `None` for any other line.
fn background_command(line: &str) -> Option<&str> {
    let command = line.trim_end().strip_suffix('&')?;
    (!command.trim().is_empty() && !command.ends_with(['&', '\\'])).then(|| command.trim_end())
}

/// The stream a chunk came from. Each stream keeps its own partial UTF-8 sequence, so an
/// interleaved write cannot split one character across the two.
#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

struct Output {
    head: Vec<u8>,
    head_limit: usize,
    tail: VecDeque<u8>,
    tail_limit: usize,
    truncated: bool,
    /// An incomplete UTF-8 sequence at the end of each stream's last chunk, held until its rest arrives.
    pending_out: Vec<u8>,
    pending_err: Vec<u8>,
}

impl Output {
    fn new(head_limit: usize, tail_limit: usize) -> Self {
        Self {
            head: Vec::new(),
            head_limit,
            tail: VecDeque::new(),
            tail_limit,
            truncated: false,
            pending_out: Vec::new(),
            pending_err: Vec::new(),
        }
    }

    fn append(&mut self, stream: Stream, bytes: &[u8], on_chunk: &mut dyn FnMut(&str)) {
        let pending = match stream {
            Stream::Out => &mut self.pending_out,
            Stream::Err => &mut self.pending_err,
        };
        let text = decode(pending, bytes);
        if !text.is_empty() {
            on_chunk(&text);
        }
        let room = self.head_limit.saturating_sub(self.head.len());
        let (into_head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(into_head);
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(self.tail_limit);
        if excess > 0 {
            self.tail.drain(..excess);
            self.truncated = true;
        }
    }

    fn finish(self, on_chunk: &mut dyn FnMut(&str)) -> (String, bool) {
        let Self {
            mut head,
            tail,
            truncated,
            pending_out,
            pending_err,
            ..
        } = self;
        for pending in [pending_out, pending_err] {
            if !pending.is_empty() {
                on_chunk(&String::from_utf8_lossy(&pending));
            }
        }
        head.extend(tail);
        (String::from_utf8_lossy(&head).into_owned(), truncated)
    }
}

fn decode(pending: &mut Vec<u8>, bytes: &[u8]) -> String {
    pending.extend_from_slice(bytes);
    let end = match std::str::from_utf8(pending) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => pending.len(),
    };
    let text = String::from_utf8_lossy(&pending[..end]).into_owned();
    pending.drain(..end);
    text
}
