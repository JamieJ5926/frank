//! Background jobs: a shell command that runs detached while the agent keeps working. Its stdout
//! and stderr are one capture file under the configured capture directory, and a registry shared by
//! the `bash` and `jobs` tools tracks each job from start to take. The lifecycle mirrors
//! `bash.rs`. The capture is read in place by `jobs`, so its reads do not spill. A job that a bash
//! call waits on also feeds an `OutputBuffer` from `bash.rs`, which spills the whole run as the
//! foreground tool does. A lane's registry and a chat session's are journaled, so their jobs outlive
//! the process that started them.

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use frank_panel_wire::{JobInfo, JobState};
use frank_proc::process_groups::{
    GroupGuard, GroupRelease, Pgid, kill_group, new_session, reap_leader, start_time,
};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::{Sleep, sleep};
use tokio_util::sync::CancellationToken;

use crate::bash::{Output, OutputBuffer, until};
use frank_tool_api::spill::random_hex;
use frank_machine::host::bash_config::{BashConfig, PtyConfig};
use frank_machine::host::shell::exit_code;
use frank_sandbox::Sandbox;
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::truncate_tail_to;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("jobs");

use crate::env::{Config, Env, Services};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

pub const ENTRY: ToolEntry<Config, Services> = ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(JobsTool::new(
            env.host.services.jobs.clone(),
            env.host.services.lanes.clone(),
            env.host.services.mail.clone(),
        )),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str = "Check, read, wait on, or cancel background jobs";

const DESCRIPTION: &str = "Manage background jobs from bash, grep, find or read calls, and named services. `wait` blocks until the job finishes or maxWaitSeconds pass.";

/// The limits and timings of the registry, from the `bash` settings and the tool limits.
#[derive(Debug, Clone)]
pub struct JobsConfig {
    pub max_jobs: usize,
    pub output_max_bytes: usize,
    pub max_lines: usize,
    pub poll_interval_ms: u64,
    /// Milliseconds between checks of a re-adopted job's exit file.
    pub adopted_poll_ms: u64,
    /// Milliseconds a re-adopted job's leader gets to exit before the reap moves on.
    pub adopted_reap_grace_ms: u64,
    pub cancel_settle_secs: f64,
    pub wait_default_secs: f64,
    /// The most seconds one wait blocks; a larger `maxWaitSeconds` is clamped to it.
    pub wait_max_secs: f64,
    /// How long a job's leftover children get after SIGTERM before SIGKILL.
    pub kill_grace_ms: u64,
    /// The deadline a call without `timeout` gets, in seconds; 0 means none.
    pub default_timeout_secs: f64,
    /// Processes the shell's soft RLIMIT_NPROC leaves free below the hard limit; 0 sets no cap.
    pub proc_headroom: u64,
    /// The nice level a lane's job process runs at; 0 disables. See `lanes.toolNice`.
    pub tool_nice: u8,
    /// Directory that holds each job's capture file.
    pub capture_dir: PathBuf,
    /// The end of a capture file's name, such as `.log`.
    pub capture_extension: String,
    /// The agent folder of the daemon that owns this registry; each journal record carries it.
    pub owner: PathBuf,
}

/// What a job's supervisor needs to build the reply of a bash call that waits on it. The buffer is
/// fed the capture file once the job has ended, so it holds the whole run.
#[derive(Debug, Clone)]
pub struct Settle {
    pub limits: ToolLimits,
    pub config: BashConfig,
    pub scratch_dir: PathBuf,
    /// Left when the bash call that waits on the job returns. Nothing reads the buffer after that.
    pub waiter: Arc<Waiter>,
}

/// The handshake between a bash call and the job it waits on. The call leaves when it returns,
/// which releases the job's settle buffer and stops the job from building a reply for no reader.
#[derive(Debug, Default)]
pub struct Waiter {
    left: AtomicBool,
    notify: Notify,
}

impl Waiter {
    /// Sets the flag before waking the supervisor, so a wake that finds the flag set still acts on it.
    pub fn leave(&self) {
        self.left.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub fn has_left(&self) -> bool {
        self.left.load(Ordering::Acquire)
    }

    /// Completes once `leave` has been called, at once if it was called before the wait. Calls
    /// made before a wait share one stored permit.
    pub async fn wait_left(&self) {
        self.notify.notified().await;
    }
}

/// Whether a process is a one-shot background job or a named service the session supervises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Job,
    Service,
}

