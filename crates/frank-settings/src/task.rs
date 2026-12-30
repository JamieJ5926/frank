use super::*;
use frank_lanes::children::SpawnBudget;
use serde::Serialize;

/// The worker counts behind each `width` name, from `[task.width]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WidthSettings {
    pub small: usize,
    pub med: usize,
    pub max: usize,
}

/// The brief defaults a writer's brief takes where its `task` item sets none, from
/// `[task.briefDefaults]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct BriefDefaults {
    /// The `delegable:` text a writer child's brief carries when its item sets no `solutionSpace`
    /// (`task.briefDefaults.delegable`). Empty keeps the item's value, which renders
    /// `delegable: none`.
    pub delegable: String,
}

/// One `[task.presets.<name>]` row: the launch fields a `task` item takes where it sets none.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LaunchPreset {
    pub model: Option<String>,
    pub effort: Option<ThinkingLevel>,
    pub width: Option<String>,
    pub solution_space: Option<String>,
    pub budget: Option<SpawnBudget>,
    /// The seat the item runs, in place of the default seat (`agent`).
    pub agent: Option<String>,
    /// Catalog ids the item's review panel runs on; `[]` turns the panel off for the item.
    pub panel: Option<Vec<String>>,
    /// The playbooks the preset may be used with. Absent (`None`) means usable with any
    /// playbook; when set, a task item using this preset is refused unless the effective
    /// playbook the child receives is listed.
    pub playbooks: Option<Vec<String>>,
}

/// The keys one preset row holds, for [`super::NAMED_ROWS`]: a row key outside this list is
/// dropped with a warning, like the other tables whose rows the user names.
pub const PRESET_FIELDS: &[&str] = &[
    "model",
    "effort",
    "width",
    "solutionSpace",
    "budget",
    "agent",
    "panel",
    "playbooks",
];

/// How a unit's head is reviewed, from `task.review`: `None` starts no reviewer, `One` runs one on
/// the review seat's own model, `Panel` runs one per `task.panels` entry of the review seat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Review {
    None,
    One,
    #[default]
    Panel,
}

/// How `task wait` returns when a call names no `mode`: `all` once every selected child settled,
/// `any` as soon as one has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitMode {
    #[default]
    All,
    Any,
}

/// How a multi-item `task` call starts its children: `batch` starts every item at once,
/// `stream` keeps at most `task.streamConcurrency` of that call's children running at once
/// and starts the next queued brief as soon as one settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DispatchMode {
    #[default]
    Batch,
    Stream,
}

impl DispatchMode {
    /// The config string of this mode, as `frank config show` prints `task.dispatch`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::Stream => "stream",
        }
    }
}

