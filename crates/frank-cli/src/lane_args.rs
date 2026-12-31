//! `frank lane` arguments.

use clap::{Args, Subcommand};
use frank_types::ThinkingLevel;

use crate::args::thinking_level;

#[derive(Debug, Args)]
pub struct LaneArgs {
    #[command(subcommand)]
    pub cmd: LaneCmd,
}

#[derive(Debug, Subcommand)]
pub enum LaneCmd {
    /// List the daemon's lanes: lane, kind, name, host, parent, depth, seat, model, state, link,
    /// tokens, cost, cpu, rss, mem, foot, cpu_s, peak, cc_s, cc_peak, action, revivable, whether a
    /// report is present, the workflow check's verdict, and the lane's transcript file. Job rows are
    /// background jobs of chat sessions, marked `kind` = `job`. `--state` and `--seat` keep only the
    /// rows that match.
    List {
        /// Print the rows as one JSON value.
        #[arg(long)]
        json: bool,
        /// Keep only lanes in this state (running, completed, failed, cancelled, budget, unknown),
        /// matched case-insensitively.
        #[arg(long)]
        state: Option<String>,
        /// Keep only lanes whose seat is exactly this name.
        #[arg(long)]
        seat: Option<String>,
        /// Only the lanes of the project DIR belongs to (its git main checkout root; a lane spawned from a worktree of that checkout counts).
        #[arg(long, value_name = "DIR")]
        project: Option<std::path::PathBuf>,
        /// Maximum number of rows to print; 0 prints all rows. Unset, `--json` prints all rows and
        /// the table prints `lanes.listPageSize`.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Number of leading rows to skip before printing a page.
        #[arg(long, value_name = "N", default_value_t = 0)]
        offset: usize,
    },
    /// Print one lane's saved transcript as the chat draws it: its brief, its replies and its
    /// tool calls with the results cut to the card limits.
    Show {
        /// The lane to show.
        #[arg(value_name = "LANE")]
        lane: String,
        /// Print only the lane's final report.
        #[arg(long)]
        report: bool,
        /// Print the lane's row and report as one JSON object.
        #[arg(long)]
        json: bool,
        /// Maximum bytes of `--report` to print (defaults to `lanes.reportPageBytes`; 0 prints all).
        #[arg(long, value_name = "BYTES")]
        limit: Option<usize>,
        /// Byte offset into `--report` to start printing from.
        #[arg(long, value_name = "BYTES", default_value_t = 0)]
        offset: usize,
    },
    /// Check that a lane ran the playbook its brief named: the playbook read, each step copied
    /// into a todo call, and each principle skill it names read, then the `review:` line. Exits 1
    /// when the playbook was never read, or with --strict on any gap or `review: MISSING`.
    Check {
        /// The lane to check, or a saved session file ending `.jsonl`.
        #[arg(value_name = "LANE")]
        lane: String,
        /// Exit 1 on any missing step, principle or claimed leaf, not only an unread playbook, and
        /// on `review: MISSING`.
        #[arg(long)]
        strict: bool,
        /// How many leading words of a step must appear in a todo call to count as copied.
        #[arg(long, value_name = "N", default_value_t = frank_lane_commands::lane_cmd::DEFAULT_WORDS)]
        words: usize,
    },
    /// Print the shared task boards the daemon holds, one per parent session: each task's id,
    /// state, revision, claimant, write scope, dependencies and title. Same as `frank board`.
    Board(BoardArgs),
    /// Cancel one lane.
    Cancel {
        /// The lane to cancel.
        #[arg(value_name = "LANE")]
        lane: String,
        /// Print the outcome as one JSON object: `{lane, op}`.
        #[arg(long)]
        json: bool,
    },
    /// List the running `persist` services of this machine's lanes and chat sessions, ended ones
    /// included, one `OWNER/NAME pgid N COMMAND` line each, or stop one.
    Services {
        /// Kill this service's process group, named as the list prints it.
        #[arg(long, value_name = "OWNER/NAME")]
        stop: Option<String>,
        /// Print the rows as one JSON array of `{owner, name, pgid, command}`; with `--stop`, the
        /// stopped service's row.
        #[arg(long)]
        json: bool,
    },
    /// Remove one settled lane from the roster (archived; a running lane is refused).
    Forget {
        /// The lane to forget.
        #[arg(value_name = "LANE")]
        lane: String,
        /// Print the outcome as one JSON object: `{lane, op}`.
        #[arg(long)]
        json: bool,
    },
    /// Stop a running lane here and continue it on MACHINE as a new lane, from its last commit, with
    /// its brief and last reply. The conversation is not carried. Refused, leaving the lane running:
    /// a lane that is not running, is still being placed, is queued to resume or already runs on
    /// another machine; a MACHINE that is this one, unknown, full, not answering or not ready; a lane
    /// with uncommitted work, running children, a detached HEAD, no saved brief or no worktree of its
    /// own; and a background job. Prints the new lane's row.
    Move {
        /// The running lane to move.
        #[arg(value_name = "LANE")]
        lane: String,
        /// The machine to continue it on, as `frank host add` named it.
        #[arg(value_name = "MACHINE")]
        machine: String,
        /// Print the new lane's row as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Spawn one lane to run a task, and print its id; `--json` prints its row instead.
    Spawn(SpawnArgs),
    /// Deliver text to a running lane's inbox, steering it at its next round.
    Send {
        /// The lane to steer.
        #[arg(value_name = "LANE")]
        lane: String,
        /// The text to deliver. Unquoted words are joined with spaces.
        #[arg(value_name = "TEXT", required = true, num_args = 1..)]
        text: Vec<String>,
        /// Print the outcome as one JSON object: `{lane, op}`.
        #[arg(long)]
        json: bool,
    },
    /// Block until every named lane has settled. Exits 0 when all completed, 1 when one failed,
    /// 2 when one was cancelled, 124 on timeout.
    Wait {
        /// The lanes to wait for.
        #[arg(value_name = "LANE", required = true)]
        lanes: Vec<String>,
        /// Give up after this many seconds. `--timeout SECS` is the form drivers use.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Print the final rows as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Resume a settled lane's transcript with new text as a new lane, or with `--batch` continue
    /// each lane a daemon restart stopped, in place under its own id.
    Revive {
        /// The settled lane to resume.
        #[arg(value_name = "LANE", required_unless_present = "batch")]
        lane: Option<String>,
        /// The text the revived lane runs. Unquoted words are joined with spaces.
        #[arg(value_name = "TEXT", required_unless_present = "batch", num_args = 1..)]
        text: Option<Vec<String>>,
        /// Continue each lane a daemon restart stopped that saved a session, in place under its own
        /// id, sending TEXT to each. Prints a first line with the count, then one `not revived` line
        /// for each lane it did not continue, with the reason.
        #[arg(long, value_name = "TEXT", conflicts_with_all = ["lane", "text", "require_worktree"])]
        batch: Option<String>,
        /// Refuse the revive when the lane's worktree is gone, instead of starting the new lane from
        /// its branch tip with a warning. Starts no lane.
        #[arg(long, conflicts_with = "batch")]
        require_worktree: bool,
        /// Model the revived lane runs, `provider/id` or a bare id. Default: the model the lane ran on.
        #[arg(long, value_name = "ID", conflicts_with = "batch")]
        model: Option<String>,
        /// Thinking level the revived lane runs at. Default: the level the lane ran at.
        #[arg(long, value_name = "LEVEL", value_parser = thinking_level, conflicts_with = "batch")]
        effort: Option<ThinkingLevel>,
        /// Print the revived lane's row as one JSON object. With `--batch`, print `{total, revived,
        /// refused}` as one JSON object instead of the tally line.
        #[arg(long)]
        json: bool,
    },
    /// Switch a running lane to another model, and thinking level, without cancelling it: its next
    /// model request goes to the new model. Prints the lane's row.
    Model {
        /// The running lane to switch.
        #[arg(value_name = "LANE")]
        lane: String,
        /// The model to switch to, `provider/id` or a bare id.
        #[arg(value_name = "MODEL")]
        model: String,
        /// Thinking level to run at; refused when the model does not offer it. Default: the lane's
        /// level, clamped to the new model.
        #[arg(long, value_name = "LEVEL", value_parser = thinking_level)]
        effort: Option<ThinkingLevel>,
        /// Print the lane's row as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Print a lane's caps and what it has spent, or set caps: on a running lane at once, on a stopped
    /// lane for its next `frank lane revive`. A lane may set the caps of the lanes under it, not its own.
    Budget {
        /// The lane.
        #[arg(value_name = "LANE")]
        lane: String,
        /// A cap to set as KEY=N, with the keys of `frank lane spawn --budget`: requests, inputTokens,
        /// outputTokens, usdMicros, wallSecs, accountUsage. The caps not named stay. With none, only
        /// prints.
        #[arg(value_name = "KEY=N")]
        caps: Vec<String>,
        /// Print the lane's row as one JSON object, its caps under `budget`.
        #[arg(long)]
        json: bool,
    },
    /// Fetch a mirrored lane's branch from the machine that runs it into a ref here, and check
    /// its head against the head that machine reported.
    Fetch {
        /// The mirrored lane to fetch.
        #[arg(value_name = "LANE")]
        lane: String,
        /// Print the reference and head as one JSON object.
        #[arg(long)]
        json: bool,
    },
}

/// `frank board` and `frank lane board`: print the shared task boards, or write one with a verb.
#[derive(Debug, Args)]
pub struct BoardArgs {
    /// Print the boards as one JSON value.
    #[arg(long)]
    pub json: bool,
    #[command(subcommand)]
    pub cmd: Option<BoardCmd>,
}

/// `frank board add|claim|update`: writes to the shared task board.
#[derive(Debug, Subcommand)]
pub enum BoardCmd {
    /// Add a task.
    Add {
        /// The task's title.
        #[arg(value_name = "TITLE")]
        title: String,
        /// Task ids this task waits on. Repeatable.
        #[arg(long = "dep", value_name = "ID")]
        deps: Vec<String>,
        /// Paths the task may write. Repeatable.
        #[arg(long = "scope", value_name = "PATH")]
        write_scope: Vec<String>,
        #[command(flatten)]
        target: BoardTarget,
    },
    /// Claim a task for a lane.
    Claim {
        /// The task id.
        #[arg(value_name = "ID")]
        id: String,
        #[command(flatten)]
        target: BoardTarget,
    },
    /// Change a task: release, complete, reopen, edit, set-deps or drop.
    Update {
        /// The task id.
        #[arg(value_name = "ID")]
        id: String,
        /// What to do to the task.
        #[arg(long, value_name = "ACTION", value_parser = ["release", "complete", "reopen", "edit", "set-deps", "drop"])]
        action: String,
        /// New title, with `--action edit`.
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        /// New write scope, with `--action edit`. Repeatable.
        #[arg(long = "scope", value_name = "PATH")]
        write_scope: Option<Vec<String>>,
        /// New dependencies, with `--action set-deps`. Repeatable.
        #[arg(long = "dep", value_name = "ID")]
        deps: Option<Vec<String>>,
        #[command(flatten)]
        target: BoardTarget,
    },
}

/// Which board a write goes to and who makes it.
#[derive(Debug, Args)]
pub struct BoardTarget {
    /// The parent session whose board is written. Defaults to the only board, else `cli`.
    #[arg(long, value_name = "SESSION")]
    pub parent: Option<String>,
    /// The lane the call is made as. Defaults to `cli`.
    #[arg(long, value_name = "LANE")]
    pub lane: Option<String>,
}

/// Arguments for `frank lane spawn`.
#[derive(Debug, Args, Clone)]
pub struct SpawnArgs {
    /// The task the lane runs.
    #[arg(long, value_name = "TEXT")]
    pub task: String,
    /// The seat that runs the lane.
    #[arg(long, visible_alias = "seat", value_name = "SEAT")]
    pub role: Option<String>,
    /// Let the lane edit files, in its own git worktree unless --shared.
    #[arg(long)]
    pub write: bool,
    /// Give a --write lane its own git worktree on frank/lane/<id>. A read-only lane with it runs in a worktree at the landed tip of the checkout's remote default branch, not in the checkout as it stands. A lane that starts at a commit or resumes a worktree lane's session always gets one.
    #[arg(long)]
    pub isolated: bool,
    /// Share the --cwd checkout instead of giving the --write lane its own git worktree. --isolated still gives one.
    #[arg(long)]
    pub shared: bool,
    /// Send --task as the lane's whole brief, without the daemon rendering it into the seat's launch brief.
    #[arg(long)]
    pub verbatim: bool,
    /// Fill the brief from this playbook, as a task item's `playbook` field does, with --task as its goal.
    /// Name the playbook file, with or without `.md`. Absent, --task stands as the brief.
    #[arg(long, value_name = "FILE")]
    pub playbook: Option<String>,
    /// Nest the new lane under this parent lane.
    #[arg(long, value_name = "LANE")]
    pub parent: Option<String>,
    /// Directory the lane runs in. Defaults to the current directory.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["repo", "base"])]
    pub cwd: Option<std::path::PathBuf>,
    /// Remote URL of the repository the lane works on. The daemon runs it in its own checkout
    /// of that repository, which its `[repos]` setting names. Needs `--base`.
    #[arg(long, value_name = "URL", requires = "base")]
    pub repo: Option<String>,
    /// Full commit SHA the lane starts from. The daemon fetches it when its checkout lacks it,
    /// and refuses the spawn when it cannot. Needs `--repo`.
    #[arg(long, value_name = "SHA", requires = "repo")]
    pub base: Option<String>,
    /// A retry key: a repeat with the same key returns the lane the first one started instead of
    /// starting another, with or without `--repo`.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,
    /// Run the lane on the peer machine `NAME` from `frank host status`. The lane starts from
    /// the commit HEAD names in the directory it runs in, which must have a clean tree.
    /// Conflicts with `--cwd`, `--repo`, `--base` and `--key`.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["cwd", "repo", "base", "key"])]
    pub machine: Option<String>,
    /// Label for the lane.
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
    /// Thinking level the lane runs at.
    #[arg(long, value_name = "LEVEL", value_parser = thinking_level)]
    pub thinking: Option<ThinkingLevel>,
    /// Build priority level the lane's build-slot calls run at, one of the `[priority.<level>]`
    /// names in settings. Exported to the lane's shell as `BUILD_PRIORITY`. Absent: none is set.
    #[arg(long, value_name = "LEVEL")]
    pub priority: Option<String>,
    /// Run the lane under this profile.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Model the lane runs, in the form `frank --model` takes: `provider/id` or a bare id.
    /// Defaults to the seat's model.
    #[arg(long, value_name = "PATTERN")]
    pub model: Option<String>,
    /// Grant a model to a seat for every descendant spawn of this lane's tree, as SEAT=MODEL.
    /// Repeatable. Only a root chat or the CLI may set it; a lane is refused.
    #[arg(long = "model-for", value_name = "SEAT=MODEL")]
    pub model_for: Vec<String>,
    /// The `delegable` slot of the lane's brief: the scope the lane may hand to workers, such as
    /// `may spawn up to 6 read-only explorers in one batch`. Absent, the brief reads `delegable: none`.
    #[arg(long, value_name = "SCOPE")]
    pub delegable: Option<String>,
    /// The experiment this lane belongs to. Recorded beside the lane in `spawn-tags.tsv`, not on its row.
    #[arg(long, value_name = "ID")]
    pub experiment: Option<String>,
    /// The arm of the experiment this lane runs. Recorded beside the lane in `spawn-tags.tsv`.
    #[arg(long, value_name = "NAME")]
    pub arm: Option<String>,
    /// The plan this lane runs under, as a path or an id. Recorded beside the lane in `spawn-tags.tsv`.
    #[arg(long, value_name = "PATH-OR-ID")]
    pub plan: Option<String>,
    /// A saved session file the lane continues instead of starting empty. Conflicts with
    /// `--repo` and `--machine`, whose lanes do not run from a file on this machine.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["repo", "base", "key", "machine"])]
    pub resume: Option<std::path::PathBuf>,
    /// A spend limit as KEY=N, repeatable. Keys: requests, inputTokens, outputTokens,
    /// usdMicros, wallSecs, accountUsage (a percent 1 to 100 of the account's active usage
    /// window). The lane ends in state `budget` once one is spent.
    #[arg(long, value_name = "KEY=N")]
    pub budget: Vec<String>,
    /// Where the lane's reports go: a session id the hub knows, or a file path (a value with a `/`,
    /// or starting with `~` or `.`). A file gets one JSON line per report, appended. Absent: the
    /// lane's usual owner.
    #[arg(long, value_name = "TARGET")]
    pub report_to: Option<String>,
    /// Print the new lane's row as one JSON object.
    #[arg(long)]
    pub json: bool,
}

impl SpawnArgs {
    pub fn opts(&self) -> frank_lane_commands::lane_cmd::SpawnOpts {
        frank_lane_commands::lane_cmd::SpawnOpts {
            task: self.task.clone(),
            role: self.role.clone(),
            write: self.write,
            isolated: self.isolated,
            shared: self.shared,
            verbatim: self.verbatim,
            playbook: self.playbook.clone(),
            parent: self.parent.clone(),
            cwd: self.cwd.clone(),
            repo: self.repo.clone(),
            base: self.base.clone(),
            key: self.key.clone(),
            machine: self.machine.clone(),
            label: self.label.clone(),
            thinking: self.thinking,
            priority: self.priority.clone(),
            profile: self.profile.clone(),
            model: self.model.clone(),
            model_for: self.model_for.clone(),
            report_to: self.report_to.clone(),
            delegable: self.delegable.clone(),
            experiment: self.experiment.clone(),
            arm: self.arm.clone(),
            plan: self.plan.clone(),
            resume: self.resume.clone(),
            budget: self.budget.clone(),
            json: self.json,
        }
    }
}