impl Kind {
    /// The word the tools, the wire and the panel use for this kind.
    pub fn word(self) -> &'static str {
        match self {
            Kind::Job => "job",
            Kind::Service => "service",
        }
    }
}

/// How long a named service outlives the registry that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceMode {
    /// Killed with its session, as a background job is.
    Session,
    /// Left running when its session ends, with its capture file kept, so the process is not cut
    /// off mid-work.
    Persist,
}

impl ServiceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceMode::Session => "session",
            ServiceMode::Persist => "persist",
        }
    }

    /// The mode a `proc://<name>/mode` write names, or `None` for any other word.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "session" => Some(ServiceMode::Session),
            "persist" => Some(ServiceMode::Persist),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobRequest {
    /// The command the job runs, after the sandbox and `cat` rewrites.
    pub command: String,
    /// The command as the agent wrote it, before the rewrites. A restart matches a cut call by it.
    pub raw_command: String,
    pub shell: PathBuf,
    pub shell_flag: String,
    pub cwd: PathBuf,
    /// Variables added to the job's environment, on top of Frank's own.
    pub env: Vec<(String, String)>,
    /// Names the job must not inherit from Frank's own environment.
    pub unset: Vec<String>,
    pub timeout: Option<Duration>,
    /// The timeout came from `bash.defaultTimeoutSecs`: its deadline hands the job over instead of killing it.
    pub handover_on_timeout: bool,
    /// Whether the process gets a piped stdin its owner can write to. A service's stdin is
    /// `write proc://<name>`; a job's is `/dev/null`.
    pub stdin: bool,
    /// Processes the shell's soft RLIMIT_NPROC leaves free below the hard limit; 0 sets no cap.
    pub proc_headroom: u64,
    /// The nice level a lane's job process runs at; 0 disables. See `lanes.toolNice`.
    pub tool_nice: u8,
    /// The size of the chunks the capture is read in, when a settle builds a reply from it.
    pub read_chunk_bytes: usize,
    pub sandbox: Sandbox,
    pub settle: Option<Settle>,
    /// Runs without a `bash.maxJobs` slot and is never refused for want of one. `start` also sets it
    /// for a request with `settle` that finds every slot taken.
    pub uncounted: bool,
    /// The pseudo-terminal the command runs under; `None` runs it with no terminal.
    pub pty: Option<PtyConfig>,
    /// The call asked for a quiet reply, so one built from the job after a restart is quiet too.
    pub suppress: bool,
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    /// A signal ended the shell, so the command did not finish.
    pub signalled: bool,
    pub wall_secs: f64,
    pub output: String,
    /// A read cut the tail of the capture to the line and byte limits.
    pub truncated: bool,
}

impl JobOutcome {
    /// A job that has neither exited, timed out nor been cancelled is still running.
    pub fn running(&self) -> bool {
        self.exit_code.is_none() && !self.timed_out && !self.cancelled
    }

    /// Replaces the output with the one-line fold a suppressed call replies with. The exit code and
    /// how the job ended stay as they are.
    pub fn suppress_output(&mut self) {
        self.output = crate::bash::suppressed_output_line(crate::bash::NAME.as_str());
        self.truncated = false;
    }
}

#[derive(Debug, Clone)]
pub struct JobSummary {
    pub id: String,
    pub command: String,
    pub kind: Kind,
    /// The lifecycle of a named service; `None` for a background job.
    pub mode: Option<ServiceMode>,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    /// A signal ended the shell, so the command did not finish.
    pub signalled: bool,
    pub output_path: PathBuf,
    pub wall_secs: f64,
    /// When the job started in this process, the key the daemon sorts running jobs by. `None` for a summary read
    /// from a remote daemon, which sends no start.
    pub started: Option<Instant>,
}

/// The opening of a command for a human-readable job reply, cut at a character boundary.
pub(crate) fn command_excerpt(command: &str) -> String {
    let mut chars = command.chars();
    let mut excerpt: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        excerpt.push('…');
    }
    excerpt
}

impl JobSummary {
    /// Whether this entry, while it runs, keeps its chat loaded. A job settles on its own and its
    /// notice reaches the model only through the chat, so the chat stays. A persistent service is
    /// left running when the registry drops, so only the chat that holds the registry can reach it.
    /// A session service is bound to the chat: the registry's drop kills it, and an exit before
    /// then is noticed only while the chat is loaded. Holding the chat for it would keep it alive
    /// past the session it is bound to.
    pub fn holds_chat(&self) -> bool {
        self.running && self.mode != Some(ServiceMode::Session)
    }

