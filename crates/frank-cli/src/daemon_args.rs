// Source: cd5a1377ec8:crates/frank-cli/src/daemon_args.rs
//! `frank daemon` arguments.
//!
//! Source: old Frank `crates/frank_cli/src/cli.rs` daemon subcommand definitions; the run, nudge,
//! landing and heartbeat subcommands are later PRs.

use clap::{Args, Subcommand};
use frank_types::ThinkingLevel;

use crate::args::thinking_level;

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub cmd: DaemonCmd,
}

#[derive(Debug, Args)]
pub struct RefreshArgs {
    /// Refresh or check one session's attached chats, by id, unique id prefix or title.
    #[arg(long, value_name = "NAME")]
    pub session: Option<String>,
    /// Refresh or check every session's attached chats. This is the default without `--session`.
    #[arg(long)]
    pub all: bool,
    /// Only list the builds the attached chats run; do not tell any chat to restart.
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct ReloadArgs {
    /// Exec onto the installed build even when its sha matches the running one, or when the settings check refuses the reload (the daemon then keeps its argv).
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCmd {
    /// Start the daemon, or report the one already running. Prints `daemon ready SOCKET`.
    Start {
        /// Run the `frank-daemon` binary in the foreground, sharing this terminal, and exit with
        /// its code. When a daemon already runs, wait for it instead: exit 0 once it stopped on
        /// request, 1 when it ended otherwise.
        #[arg(long)]
        foreground: bool,
        /// Start on the safe floor: built-in settings and the slim profile from the seed directory; every settings file and profile folder is ignored. The daemon resumes no lane at start, and they stay revivable.
        #[arg(long)]
        safe: bool,
    },
    /// Print the running daemon's pid, build, uptime and socket. Exits 1 when none runs.
    Status {
        /// Print the status as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Ask the daemon to drain and exit. Exits 0 when none runs.
    Stop {
        /// Stop without asking while lanes run, and end the processes of their tools; unfinished work may be lost.
        #[arg(long)]
        force: bool,
    },
    /// Reload the running daemon onto the installed build in place (same pid, socket kept); when no daemon answers, start the installed build. Prints the reload's lines, or `daemon ready SOCKET` after a start. A refused reload prints its cause and leaves the daemon running. Running lanes resume.
    Restart,
    /// Stop new lane starts: write the pause marker; running lanes keep running; chats are untouched.
    /// `--cancel` also cancels the running lanes.
    Pause {
        /// Cancel the running lanes too, instead of letting them finish.
        #[arg(long)]
        cancel: bool,
    },
    /// Lift the pause marker; starts nothing by itself.
    Resume,
    /// Print the daemon's restarts from `daemon.log`, one row each: time, why, old and new build,
    /// turns cut and resumed, lanes revived and seconds unreachable.
    Log {
        /// Print the restarts as a table. Required: the only report `daemon log` makes.
        #[arg(long, required = true)]
        restarts: bool,
    },
    /// Write and load the service unit that restarts the daemon after a crash only: a launchd agent
    /// on macOS, a systemd user unit on Linux. Prints `frank: service installed at PATH`.
    InstallService,
    /// Ask the daemon to restart the attached chats onto the installed build, or with `--check` list
    /// the build each one runs. Prints one `<session>  <build>  behind|current` line per chat.
    Refresh(RefreshArgs),
    /// Ask the running daemon to exec onto the installed frank-daemon at the same pid. Prints
    /// `already up to date: build <sha>` when the sha matches, unless `--force`. Otherwise prints
    /// `reloading daemon onto build <to> (was <from>)`. With running turns it returns at once. Each running
    /// turn, the asking one included, stops at its next model request, once its current tool calls are done and recorded, and
    /// the new build continues it. A turn still inside one tool call or model reply after `daemon.drainSecs` is handed over as
    /// it is. A refusal lets the stopped turns go on; a stop or a failed handover cancels the reload (`daemon.log` says which). With none it waits for
    /// the new image and prints `daemon pid <pid> now runs build <to>`. Lanes still running at the exec
    /// are resumed by the new image.
    Reload(ReloadArgs),
    /// List every session the daemon holds: id, state, model, name and project directory.
    Ps {
        /// Print the sessions as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Print each panel document the daemon publishes, one compact JSON line per document, until
    /// the daemon stops or stdout closes.
    Feed,
    /// Run one turn on a session and print the reply. Starts the daemon when none runs.
    Send {
        /// Resume this session instead of starting a new session: an id, a unique id prefix, a
        /// session title, or a root label.
        #[arg(long, value_name = "NAME")]
        session: Option<String>,
        /// Resume the most recently used session.
        #[arg(long = "continue", conflicts_with = "session")]
        continue_session: bool,
        /// Start a new session even when other flags would reuse one.
        #[arg(long, conflicts_with_all = ["session", "continue_session"])]
        new: bool,
        /// Model for the session, as `provider/id`.
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Thinking level for the session.
        #[arg(long, value_name = "LEVEL", value_parser = thinking_level)]
        thinking: Option<ThinkingLevel>,
        /// Profile the session runs under.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Title for the session.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Approval mode the session is built with: a session the daemon already holds keeps its own.
        #[arg(long = "approval-mode", value_name = "MODE", value_parser = ["always-ask", "write", "project", "yolo"])]
        approval_mode: Option<String>,
        /// Working directory of a new session.
        #[arg(long, value_name = "DIR")]
        cwd: Option<std::path::PathBuf>,
        /// Turn plan mode on before the turn.
        #[arg(long)]
        plan: bool,
        /// Print `{"session","turn","reply","stopReason"}` as one JSON object instead of the reply.
        #[arg(long)]
        json: bool,
        /// Write each agent event as one JSON line while the turn runs.
        #[arg(long)]
        stream: bool,
        /// Return once the turn is queued: do not wait for the reply.
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// The message to send.
        #[arg(value_name = "TEXT")]
        text: String,
    },
    /// Queue text onto the running turn of a session, for the turn to pick up at its next round.
    Steer {
        /// The session whose turn takes the text, by id, unique id prefix or title.
        #[arg(value_name = "NAME")]
        session: String,
        /// The text to queue.
        #[arg(value_name = "TEXT")]
        text: String,
    },
    /// End the running turn of a session as aborted.
    Cancel {
        /// The session whose turn ends, by id, unique id prefix or title.
        #[arg(value_name = "NAME")]
        session: String,
    },
    /// End a session for good: it is not reloaded, and its session file stays on disk. Refused while
    /// the session has a turn running or queued, or unsettled children.
    Close {
        /// The session to end, by id, unique id prefix or title.
        #[arg(value_name = "NAME")]
        session: String,
    },
    /// List the asks waiting for an answer: the questions an agent put through its `ask` tool.
    Asks {
        /// Only this session's asks, by id, unique id prefix or title.
        #[arg(long, value_name = "NAME")]
        session: Option<String>,
        /// Print the asks as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Answer one waiting ask. An ask waits while a chat, `daemon attach` or `daemon rpc` is attached
    /// to its session; `daemon send` answers an ask with no answers itself.
    Answer {
        /// The ask's number, as `daemon asks` lists it.
        #[arg(value_name = "ASK")]
        ask: u64,
        /// The session the ask belongs to. Optional when only one session has this ask waiting.
        #[arg(long, value_name = "NAME")]
        session: Option<String>,
        /// A JSON array with one answer per question: `[{"selected":["Red"],"custom":null}]`.
        #[arg(long, value_name = "JSON")]
        answers: String,
    },
    /// Follow one session: print its history as readable `user:`/`assistant:`/`tool:` lines, then
    /// the live events in the same readable form, until stdin ends. `--json` prints raw JSON instead.
    Attach {
        /// The session to follow, by id, unique id prefix, title or root label.
        #[arg(value_name = "NAME")]
        session: String,
        /// Print the history and the events as raw JSON lines, one each, instead of readable lines.
        #[arg(long)]
        json: bool,
        /// Print the history and the running state (plus `--message` when given), then exit when
        /// the turn ends; with no message and no running turn, exit right after the history.
        #[arg(long)]
        once: bool,
        /// Send exactly one message to the session on this same attach connection: a steer when a
        /// turn is running (best-effort: dropped if the turn ends before the daemon drains it),
        /// a prompt when the session is idle.
        #[arg(long, value_name = "TEXT")]
        message: Option<String>,
    },
    /// Drive one daemon session with JSONL commands: read pi `--mode rpc` command lines on
    /// stdin, write each response and every session event as one JSON line on stdout.
    Rpc {
        /// The session to drive, by id, unique id prefix, title or root label.
        #[arg(long, value_name = "NAME", conflicts_with = "new")]
        session: Option<String>,
        /// Start a new session (the default when no --session is given).
        #[arg(long)]
        new: bool,
        /// Working directory of a new session.
        #[arg(long, value_name = "DIR")]
        cwd: Option<std::path::PathBuf>,
    },
}