/// Default of `task.streamConcurrency`: the window a `stream` dispatch call uses when neither
/// the call nor `task.streamConcurrency` sets one.
fn default_stream_concurrency() -> u32 {
    4
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskSettings {
    pub max_concurrency: usize,
    pub max_recursion_depth: u16,
    pub schema_retries: u32,
    pub empty_result_retries: u32,
    pub claim_retries: u32,
    /// Repos a report sha the run's repo does not know is resolved against, in order.
    pub claim_repos: Vec<String>,
    /// Whether a claim repo is pushed to origin at a lane's settle (`task.claimPush`).
    pub claim_push: bool,
    /// Seconds one remote git command of a lane's workspace allocation or one `git push` of a claim repo may print nothing before its process group is killed (`task.claimPushTimeoutSecs`). It also bounds the origin fetch that judges an unknown head in a `verifier` brief.
    pub claim_push_timeout_secs: u32,
    /// Milliseconds between checks of a running claim-repo push for its exit (`task.claimPushPollMs`).
    pub claim_push_poll_ms: u32,
    /// Milliseconds between progress reads while a `task` call follows a lane or waits on children (`task.progressTickMs`).
    pub progress_tick_ms: u32,
    /// Largest file, in mebibytes (1024 * 1024 bytes), a claim repo's settle commit takes (`task.claimMaxFileMb`).
    pub claim_max_file_mb: u32,
    /// Directory names a claim repo's settle commit leaves out, anywhere in the tree (`task.claimSkipDirs`).
    pub claim_skip_dirs: Vec<String>,
    /// Refused results an openers-gated `yield` may take before the tool ends the child; separate from the stop-without-yield nudge.
    pub result_retries: u32,
    /// The result openers a seat's `yield` must open with, keyed by seat name. A seat the table
    /// does not name declares nothing, so its yield keeps today's acceptance.
    pub result_openers: BTreeMap<String, Vec<String>>,
    pub brief_check: bool,
    /// Whether a repeat of a running, READY or landed lane is refused (`task.repeatCheck`); unset follows
    /// `brief_check`. Read it through [`TaskSettings::repeat_check`].
    pub repeat_check: Option<bool>,
    /// Whether a writer child's brief ends with the `# Research first` section (`task.researchFirst`).
    pub research_first: bool,
    /// The brief text a writer's brief takes where its item sets none (`task.briefDefaults`).
    pub brief_defaults: BriefDefaults,
    pub default_playbook: String,
    /// The playbook a child of each seat runs when its brief names none, keyed by seat name (`task.seatPlaybooks`).
    /// A seat the table does not name gets `default_playbook`. A row set to `""` means the seat owns its
    /// procedure: its brief carries no `playbook:` line and no playbook skeleton.
    pub seat_playbooks: BTreeMap<String, String>,
    /// The priority level a child of each seat runs at when its brief names none, keyed by seat name
    /// (`task.seatPriority`). Each value names a `[priority.<level>]` table; a seat the table does not
    /// name gets no seat priority.
    pub seat_priority: BTreeMap<String, String>,
    /// Playbook file names whose writer brief must carry a `placement:` line (`task.placementPlaybooks`).
    pub placement_playbooks: Vec<String>,
    /// The values a `placement:` line may take (`task.placementValues`).
    pub placement_values: Vec<String>,
    /// A one-item call whose brief is at most this many bytes is refused: the job is done inline. `0` turns the gate off (`task.inlineMaxBytes`).
    pub inline_max_bytes: usize,
    /// A one-item call after this many one-item calls in a row is refused while a child of that parent runs: the rest of the children go in one call. 0 turns the gate off (`task.serialLaunchLimit`).
    pub serial_launch_limit: usize,
    pub wait_mode: WaitMode,
    /// How a multi-item `task` call starts its children (`task.dispatch`): all at once (`batch`,
    /// the default) or at most `stream_concurrency` at a time (`stream`).
    #[serde(default)]
    pub dispatch: DispatchMode,
    /// Most children a `stream` dispatch `task` call keeps running at once (`task.streamConcurrency`).
    /// A value of 0 counts as 1 at the read point, as `task.progressTickMs` does.
    #[serde(default = "default_stream_concurrency")]
    pub stream_concurrency: u32,
    pub wake_on_completion: bool,
    pub auto_land: bool,
    /// Units in this repository skip their own full gate because each head is gated once
    /// inside the land car that lands it (`task.carGated`); the lander still refuses a head
    /// with no green record outside a gated car (docs/gate.md).
    pub car_gated: bool,
    pub land_script: String,
    /// The hub agent id or name that receives one `READY <branch> <sha> lane=<lane> parent=<parent>`
    /// hub message when a writing child's result opens `READY` with a `Final` claim (`task.readyNotify`);
    /// empty turns the notice off.
    pub ready_notify: String,
    pub land_batch_script: String,
    /// The command a top-level lane's brief names to gate and push its branch (`task.gateCommand`).
    pub gate_command: String,
    /// The command line the yield tool runs in a lane's worktree before it accepts a `READY <sha>` report (`task.readyCheck`); empty turns the check off.
    pub ready_check: String,
    /// The script the immediate land-queue trigger runs for a head that just got a PASS (`task.readyRescueScript`); empty turns the trigger off.
    pub ready_rescue_script: String,
    /// The script that trigger asks (`list`) whether the queue already holds the head (`task.landQueueScript`); empty turns the trigger off.
    pub land_queue_script: String,
    /// The command the metric refusal names to list the metric ids (`task.metricList`); empty names none.
    pub metric_list: String,
    pub width: WidthSettings,
    /// Each seat's review panel (`task.panels`): catalog ids, each optionally `id@level`; absent or empty means one lane on the seat's own model.
    pub panels: BTreeMap<String, Vec<String>>,
    /// How a unit's head is reviewed (`task.review`).
    pub review: Review,
    /// The catalog model ids whose reviewer verdicts are cheap reviews (`task.cheapReviewers`):
    /// their PASS counts in PASS and lands overnight, with the cheap share reported as CHEAP_PASS;
    /// a model matches an entry exactly, or that entry minus its first path segment.
    pub cheap_reviewers: Vec<String>,
    /// Whether a `task` item may name its own `model` past the seat's role row (`task.allowModelOverride`).
    pub allow_model_override: bool,
    /// Whether a reviewer seat child with no `VERDICT:` token is revived once to give one (`task.reviewVerdictSteer`).
    pub review_verdict_steer: bool,
    /// The cheaper model a lane of each seat starts on, keyed by seat name (`task.stepDown`); empty turns stepping down off.
    pub step_down: BTreeMap<String, String>,
    /// Failed tool calls in a row that step a lane up to its seat's model; 0 turns the signal off (`task.stepUpToolErrors`).
    pub step_up_tool_errors: u32,
    /// Clean model turns after which a stepped-up lane tries the cheaper model again; 0 never does (`task.stepDownCleanTurns`).
    pub step_down_clean_turns: u32,
    /// Times one lane may go back to the cheaper model after a step up (`task.stepDownReturns`).
    pub step_down_returns: u32,
    pub presets: BTreeMap<String, LaunchPreset>,
}

impl From<WidthSettings> for frank_loader::brief::WidthCounts {
    fn from(settings: WidthSettings) -> Self {
        Self {
            small: settings.small,
            med: settings.med,
            max: settings.max,
        }
    }
}

impl TaskSettings {
    /// The claim repos as paths: `~` expands and a relative path resolves against the agent
    /// directory, the rule `sessionSearch.docRoots` reads its roots by.
    pub fn claim_repo_paths(&self, agent_dir: &Path) -> Result<Vec<PathBuf>> {
        self.claim_repos
            .iter()
            .map(|text| {
                let path = frank_fs::path_utils::expand_path(text)?;
                Ok(if path.is_relative() {
                    agent_dir.join(path)
                } else {
                    path
                })
            })
            .collect()
    }

    /// Whether the repeat-launch refusal is on: `task.repeatCheck`, else `task.briefCheck`.
    pub fn repeat_check(&self) -> bool {
        self.repeat_check.unwrap_or(self.brief_check)
    }

    /// The panel entries a seat runs (`task.panels`); empty when it has none.
    pub fn panel(&self, seat: &str) -> &[String] {
        self.panels.get(seat).map_or(&[], Vec::as_slice)
    }

    /// The review panel the review seat runs under `task.review`: its `task.panels` entries under
    /// `panel`, none under `none` or `one`.
    pub fn review_panel(&self, review_seat: &str) -> &[String] {
        match self.review {
            Review::Panel => self.panel(review_seat),
            Review::None | Review::One => &[],
        }
    }
}

/// `task.panels` parsing/validation lives in [`super::task_reviewers`]; this file keeps the preset `@level` and plain-id `task.cheapReviewers` checks, so a typo fails load.
pub fn check_cheap_reviewers(settings: &Settings, agent_dir: &Path) -> Result<()> {
    let task = settings.get::<TaskSettings>();
    if task.cheap_reviewers.is_empty() { return Ok(()); }
    let catalog = frank_ai::catalog::load_lenient(agent_dir)?;
    for id in &task.cheap_reviewers {
        if let Err(error) = catalog.check_reference(id) { bail!("task.cheapReviewers: {error:#}"); }
    }
    Ok(())
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "task.maxConcurrency",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "Most task lanes active at once per session. Additional lanes wait in the daemon and retain their IDs. A value of 0 leaves the limit unlimited. A negative value is rejected at load.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.maxRecursionDepth",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "Depth at which a child loses the `task` tool. The root agent is depth 0 and its children are depth 1, and a child's children are depth 2. At `0` the root loses `task`. The default `2` removes `task` from a depth-2 child, so a grandchild has no `task`. `1` allows children but no grandchildren.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.schemaRetries",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "3",
        doc: "Times a `yield` payload that does not match the seat's `output` schema goes back to the child as a tool error. The next bad payload after the budget ends the child as failed. A child whose seat does not list `yield` is never offered it, so this budget has no effect there.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.emptyResultRetries",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "3",
        doc: "Times an empty `yield` object goes back to the child as a tool error. The next empty object after the budget ends the child as failed. A child whose seat does not list `yield` is never offered it, so this budget has no effect there.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.claimRetries",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1",
        doc: "Times a `yield` whose READY <sha> claim fails the git check goes back to the child as a tool error naming the verdict. The next failed claim after the budget ends the child, and its lane settles failed with the verdict in its error.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.claimRepos",
        category: Category::Lanes,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Git repositories a `READY <sha>` report's sha is resolved against when the run's repository does not know it, in order. An investigation lane commits its report to the vault repo and yields that sha; the whole landing check then runs in the repo that resolves it, so a sha no listed repo knows is still refused. A relative path resolves against the agent directory, and `~` expands. At a lane's settle the daemon commits a claim repo's uncommitted changes, naming the lane, and pushes the repo to origin when `task.claimPush` is `true`, the repo has an origin, and it is ahead of its upstream or has no upstream to compare with; a repo with no origin is committed but not pushed; failures are logged and never fail the settle.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.claimPush",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Push a claim repo to origin at a lane's settle when the repo has an origin and is ahead of its upstream, or has no upstream to compare with. `false` keeps the commits local: the settle commits and never runs `git push`. At most one push runs per repo; a repo asked for again while its push runs is pushed once more when that push ends. Each push stops after `task.claimPushTimeoutSecs`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.claimPushTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds one remote git command of a lane's workspace allocation may print nothing before its process group is killed. The commands are the daemon's base fetch, default-branch fetch and `ls-remote`, and the default-branch fetch and `ls-remote` that `frank lane spawn --write` runs to check the brief, bounded whether or not `task.claimPush` is `true`. The fetches run with `--progress --keep`: a transfer that moves keeps printing and is not cut however long it takes, and a cut one leaves no commit without its files. `ls-remote` prints only its answer, so the limit is its whole run. If a named base fetch stops at this limit, the lane fails; a default-branch fetch that stops at the limit falls back as any failed fetch does (`frank lane spawn` prints a note and goes on from the last fetched tip). Also bounds one `git push` of a claim repo at settle when `task.claimPush` is `true`; a timed-out push is logged. It also bounds the origin fetch that judges an unknown head in a `verifier` brief.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.claimPushPollMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "100",
        doc: "Milliseconds between checks of a running claim-repo push for its exit. A value of 0 counts as 1. Applies only when `task.claimPush` is `true`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.progressTickMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds between progress reads while a task batch runs or a task call waits on children. The task card and the panel feed see elapsed time move at this interval. A task batch sends one progress update per tick, not one per child, carrying no args and no task or brief text. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.claimMaxFileMb",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "10",
        doc: "Files larger than this many mebibytes (MiB, 1024 * 1024 bytes) stay out of a claim repo's settle commit. The daemon logs one summary line per settle for the files it skips this way. A file at or under the limit is committed as before.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.claimSkipDirs",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: "[\"target\"]",
        doc: "Directory names a claim repo's settle commit leaves out wherever they appear in the tree, for build output. The daemon logs one summary line per affected directory per settle, with its path count.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.resultRetries",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1",
        doc: "Refused results an openers-gated `yield` may take before the tool ends the child as failed. A refusal names the seat's openers and leaves the turn running; the next refusal after the budget ends the child. Separate from the stop-without-yield nudge, which the daemon grants on a stop, not on a yield. Seats `task.resultOpeners` does not name are never gated, so this budget has no effect there.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.resultOpeners",
        category: Category::Lanes,
        ty: SettingTy::Table("list"),
        default: r#"{ "frank" = ["READY", "BLOCKED", "ROUTINE", "SEV"] }"#,
        doc: "Result openers a seat's `yield` must open with, keyed by seat name. The gate reads the first line of the payload's `report` string, or of the prose a bare `yield` submits, and refuses a first line that opens none of the named words: the child gets a tool error that names them and where the opener line goes, and the turn continues. The refusal budget is `task.resultRetries`, separate from the stop-without-yield nudge; when it is spent the tool ends the child and its lane settles `failed` with the openers named. A `READY <sha>` first line is also git-checked through `task.claimRetries`. A seat the table does not name declares nothing and keeps today's acceptance.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.briefCheck",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Refuse a `task` item before any child spawns when its brief is not complete for what the child can do. A child that can edit (`edit` or `write` among the tools it runs with) must have a non-empty `# Target`, `# Change` and `# Acceptance`, each Acceptance line a backticked command of more than one word (or a `./script` path), with a quoted string or an exit status allowed alongside it but never instead, and no placeholder in angle brackets such as `<crate>`; each path under `# Target` must exist at the lane base; a path the lane creates is marked `(new)`. A read-only child is checked only for an unfilled `{NAME}` or `{{name}}` placeholder. Every item must build its brief. The refusal returns one line per problem, each naming the valid form with an `e.g.` example, so the model fixes the item and calls again. `false` spawns every item as written. `vibe_spawn` is never checked.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.repeatCheck",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "unset",
        doc: "Refuse a writer launch that repeats a running, READY or landed lane, on the `task` tool and `lane spawn`. Unset (the default) follows `task.briefCheck`; set, it decides alone and turns no other brief check on or off. `vibe_spawn` is never refused. The refusal can be wrong: a replay of the rule over 1583 landed launches refused 54 of them. `touches-again lane-N` in an item's text builds it anyway.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.researchFirst",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "A writer child's brief ends with a `# Research first` section that tells it to run GitHub code search, then the web, to write a `References:` line first, and to lift what it finds verbatim. Read-only children get none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.briefDefaults.delegable",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The `delegable:` text a writer child's brief carries when its `task` item sets no `solutionSpace` and the child has the task tool. A writer is a seat whose tools include `edit` or `write`. The item's own `solutionSpace`, or the one its preset fills, still wins; this key only fills the slot they leave empty. Empty leaves the item's value, which renders `delegable: none`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.defaultPlaybook",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "none",
        doc: "Playbook named for a task item whose brief has no `playbook:` line and whose seat task.seatPlaybooks does not name. `none` means no playbook. A helper type with no row in task.seatPlaybooks and no default playbook is given no runbook and needs only a `Done when` line in its brief; a type with a row, a default playbook, or factory.enabled on keeps the full brief rules. The result names the default it used.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.seatPlaybooks",
        category: Category::Lanes,
        ty: SettingTy::Table("str"),
        default: r#"{ "explorer" = "none", "researcher" = "research.md", "reviewer" = "none", "verifier" = "verify.md", "mechanical" = "refactoring.md", "implementer" = "none", "bug-fixer" = "bug-fix.md", "diagnose" = "diagnose.md", "planner" = "multi-phase-plan.md", "perf-engineer" = "perf-issue.md", "lander" = "landing.md", "rebaser" = "rebase-branch.md", "evaluator" = "eval.md", "watcher" = "research.md", "synthesizer" = "research.md", "sonic" = "refactoring.md", "babysitter" = "pr-babysitter.md", "designer" = "research.md", "docs-keeper" = "feature.md", "feature-builder" = "feature.md", "frank" = "feature.md", "lead" = "orchestrate.md", "librarian" = "research.md", "refactorer" = "refactoring.md", "root" = "orchestrate.md" }"#,
        doc: "Playbook file name each seat's child runs when its brief names none, keyed by seat name. Its value `none` is accepted here. A task item's own playbook, or a `playbook:` line in its brief, wins over this table; a seat the table does not name gets task.defaultPlaybook. A helper type with no row here and no default playbook is given no runbook and needs only a `Done when` line in its brief; a type with a row, a default playbook, or factory.enabled on keeps the full brief rules. A row set to `none` (any case) or to an empty string means no playbook: its brief carries no playbook line and no skeleton, and a task item's own playbook file still wins for one launch.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.seatPriority",
        category: Category::Lanes,
        ty: SettingTy::Table("str"),
        default: r#"{ "feature-builder" = "high" }"#,
        doc: "Priority level a seat's child runs at when its brief names none, keyed by seat name. Each value is a `[priority.<level>]` name; the shipped default is `feature-builder` at `high`. A brief's own `priority:` line wins over this table; a seat the table does not name gets no seat priority.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.placementPlaybooks",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: r#"["feature.md"]"#,
        doc: "Playbook file names whose writer brief must carry a placement: line. A writer child whose brief runs one of these playbooks (its playbook: line, or the task.defaultPlaybook it gets) must write a line placement: <value> - <reason>, with <value> one of task.placementValues and a reason of at least three words. Other playbooks, such as bug-fix.md, need no placement line. An empty list asks for no placement line anywhere.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.placementValues",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: r#"["core", "extension", "skill", "hook", "role", "script"]"#,
        doc: "The values a placement: line of a brief whose playbook is in task.placementPlaybooks may take. core names a Rust crate change and the SDK gap it closes; extension, skill, hook, role and script build through that extension point. The rule and its reasons are in docs://docs/issue-brief.md. An empty list refuses every such brief.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.inlineMaxBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "A `task` call with exactly one item whose brief is at most this many bytes is refused before any lane starts, and the refusal tells the parent to do the job inline. The brief is the item's `task`, `goal`, `target`, `change` and `acceptance` text. The gate applies only while `task.briefCheck` is on, so `vibe_spawn` and a `briefCheck = false` run are not gated. An item whose seat is `lanes.reviewSeat` or `verifier` is never refused, since a review or a check of a small diff is the job those seats exist for. `0` turns the gate off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.wakeOnCompletion",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Start a turn when a child settles while the chat is idle. The turn hands the child's result to the model. `false` keeps the result until your next message, when the model reads it at its next steering point. The transcript draws the result as a card either way.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.autoLand",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Land a writing child's READY branch when its claim is Final, using the script named by `task.landScript`; the daemon lane landing runs it at settle; the root chat's task settle sends a READY notice instead of landing it. A lane's own `task` children are never landed this way: the lane merges them into its unit and the unit lands. A lane no `task` call collects, one an operator spawned with `frank lane spawn` at the top level (not nested with `--parent`), is landed by the daemon at settle the same way, with the install deferred (`LAND_INSTALL=0`). `false` leaves landing to a caller, as CONTRIBUTING.md's Landing section describes. On these autoLand paths the lane's Review text reaches the landing row's seventh column (`review`) through `LAND_REVIEW`. Known limit: a root hand landing of one branch honours `LAND_REVIEW` when the root sets it; a run of more than one branch (the drain script with several GREEN branches) always records `unreported`, because one value cannot name several units' verdicts. When two or more READY heads are queued in this process and the batch lander is present, they land as one batch in the order they became ready. A missing script keeps the one-head path. A batch that exits non-zero is reported with each head's branch name and those heads are landed one at a time.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.carGated",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Skip a top-level unit lane's own full gate because each head is gated once inside the land car that lands it; the lander still refuses a head with no green record outside a gated car (docs/gate.md). On, every READY head routes through the batch lander with `LAND_CAR_GATED=1`, one head included, so the merged car head is gated once. Off, one head lands alone and two or more batch as before. Project layer only.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.landScript",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The script that lands a READY branch when its claim is Final, run as `<script> origin/<branch>` by the daemon lane landing that `task.autoLand` turns on at settle. Empty, the default, refuses such a landing with a message that names this key, and a top-level lane's READY claim passes unchecked, and its result says no gate checked it. A relative path resolves against the repository root. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.readyNotify",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The hub agent id or name that receives one hub message, `READY <branch> <sha> lane=<lane> parent=<parent>` (branch `frank/lane/<lane>`), when a writing child's result opens `READY` and its claim is Final; empty, the default, turns it off. The root chat's task settle sends it on the `task.autoLand` path; a send the hub refuses or leaves undelivered is logged once and never alters the child's result.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.landBatchScript",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The script that lands several READY heads as one batch, run as `<script> <branch>... --name <name>`. Empty, the default, lands each head on its own through `task.landScript`. A relative path resolves against the repository root. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.gateCommand",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The command a top-level worktree lane's brief tells it to push its branch through, as `<command>`: the command gates the branch head, publishes it and prints READY or GREEN with a sha. Empty, the default, leaves the brief saying nothing about a gate, and the lane reports its commit for its caller to land. This repository sets its gate command in its `.frank/settings.toml`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.readyCheck",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "A command line the `yield` tool runs with `sh -c` in the lane's worktree when a lane that may commit yields a `READY <sha>` report the git and gate check accepts, with a limit of 60 seconds. A non-zero exit refuses the yield with the command's output at most `judge.checkRetries` times, then the report is accepted with the failure text appended. A command that is missing, cannot start, is killed by a signal or runs past the limit never refuses. Empty, the default, turns the check off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.readyRescueScript",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The Python script the daemon runs as `python3 <script> --head <sha> --queue` when a head gets a PASS, so it is queued at once instead of waiting for that script's own timer. A relative path resolves against the repository root; a script that does not exist is skipped. Empty, the default, turns the trigger off, as an empty `task.landQueueScript` does.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.landQueueScript",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The Python script the land-queue trigger runs as `python3 <script> list` before `task.readyRescueScript`, to skip a head the queue already holds. A relative path resolves against the repository root. Empty, the default, turns the trigger off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.metricList",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The command the metric refusal names to list the ids a metric line may use. Empty, the default, names no command and the refusal omits the list clause. This repository sets its listing command in its own `.frank/settings.toml`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.width.small",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1",
        doc: "Workers a `width: small` task item tells its child to fan out to. The child's brief states the count in its `width:` line, and a count of 0 states that it fans out to nobody.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.width.med",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "3",
        doc: "Workers a `width: med` task item tells its child to fan out to. The child's brief states the count in its `width:` line, and a count of 0 states that it fans out to nobody.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.width.max",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "6",
        doc: "Workers a `width: max` task item tells its child to fan out to. The child's brief states the count in its `width:` line, and a count of 0 states that it fans out to nobody.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.panels",
        category: Category::Lanes,
        ty: SettingTy::Table("list"),
        default: "{}",
        doc: "Seat name to catalog model ids, each optionally `id@level` for that lane's thinking level. Absent or empty for a seat means one lane on that seat's own model; each entry is one lane on that model, all with the same brief. A preset's `panel` wins for a launch that picks it, and `[]` there turns the panel off. The reviewer seat's panel is `task.panels.reviewer`. An unknown id or `@level` fails settings load and names the key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.review",
        category: Category::Lanes,
        ty: SettingTy::Enum(&["none", "one", "panel"]),
        default: "panel",
        doc: "How a unit's head is reviewed: \"none\" (its brief says to start no reviewer), \"one\" (one reviewer on the review seat's own model, whatever task.panels lists) or \"panel\" (one reviewer per task.panels entry of the review seat; one reviewer when that list is empty). A setup (profile) usually sets it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.cheapReviewers",
        category: Category::Lanes,
        ty: SettingTy::List("model"),
        default: "[]",
        doc: "Catalog model ids whose reviewer verdicts are cheap reviews. A review run is cheap when its model equals a listed id, or that id with its first path segment dropped when the id has at least two segments, so `vercel/meta/muse-ember-1.1` matches a run on `meta/muse-ember-1.1` but not on `evilmeta/muse-ember-1.1` or the bare `muse-ember-1.1`; a caller-explicit lane label starting `cheap-review`/`cheapreview` (case-insensitive) marks a run cheap in the Rust gate, which requires the caller-explicit name (`label_explicit`); `tools/review-ready.py` counts only the hyphenated `cheap-review` prefix, because `lane_runs` stores no explicit flag. A cheap PASS counts in PASS and lands overnight, with `tools/review-ready.py --verdicts` also reporting the cheap share as CHEAP_PASS and `--cheap-landed` listing heads whose only PASS rows are cheap for a later full review; a cheap FAIL still counts as FAIL. A cheap verdict does not refuse a later full reviewer or verifier launch in the `task` tool. Empty marks no model cheap. An unknown id fails settings load and names the key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "task.allowModelOverride",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether a `task` item may carry its own `model`. `true` (the default) lets a `task` item's `model` win over the seat's role row, so fill it on a one-off and omit it otherwise; `false` refuses an item that names a model and the seat's role row decides. A preset's `model` is never refused.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.reviewVerdictSteer",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "A reviewer seat child (`lanes.reviewSeat`) whose final text names no verdict word (the word after its last `VERDICT:`, at any position on a line) is revived once with a steer asking for the VERDICT token. If the revived result still has none, or no session was saved to steer, the child settles `failed` with the reason as its error. A child read back after a daemon handover, or revived by `write agent://`, is not steered: it settles `failed` when it has no such token. `false` keeps the first result.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.stepDown",
        category: Category::Lanes,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "Cheaper model a lane of each seat starts on, keyed by seat name, each value a model selector. A lane whose spawn named no model starts on it and steps up to its seat's own model when the cheaper one fails. Empty, the default, turns stepping down off. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.stepUpToolErrors",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "5",
        doc: "Failed tool calls in a row after which a lane on its `task.stepDown` model steps up to its seat's own model. `0` turns this signal off. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.stepDownCleanTurns",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "20",
        doc: "Clean model turns after a step up before the lane tries its `task.stepDown` model again. `0` never goes back on clean turns. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.stepDownReturns",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "3",
        doc: "How many times one lane may go back to its `task.stepDown` model after a step up. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.presets",
        category: Category::Lanes,
        ty: SettingTy::Table("preset"),
        default: "{}",
        doc: "Named launch bundles a `task` item picks with `preset`. Each preset takes `model`, `effort`, `budget`, `width`, `solutionSpace`, `agent`, `panel` and `playbooks`, all optional; the item's own fields win and `budget` merges per axis. `agent` is the seat the item runs. `panel` is the list of catalog model ids the item's review panel runs on, each optionally `id@level` for that reviewer's thinking level as in `task.panels.reviewer`: `[]` turns the panel off for the item even when `task.panels.reviewer` is set, and an absent `panel` leaves `task.panels.reviewer` in force. `playbooks` is the list of playbooks the preset may be used with: absent means usable with any playbook, and when set a task item using this preset is refused unless the effective playbook the child receives is listed; an empty `playbooks` list, an entry that is blank after trimming or a duplicate entry (judged after trimming) fails settings load. An unknown preset refuses the item and names the configured presets. A bad `effort` fails settings load; a bad `model`, `width` or reviewer id refuses the spawn through the item checks, and a preset's bad model or reviewer id names the preset.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.waitMode",
        category: Category::Lanes,
        ty: SettingTy::Enum(&["all", "any"]),
        default: "all",
        doc: "Wait mode of task wait when the call has no mode: all waits for every selected child, any returns as soon as one settles. Either mode also returns early once a child has held a full `lanes.stallSecs`, naming what the daemon knows the helper is doing (thinking on an open model request, running a tool call, waiting for a build place, or no sign of life); only the last names `frank lane cancel`. A call's mode argument overrides it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.dispatch",
        category: Category::Lanes,
        ty: SettingTy::Enum(&["batch", "stream"]),
        default: "batch",
        doc: "How a multi-item `task` call starts its children: `batch` (the default) starts every item at once, as before; `stream` keeps at most `task.streamConcurrency` of that call's children running at once and starts the next queued brief as soon as one settles. A call's `dispatch` argument overrides it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "task.streamConcurrency",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "4",
        doc: "Most children a `stream` dispatch `task` call keeps running at once. A value of 0 counts as 1. A call's `concurrency` argument overrides it (0 counts as 1); it is ignored in `batch` mode.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "task.maxConcurrency" => settings.get::<TaskSettings>().max_concurrency.to_string(),
        "task.maxRecursionDepth" => settings.get::<TaskSettings>().max_recursion_depth.to_string(),
        "task.schemaRetries" => settings.get::<TaskSettings>().schema_retries.to_string(),
        "task.emptyResultRetries" => settings.get::<TaskSettings>().empty_result_retries.to_string(),
        "task.claimRetries" => settings.get::<TaskSettings>().claim_retries.to_string(),
        "task.claimRepos" => {
            let repos = &settings.get::<TaskSettings>().claim_repos;
            if repos.is_empty() {
                "[]".to_owned()
            } else {
                format!(
                    "[{}]",
                    repos
                        .iter()
                        .map(|repo| format!("{repo:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        "task.claimPush" => settings.get::<TaskSettings>().claim_push.to_string(),
        "task.allowModelOverride" => settings.get::<TaskSettings>().allow_model_override.to_string(),
        "task.reviewVerdictSteer" => settings.get::<TaskSettings>().review_verdict_steer.to_string(),
        "task.claimPushTimeoutSecs" => settings.get::<TaskSettings>().claim_push_timeout_secs.to_string(),
        "task.claimPushPollMs" => settings.get::<TaskSettings>().claim_push_poll_ms.to_string(),
        "task.progressTickMs" => settings.get::<TaskSettings>().progress_tick_ms.to_string(),
        "task.claimMaxFileMb" => settings.get::<TaskSettings>().claim_max_file_mb.to_string(),
        "task.claimSkipDirs" => {
            let dirs = &settings.get::<TaskSettings>().claim_skip_dirs;
            if dirs.is_empty() {
                "[]".to_owned()
            } else {
                format!(
                    "[{}]",
                    dirs.iter()
                        .map(|dir| format!("{dir:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        "task.resultRetries" => settings.get::<TaskSettings>().result_retries.to_string(),
        "task.resultOpeners" => {
            let openers = &settings.get::<TaskSettings>().result_openers;
            if openers.is_empty() {
                "{}".to_owned()
            } else {
                openers
                    .iter()
                    .map(|(seat, words)| format!("{seat}={}", words.join(",")))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "task.briefCheck" => settings.get::<TaskSettings>().brief_check.to_string(),
        "task.repeatCheck" => settings.get::<TaskSettings>().repeat_check().to_string(),
        "task.researchFirst" => settings.get::<TaskSettings>().research_first.to_string(),
        "task.briefDefaults.delegable" => settings
            .get::<TaskSettings>()
            .brief_defaults
            .delegable
            .clone(),
        "task.defaultPlaybook" => settings.get::<TaskSettings>().default_playbook.clone(),
        "task.seatPlaybooks" => {
            let playbooks = &settings.get::<TaskSettings>().seat_playbooks;
            if playbooks.is_empty() {
                "{}".to_owned()
            } else {
                playbooks
                    .iter()
                    .map(|(seat, playbook)| format!("{seat}={playbook}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "task.seatPriority" => {
            let priorities = &settings.get::<TaskSettings>().seat_priority;
            if priorities.is_empty() {
                "{}".to_owned()
            } else {
                priorities
                    .iter()
                    .map(|(seat, level)| format!("{seat}={level}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "task.placementPlaybooks" | "task.placementValues" => placement::value(settings, id),
        "task.inlineMaxBytes" => settings.get::<TaskSettings>().inline_max_bytes.to_string(),
        "task.waitMode" => match settings.get::<TaskSettings>().wait_mode {
            WaitMode::All => "all",
            WaitMode::Any => "any",
        }
        .to_owned(),
        "task.dispatch" => settings.get::<TaskSettings>().dispatch.as_str().to_owned(),
        "task.streamConcurrency" => settings.get::<TaskSettings>().stream_concurrency.to_string(),
        "task.wakeOnCompletion" => settings
            .get::<TaskSettings>()
            .wake_on_completion
            .to_string(),
        "task.autoLand" => settings.get::<TaskSettings>().auto_land.to_string(),
        "task.carGated" => settings.get::<TaskSettings>().car_gated.to_string(),
        "task.landScript" => settings.get::<TaskSettings>().land_script.clone(),
        "task.readyNotify" => settings.get::<TaskSettings>().ready_notify.clone(),
        "task.landBatchScript" => settings.get::<TaskSettings>().land_batch_script.clone(),
        "task.gateCommand" => settings.get::<TaskSettings>().gate_command.clone(),
        "task.readyCheck" => settings.get::<TaskSettings>().ready_check.clone(),
        "task.readyRescueScript" => settings.get::<TaskSettings>().ready_rescue_script.clone(),
        "task.landQueueScript" => settings.get::<TaskSettings>().land_queue_script.clone(),
        "task.metricList" => settings.get::<TaskSettings>().metric_list.clone(),
        "task.width.small" => settings.get::<TaskSettings>().width.small.to_string(),
        "task.width.med" => settings.get::<TaskSettings>().width.med.to_string(),
        "task.width.max" => settings.get::<TaskSettings>().width.max.to_string(),
        "task.panels" => {
            let panels = &settings.get::<TaskSettings>().panels;
            if panels.is_empty() { "{}".to_owned() } else {
                panels.iter().map(|(seat, ids)| format!("{seat}=[{}]", ids.join(", "))).collect::<Vec<_>>().join(", ")
            }
        }
        "task.review" => match settings.get::<TaskSettings>().review {
            Review::None => "none",
            Review::One => "one",
            Review::Panel => "panel",
        }
        .to_owned(),
        "task.cheapReviewers" => {
            let cheap = &settings.get::<TaskSettings>().cheap_reviewers;
            if cheap.is_empty() {
                "[]".to_owned()
            } else {
                format!("[{}]", cheap.join(", "))
            }
        }
        "task.stepDown" => {
            let models = &settings.get::<TaskSettings>().step_down;
            if models.is_empty() {
                "{}".to_owned()
            } else {
                models
                    .iter()
                    .map(|(seat, model)| format!("{seat}={model}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "task.stepUpToolErrors" => settings.get::<TaskSettings>().step_up_tool_errors.to_string(),
        "task.stepDownCleanTurns" => settings.get::<TaskSettings>().step_down_clean_turns.to_string(),
        "task.stepDownReturns" => settings.get::<TaskSettings>().step_down_returns.to_string(),
        "task.presets" => {
            let presets = &settings.get::<TaskSettings>().presets;
            if presets.is_empty() {
                "{}".to_owned()
            } else {
                presets
                    .iter()
                    .map(|(name, preset)| format!("{name}={}", preset_fields(preset)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        _ => return None,
    })
}

/// One preset's set fields, space-separated: `model:<id>`, `agent:<seat>`, `panel:<ids>`,
/// `playbooks:[<names>]`, `effort:<level>`, `width:<name>`, `solutionSpace:<scope>`, then `budget:<axis>=<n>` per set axis.
fn preset_fields(preset: &LaunchPreset) -> String {
    let mut fields = Vec::new();
    if let Some(model) = &preset.model {
        fields.push(format!("model:{model}"));
    }
    if let Some(agent) = &preset.agent {
        fields.push(format!("agent:{agent}"));
    }
    if let Some(panel) = &preset.panel {
        fields.push(format!("panel:[{}]", panel.join(", ")));
    }
    if let Some(playbooks) = &preset.playbooks {
        fields.push(format!("playbooks:[{}]", playbooks.join(", ")));
    }
    if let Some(effort) = preset.effort {
        fields.push(format!("effort:{}", effort.name()));
    }
    if let Some(width) = &preset.width {
        fields.push(format!("width:{width}"));
    }
    if let Some(scope) = &preset.solution_space {
        fields.push(format!("solutionSpace:{scope}"));
    }
    if let Some(budget) = preset.budget {
        let axes = [
            ("requests", budget.requests),
            ("inputTokens", budget.input_tokens),
            ("outputTokens", budget.output_tokens),
            ("usdMicros", budget.usd_micros),
            ("wallSecs", budget.wall_secs),
            ("accountUsage", budget.account_usage.map(u64::from)),
        ];
        fields.extend(
            axes.into_iter()
                .filter_map(|(axis, value)| value.map(|value| format!("budget:{axis}={value}"))),
        );
    }
    fields.join(" ")
}

mod landing;
mod placement;
mod presets;
pub use landing::{landing_scripts, LandingScripts, ProjectLander};
pub use presets::check;

impl Group for TaskSettings {
    type Doc = Settings;
    const KEY: &'static str = "task";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r##"# Subagent `task` tool limits. The donor task/settings.ts:376-380@1c291b8 defaults maxConcurrency
# to 32 and treats 0 as unlimited. Frank ships 0, no cap. Depth stays 2.
# The donor's negative depth that disables the cap is not taken: frank's depth is unsigned. The yield retry defaults come from the donor
# packages/coding-agent/src/tools/yield.ts:279,:287@4a780a40cd and old Frank
# crates/frank_orch/src/yield_.rs:7,:155@362917b0, because pi 746d995 has neither key. `briefCheck` is Frank's own and on:
# a writer's brief is checked in full and its Target paths must exist at the lane base. The donor's task tool takes free `task`
# text plus `solutionSpace` with no brief check (docs/tools/task.md@4a780a40cd).
maxConcurrency = 0
maxRecursionDepth = 2
schemaRetries = 3
emptyResultRetries = 3
claimRetries = 1
# Repos a report sha the run's repo does not know is resolved against, in order. An
# investigation lane commits its report to the vault repo and yields that sha.
claimRepos = []
claimPush = false
claimPushTimeoutSecs = 60
claimPushPollMs = 100
progressTickMs = 1000
claimMaxFileMb = 10
claimSkipDirs = ["target"]
# Refused results an openers-gated `yield` may take before the tool ends the child. One refusal tells the child the accepted openers; the next one ends it. Separate from the yield nudge.
resultRetries = 1
# The result openers a seat's `yield` must open with, keyed by seat name. A seat not named declares nothing. The unit lead `frank` declares READY, BLOCKED, ROUTINE and SEV.
resultOpeners = { "frank" = ["READY", "BLOCKED", "ROUTINE", "SEV"] }
briefCheck = true
# A writer child's brief ends with the `# Research first` section: GitHub code search, then the web.
researchFirst = true
# The playbook a child runs when its seat has no row in seatPlaybooks and its brief names none. `none` means no playbook: a helper type with no row and no default playbook is given no runbook and needs only a `Done when` line in its brief. A type with a row, a default playbook, or factory.enabled on keeps the full brief rules.
defaultPlaybook = "none"
# The playbook a seat's child runs when its brief names none, keyed by seat name. A seat not named gets defaultPlaybook. A helper type with no row here and no default playbook is given no runbook and needs only a `Done when` line in its brief; a type with a row, a default playbook, or factory.enabled on keeps the full brief rules.
seatPlaybooks = { "explorer" = "none", "researcher" = "research.md", "reviewer" = "none", "verifier" = "verify.md", "mechanical" = "refactoring.md", "implementer" = "none", "bug-fixer" = "bug-fix.md", "diagnose" = "diagnose.md", "planner" = "multi-phase-plan.md", "perf-engineer" = "perf-issue.md", "lander" = "landing.md", "rebaser" = "rebase-branch.md", "evaluator" = "eval.md", "watcher" = "research.md", "synthesizer" = "research.md", "sonic" = "refactoring.md", "babysitter" = "pr-babysitter.md", "designer" = "research.md", "docs-keeper" = "feature.md", "feature-builder" = "feature.md", "frank" = "feature.md", "lead" = "orchestrate.md", "librarian" = "research.md", "refactorer" = "refactoring.md", "root" = "orchestrate.md" }
seatPriority = { "feature-builder" = "high" }
# Playbooks whose writer brief must carry a `placement:` line, and the values that line may take.
placementPlaybooks = ["feature.md"]
placementValues = ["core", "extension", "skill", "hook", "role", "script"]
inlineMaxBytes = 0
serialLaunchLimit = 4
waitMode = "all"
# How a multi-item task call starts its children: batch starts all at once; stream keeps at most streamConcurrency running and starts the next as one settles.
dispatch = "batch"
streamConcurrency = 4
wakeOnCompletion = true
autoLand = true
# Units in this repository skip their own full gate because each head is gated once inside the land car that lands it.
# The lander still refuses a head with no green record outside a gated car (docs/gate.md, task.carGated).
carGated = false
landScript = ""
# The hub agent id or name that receives one `READY <branch> <sha> lane=<lane> parent=<parent>` notice when a writing child's result opens READY with a Final claim. Empty turns it off.
readyNotify = ""
landBatchScript = ""
gateCommand = ""
readyCheck = ""
# The scripts of the immediate land-queue trigger; either one empty turns it off.
readyRescueScript = ""
landQueueScript = ""
metricList = ""
# Review panel per seat name, each seat's catalog ids (`id@level` optional). Absent or empty keeps one lane on the seat's own model.
panels = {}
# How a unit's head is reviewed: "none", "one" (one reviewer on the review seat's model) or "panel" (one per panels entry).
review = "panel"
# Catalog model ids whose reviewer verdicts are cheap reviews (PASS lands; cheap share is CHEAP_PASS)
# in tools/review-ready.py and the task tool's review-head check; a model matches an entry exactly or minus its first segment.
cheapReviewers = []
# Whether a `task` item may carry its own `model`. On: fill it on a one-off; omit it and the seat's role row decides. Off: the seat's role row decides for every item.
allowModelOverride = true
# A reviewer seat child whose final text names no verdict word (the word after its last `VERDICT:`) is revived once to give one.
reviewVerdictSteer = true
# The cheaper model a lane of each seat starts on, keyed by seat name. Empty turns stepping down off.
stepDown = {}
# Failed tool calls in a row that step a lane up (0 = off), clean turns before it tries the cheaper model
# again (0 = never), and how many times one lane may go back.
stepUpToolErrors = 5
stepDownCleanTurns = 20
stepDownReturns = 3
# Named launch presets a task item picks with `preset`; the item's own fields win and budget merges per axis.
# A preset fills the model, effort, budget, width and solutionSpace an item leaves out.
# A preset's `playbooks` lists the playbooks it may be used with; absent allows any playbook.
[presets]
# fast = { model = "grok/grok-code-fast-1", effort = "low" }
# Workers a `width: small|med|max` task item tells its child to fan out to. The brief's `width:`
# line states the count, so the number a child reads comes from here.
[width]
small = 1
med = 3
max = 6
# The brief text a writer's brief takes where its item sets none. `delegable` fills the item's
# `solutionSpace` slot when that is empty, so a brief written without one still names its workers.
[briefDefaults]
delegable = ""
"##;
}