    /// The job as one line with its raw command, for the compaction note and handoff.
    pub fn line(&self) -> String {
        self.line_with_command(&self.command)
    }

    /// The jobs list display, with a long command cut to its first 120 characters and an ellipsis.
    pub(crate) fn display_line(&self) -> String {
        self.line_with_command(&command_excerpt(&self.command))
    }

    fn line_with_command(&self, command: &str) -> String {
        format!(
            "{}{} {} {:.1}s {}",
            self.id,
            kind_marker(self),
            summary_state(self),
            self.wall_secs,
            command
        )
    }
}

/// The word that tells a named service from a background job, empty for a job.
fn kind_marker(summary: &JobSummary) -> String {
    match summary.kind {
        Kind::Job => String::new(),
        Kind::Service => format!(
            " [service {}]",
            summary.mode.unwrap_or(ServiceMode::Session).as_str()
        ),
    }
}

fn summary_state(summary: &JobSummary) -> String {
    state_word(summary.timed_out, summary.cancelled, summary.signalled, summary.exit_code)
}

/// How a job ended, in the words the tools print. A job with no exit code is still running.
fn state_word(timed_out: bool, cancelled: bool, signalled: bool, exit_code: Option<i32>) -> String {
    if timed_out {
        "timed out".to_owned()
    } else if cancelled {
        "cancelled".to_owned()
    } else if let Some(code) = exit_code {
        if signalled {
            match signal_name(code) {
                Some(name) => {
                    format!("was ended by signal {name} and did not finish (exit code {code})")
                }
                None => format!(
                    "was ended by signal {} and did not finish (exit code {code})",
                    code - 128
                ),
            }
        } else if code == -1 {
            "ended with no exit status and may not have finished".to_owned()
        } else {
            format!("exited {code}")
        }
    } else {
        "running".to_owned()
    }
}

/// The name of the signal in an exit code of 128 + signal, or `None` for another code.
pub(crate) fn signal_name(code: i32) -> Option<&'static str> {
    const SIGNALS: [(i32, &str); 28] = [
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGUSR2, "SIGUSR2"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGCHLD, "SIGCHLD"),
        (libc::SIGCONT, "SIGCONT"),
        (libc::SIGSTOP, "SIGSTOP"),
        (libc::SIGTSTP, "SIGTSTP"),
        (libc::SIGTTIN, "SIGTTIN"),
        (libc::SIGTTOU, "SIGTTOU"),
        (libc::SIGURG, "SIGURG"),
        (libc::SIGXCPU, "SIGXCPU"),
        (libc::SIGXFSZ, "SIGXFSZ"),
        (libc::SIGVTALRM, "SIGVTALRM"),
        (libc::SIGPROF, "SIGPROF"),
        (libc::SIGWINCH, "SIGWINCH"),
        (libc::SIGSYS, "SIGSYS"),
    ];
    SIGNALS
        .iter()
        .find(|(number, _)| *number == code - 128)
        .map(|(_, name)| *name)
}

pub fn job_views(jobs: &[JobSummary]) -> Vec<JobInfo> {
    jobs.iter().map(job_info).collect()
}

fn job_info(job: &JobSummary) -> JobInfo {
    JobInfo {
        id: job.id.clone(),
        command: job.command.clone(),
        state: job_state(job),
        runtime_ms: Some((job.wall_secs * 1000.0).round() as u64),
        // The registry records -1 when the child's wait fails; that code is unknown, not a value.
        exit_code: job.exit_code.filter(|code| *code != -1),
    }
}

fn job_state(job: &JobSummary) -> JobState {
    match (job.running, job.timed_out, job.cancelled) {
        (true, _, _) => JobState::Running,
        (false, true, _) => JobState::TimedOut,
        (false, false, true) => JobState::Cancelled,
        (false, false, false) => JobState::Exited,
    }
}

pub mod class;
mod journal;
mod run;
mod store;
mod tool;
mod unlink;

pub(crate) use unlink::queue_unlink;

pub use journal::{
    PersistService, discard_jobs_keep_answers, discard_jobs_keep_answers_sparing, discard_journal,
    discard_journal_sparing, has_running_job, job_pgids, journal_and_waited_pgids,
    journal_holds_answers, journal_pgids, journal_session_ids, persist_services, waited_job_pgids,
};
pub use store::Jobs;
pub(crate) use store::{capture_tail_of, start_result, start_text};
pub use tool::{JobsTool, completion_text, notice_details};
pub use tool::{WaitWake, pause_for, wait_for_job};

/// The reply a cut bash call gets from its job. `job_id` is the registry entry the reply came from.
/// `settled` says whether the job had settled when it was read: only a settled job is marked
/// reported, by `resumed_mark_reported` once the turn has started with the reply.
pub struct ResumedJob {
    pub job_id: String,
    pub settled: bool,
    pub text: String,
    pub is_error: bool,
    pub wall_ms: u64,
    /// The job was a `pty: true` command that lost its terminal with the process that held it.
    pub cut: bool,
    /// The call that started the job asked for a quiet reply; `text` still holds the output until
    /// `replace_output` takes it out.
    pub suppress: bool,
    summary: JobSummary,
    outcome: JobOutcome,
}

impl ResumedJob {
    /// Puts the one-line fold of a suppressed call in `text` in place of the job's output. The line
    /// that says how the job ended stays, and so does a timed-out job's hint; the truncation notice
    /// goes with the output it was about.
    pub fn replace_output(&mut self) {
        self.outcome.suppress_output();
        self.text = completion_text(&self.summary, &self.outcome);
    }
}

/// Waits up to `max_secs` for the oldest unreported job started with `command` that is not in `taken`,
/// and reads its reply, so a turn cut by a handover answers its bash call with what the job reached.
/// `None` when no such job is held, or when `cancel` fires first. A job still running at the cap replies
/// with its output so far and stays unreported, so its completion still reaches a later reply. A settled
/// job is read without being marked reported: the caller marks it with `resumed_mark_reported` once the
/// turn has started with the reply, so a restart before that mark still finds the job and answers the call from it.
pub async fn resumed_result(
    jobs: &Arc<Jobs>,
    command: &str,
    taken: &[String],
    max_secs: f64,
    cancel: &CancellationToken,
) -> Option<ResumedJob> {
    let id = jobs.unreported_by_command(command, taken)?;
    resumed_job(jobs, &id, max_secs, cancel).await
}

/// The reply a cut `wait` call gets for the job its `jobId` names: the same wait and reply as
/// `resumed_result`, found by id. `None` when the journal does not hold the job or `cancel` fires first.
pub async fn resumed_job(
    jobs: &Arc<Jobs>,
    id: &str,
    max_secs: f64,
    cancel: &CancellationToken,
) -> Option<ResumedJob> {
    jobs.settle_within(id, max_secs, cancel).await.ok()?;
    let (summary, outcome) = jobs.completion(id, false).await.ok()?;
    let cut = jobs.was_cut(id).ok()?;
    let suppress = jobs.is_suppressed(id).ok()?;
    let text = completion_text(&summary, &outcome);
    Some(ResumedJob {
        job_id: id.to_owned(),
        settled: !summary.running,
        text,
        is_error: !summary.running
            && (outcome.exit_code != Some(0) || outcome.timed_out || outcome.cancelled),
        wall_ms: (outcome.wall_secs * 1000.0) as u64,
        cut,
        suppress,
        summary,
        outcome,
    })
}

/// Marks the job a resumed call was answered from as reported, so `drain_completions` never
/// delivers it again. The caller runs this once the turn has started with the tool results; a restart
/// after this mark and before the turn saves them answers the call `aborted`, because the job is reported.
/// Blocks until every job journal this process writes is on disk and every queued capture, exit and
/// spill file is removed. A process calls it before it leaves: the removal thread dies with it.
pub fn flush_journals() {
    journal::flush_all();
}

pub fn resumed_mark_reported(jobs: &Arc<Jobs>, job_id: &str) {
    if let Err(error) = jobs.mark_reported(job_id) {
        eprintln!("frank-coding: the resumed job {job_id} cannot be marked reported: {error:#}");
    }
}

use run::{
    Adopted, Leader, Run, Settling, exit_path, job_exit, leader_end, record_exit, spawn_shell,
    unrecorded_end,
};
use store::{End, unknown_job};
use tool::capture_name;
