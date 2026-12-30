//! The `yield` tool: a child agent submits its final result object and its turn ends there. The arguments are
//! the payload, or the `data` object of the reference implementation's `{data: ...}` envelope; the tool result carries
//! it under `details.data`, and the parent's `task` call receives that object. A seat's `output` schema is checked on every payload.
//! A mismatch or an empty object is a retryable error up to the bounds in `YieldLimits`; past a bound the child
//! stops with a terminal error and the parent gets a failure. An accepted `READY <sha>` claim also runs the
//! `task.readyCheck` command (`ready_check.rs`), whose failure refuses it up to `judge.checkRetries` times and whose `FLAG ` lines go on the report when it passes. Donors: old Frank `crates/frank_orch/src/yield_.rs`
//! (schema walk, retry counters), `crates/frank_agent/src/yield_install.rs` (terminal text, parameter shape), and the
//! reference implementation's `packages/coding-agent/src/tools/yield.ts`.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use frank_types::ToolName;

use frank_config::text::{YieldText, fill};

pub const NAME: ToolName = ToolName::new("yield");

use frank_archive::claim_check::{landing_claim, landing_sha};
use frank_archive::claim_check::{
    CallCounts, ClaimVerdict, ProcessGitView, RefuseReason, WrittenPaths, YieldClaim,
    check_claim_with_paths, parse_ready_line,
};
use frank_archive::gate_record::{NO_GATE_RUN_RETRIES, no_gate_run_text};
use crate::empty_lane::is_empty_prose;
use crate::host::LaneHost;
use crate::judge::{CatalogCheck, cut_from_front, parse_acceptance, score_lines};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_proc::silence_limit::run_bounded;
use frank_session::session::lane_report::{PICTURES_DETAIL, yield_report_images};
use frank_settings::{Settings, lanes::LanesSettings, task::TaskSettings};

mod blocked;
mod code_shape;
mod ready_check;
mod results;
mod schema;
mod stopped;
use blocked::{
    BLOCKED_REFUSALS, git_unread, json_report, ready_without_sha, report_is_blocked, since_accepted,
};
pub use blocked::{
    BlockedGuard, brief_is_shared_checkout, contained_in_trunk, opening_line, yield_is_blocked,
    yield_report_text,
};
pub use code_shape::brief_is_research_lane;
pub use stopped::{StoppedText, stopped_text_refusal};
use code_shape::code_lane_refusal;
use results::{append_report_line, bump, error_result, mark_blocked_cap, refusal, resolved_report};
use schema::{branch_declares, check_node, is_declared, is_jtd_schema, json_type, jtd_form, parse_schema};

const CASE_RUNNING: &str = "running-children";
const CASE_REVIEW_FAIL: &str = "review-fail";
const CASE_UNREVIEWED: &str = "unreviewed";
const CASE_NO_MESSAGE: &str = "no-message";
const CASE_GIT_UNREAD: &str = "git-unread";

/// The program each git check of a yield runs, through `run_bounded` only: a bare spawn that hangs holds
/// the yield, and with it the lane.
const GIT: &str = "git";
/// How long one git check of a yield may run: the limit frank-daemon's `GIT_DEADLINE_SECS` sets on each
/// git call of a settle.
const GIT_DEADLINE_SECS: u64 = 300;
const GIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(GIT_DEADLINE_SECS);

pub fn entry<C: AsRef<Settings>, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<Settings>, H: LaneHost>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    if env.depth == 0 {
        return Ok(None);
    }
    let yield_text = env.text.tools.r#yield.clone();
    // Only a seat that can start children owes waits and re-reviews, and only a seat with the hub
    // tool owes its parent one message, so a leaf with neither is never refused.
    let blocked = (env.offers_task || env.offers_hub)
        .then(|| {
            let settings: &Settings = env.config.as_ref();
            Some(BlockedGuard {
                children: env
                    .host
                    .services
                    .subagents()
                    .map(|subagents| Arc::clone(&subagents.children))
                    .unwrap_or_else(|| Arc::new(frank_lanes::children::ChildRegistry::new())),
                session: Rc::clone(env.host.services.session()?),
                settings: settings.clone(),
                review_seat: settings.get::<LanesSettings>().review_seat.clone(),
                cwd: env.cwd.to_path_buf(),
                trunk: env.trunk.clone(),
                start_head: env.start_head.clone(),
                can_write: env.can_write,
                can_message: env.offers_hub && env.host.services.msg().is_some(),
                can_review: env.offers_task,
                yield_text: yield_text.clone(),
            })
        })
        .flatten();
    let gate_steps = Some(frank_archive::claim_check::GateLedger {
        steps: frank_settings::gate::steps_file(env.agent_dir),
        lander: env.lander.to_owned(),
        mode: frank_archive::gate_mode::GateMode::for_handoff(env.gate_handoff),
        car_gated: env.car_gated,
    });
    let settings: &Settings = env.config.as_ref();
    let ready_check = settings.get::<TaskSettings>().ready_check.clone();
    let agent_dir_env = env.host.services.agent_dir_env().to_owned();
    let (shell_env, shell_unset) = env.host.services.shell().map_or_else(
        || (Vec::new(), Vec::new()),
        |policy| (policy.env.clone(), policy.unset.clone()),
    );
    Ok(Some(ToolDefinition {
        tool: Box::new(YieldTool::new(
            env.host.services.output().cloned(),
            env.host.services.yield_limits(),
            env.host.services.last_assistant().clone(),
            ProcessGitView::new(
                env.cwd.to_path_buf(),
                env.landed_base.clone(),
                env.trunk.clone(),
                env.claim_repos.clone(),
                gate_steps,
            ),
            env.host.services.result_openers().to_vec(),
            env.host.services.report_check(),
            env.can_write,
            env.trunk.clone(),
            env.start_head.clone(),
            blocked,
            yield_text,
            ready_check,
            agent_dir_env,
            shell_env,
            shell_unset,
        )),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

impl BlockedGuard {
    /// The commit the unit's folder is on. `None` is git's answer that there is none: no repository there, or
    /// no commit in it. A git that did not start, ran past `GIT_DEADLINE` or died on a signal is an error. It
    /// may take the whole `GIT_DEADLINE`, so a `BLOCKED` report reads it once and hands it on.
    async fn read_head(&self) -> Result<Option<String>, String> {
        let cwd = self.cwd.clone();
        tokio::task::spawn_blocking(move || {
            let out = run_bounded(
                std::process::Command::new(GIT)
                    .arg("-C")
                    .arg(&cwd)
                    .args(["rev-parse", "HEAD"]),
                GIT_DEADLINE,
            )?;
            match out.status.code() {
                Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
                Some(_) => Ok(None),
                None => Err(format!("`git -C {} rev-parse HEAD` was ended by a signal", cwd.display())),
            }
        })
        .await
        .unwrap_or_else(|error| Err(format!("the check did not run: {error}")))
    }

    /// Whether `head` is already an ancestor of trunk: such a unit has nothing to review or gate.
    /// A git that cannot answer reads as no, so the yield goes on to the owed cases.
    async fn head_in_trunk(&self, head: &str) -> bool {
        let (cwd, head, trunk) = (self.cwd.clone(), head.to_owned(), self.trunk.clone());
        tokio::task::spawn_blocking(move || contained_in_trunk(&cwd, &head, &trunk))
            .await
            .unwrap_or(false)
    }
}

pub const PROMPT_SNIPPET: &str = "Submit the final result object and end your turn";

/// The `report` type, said only to a seat with no `output` schema: a schema seat's parameters are its own.
const REPORT_TYPE: &str = " `report` is a string.";

/// What `yield` enforces on a code lane's `report`: the openers (`code_shape.rs`), the shared-checkout
/// `READY` with no sha (`blocked.rs`) and the free-text `BLOCKED` reason. Worded on the brief's own
/// lines because the brief is not yet recorded when the tool is built.
const CODE_CONTRACT: &str = " If your brief has the line `deliverable: code`, the first line of `report` \
     opens `READY <full 40-char sha>`, `BLOCKED <reason>`, `ALREADY-FIXED <sha on trunk>` or \
     `ROUTINE <reason>` (no commit needed). In your own worktree, ROUTINE needs a clean tree and HEAD at \
     your start commit or on trunk. If your brief says you edit your parent's checkout directly, do not commit: \
     open with `READY` alone, no sha. In a shared checkout ROUTINE needs only its reason. \
     The BLOCKED reason is free text: there is no reason_class. A BLOCKED that only a \
     person can clear opens `BLOCKED human-decision:`, `BLOCKED credential:` or `BLOCKED destructive-git:`; \
     only those show in the user's Needs you list.";

/// The description sentences about `report`, limited to what the seat accepts: a closed `output` schema
/// with no `report` property rejects the field, so such a seat is told nothing about it.
fn report_contract(schema: Option<&OutputSchema>) -> String {
    match schema {
        None => [REPORT_TYPE, CODE_CONTRACT].concat(),
        Some(schema)
            if schema.declares_property("report")
                || schema.checked.get("additionalProperties") != Some(&Value::Bool(false)) =>
        {
            CODE_CONTRACT.to_owned()
        }
        Some(_) => String::new(),
    }
}

/// The description sentence naming the fields a seat's `output` schema requires, empty when it requires none.
fn required_fields(schema: Option<&OutputSchema>) -> String {
    let names: Vec<&str> = schema
        .and_then(|schema| schema.checked.get("required"))
        .and_then(Value::as_array)
        .map(|required| required.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if names.is_empty() {
        String::new()
    } else {
        format!(" Every result needs these fields: {}.", names.join(", "))
    }
}

/// A seat's `output` schema. Only `parse` builds one, so a value of this type has passed every shape
/// check in `parse`. `checked` is what `check` walks: the authored schema, or its JSON Schema
/// conversion when the authored schema is JSON Type Definition.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputSchema {
    authored: Value,
    checked: Value,
}

impl OutputSchema {
    /// Checks the schema document and converts it to the JSON Schema `check` walks. A keyword that
    /// `check` does not enforce is not checked, and the schema still loads; a keyword with a wrong
    /// shape fails the load.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let checked = match value.as_object() {
            // A yield payload is always an object, so the root's `nullable` wrapper admits nothing the
            // bare form does not. Leaving it off lets the root `type` rule see the form.
            Some(root) if is_jtd_schema(value) => jtd_form(root, "")?,
            _ => value.clone(),
        };
        parse_schema(&checked, "")?;
        Ok(Self {
            authored: value.clone(),
            checked,
        })
    }

    /// The schema as the seat wrote it, shown in the retry message.
    pub fn as_value(&self) -> &Value {
        &self.authored
    }

    /// The first place `payload` breaks the schema, or `Ok(())`.
    pub fn check(&self, payload: &Value) -> Result<(), SchemaIssue> {
        check_node(&self.checked, payload, "")
    }

    /// Whether the root schema names `name` as a property, or one of its `anyOf`, `oneOf` or `allOf`
    /// branches does: by `properties`, or by `required` on an object branch.
    fn declares_property(&self, name: &str) -> bool {
        let Some(root) = self.checked.as_object() else {
            return false;
        };
        is_declared(root, name) || branch_declares(root, name, 3)
    }
}

/// Where a payload broke the schema: a JSON pointer into the payload and the keyword it broke.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaIssue {
    pub path: String,
    pub rule: &'static str,
}

impl SchemaIssue {
    fn new(path: &str, rule: &'static str) -> Self {
        Self {
            path: path.to_owned(),
            rule,
        }
    }
}

impl fmt::Display for SchemaIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            write!(f, "at the payload root ({})", self.rule)
        } else {
            write!(f, "at {} ({})", self.path, self.rule)
        }
    }
}

/// The `yield` retry bounds, built from `task.schemaRetries`, `task.emptyResultRetries`,
/// `task.claimRetries`, `task.resultRetries` and `judge.checkRetries`. The last bounds both the report
/// check and the ready check, each with its own counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YieldLimits {
    pub schema_retries: u32,
    pub empty_result_retries: u32,
    pub claim_retries: u32,
    pub result_retries: u32,
    pub check_retries: u32,
}

/// The report check's judge and the scoring settings it reads: `judge.threshold`,
/// `judge.excerptChars` and `judge.lexicalCoverage`.
#[derive(Clone)]
pub struct ReportCheck {
    pub judge: Arc<CatalogCheck>,
    pub threshold: f32,
    pub excerpt_chars: usize,
    pub lexical_coverage: f32,
    pub max_state_chars: usize,
}

/// The lane's brief: the text of its first user message the run ended. The report check scores a
/// report's acceptance lines against it. `LastAssistantText` holds one and records it in the same
/// subscriber, so every caller of `record_assistant_text` records the brief too.
#[derive(Debug, Clone, Default)]
pub struct BriefText {
    text: Rc<RefCell<Option<String>>>,
}

impl BriefText {
    /// Records `content` as the brief. The first user message is kept, unless it has no
    /// acceptance lines and a later one does: a lane resumed after a restart is sent the restart
    /// note first, and the brief that carries the acceptance lines must win over it.
    pub fn record(&self, content: &frank_types::UserMessageContent) {
        let incoming = match content {
            frank_types::UserMessageContent::Text(text) => text.clone(),
            frank_types::UserMessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    UserContent::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect(),
        };
        let mut text = self.text.borrow_mut();
        let replace = match text.as_deref() {
            None => true,
            Some(stored) => {
                parse_acceptance(stored).is_empty() && !parse_acceptance(&incoming).is_empty()
            }
        };
        if replace {
            *text = Some(incoming);
        }
    }

    /// The recorded brief, when the run ended a user message.
    pub fn read(&self) -> Option<String> {
        self.text.borrow().clone()
    }
}

/// What the run's model has written, recorded as its assistant messages end. Two readers use it.
/// A model that writes its report as its reply and then submits a bare `yield` has still produced a
/// result, so the tool reads that report from here instead of refusing it. Old Frank resolves the
/// same case from the transcript (`frank_agent::yield_install`, "the terminal's last-turn fallback")
/// and the reference implementation from `resolveYieldReportText` (`packages/coding-agent/src/tools/yield.ts`). The claim check
/// reads the tool-call count: a landing claim backed by zero calls is refused before git runs. Old
/// Frank classified each call by a mutating flag; v2's tool-call record carries no flag, so every
/// observed call counts as mutating.
#[derive(Debug, Clone, Default)]
pub struct LastAssistantText {
    text: Rc<RefCell<Option<String>>>,
    tool_calls: Rc<Cell<u32>>,
    written: Rc<RefCell<WrittenPaths>>,
    brief: BriefText,
}

impl LastAssistantText {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lane's brief, recorded from the run's first user message.
    pub fn brief(&self) -> BriefText {
        self.brief.clone()
    }

    /// Records one assistant message: its text, or none when it wrote none, the rule the lane's own report
    /// capture uses (every text part, in order), the count of its tool-call parts, and the path each
    /// `write`, `edit` or `ast_rewrite` call named. That path is held until its result (`finish_tool`),
    /// so the claim check can find the repos the run wrote to.
    pub fn record(&self, content: &[frank_types::AssistantContent]) {
        let text: String = content
            .iter()
            .filter_map(|content| match content {
                frank_types::AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        *self.text.borrow_mut() = (!text.is_empty()).then_some(text);
        let calls = content
            .iter()
            .filter(|part| matches!(part, frank_types::AssistantContent::ToolCall(_)))
            .count() as u32;
        self.tool_calls.set(self.tool_calls.get() + calls);
        for part in content {
            if let frank_types::AssistantContent::ToolCall(call) = part {
                self.written
                    .borrow_mut()
                    .started(&call.id, &call.name, &call.arguments);
            }
        }
    }

    /// Settles the paths held for a call by its result: they count only when the call ran
    /// (`duration_ms` is Some) and its result is not an error.
    pub fn finish_tool(
        &self,
        tool_call_id: &str,
        duration_ms: Option<u64>,
        is_error: bool,
        details: Option<&Value>,
    ) {
        self.written
            .borrow_mut()
            .finished(tool_call_id, duration_ms, is_error, details);
    }

    /// The text of the latest assistant message, `None` when that message wrote none. A bare `yield` reads
    /// it as its result, so prose an earlier message wrote is never taken as the result.
    pub fn read(&self) -> Option<String> {
        self.text.borrow().clone()
    }

    /// The tool calls the run has made so far.
    pub fn read_tool_calls(&self) -> u32 {
        self.tool_calls.get()
    }

    /// The paths of the calls that succeeded, from the run's write, edit and ast_rewrite calls.
    pub fn read_written_paths(&self) -> Vec<String> {
        self.written.borrow().paths()
    }
}

/// Records every assistant message `agent` ends into `last`, so the tool can read what the child
/// already wrote, and the first user message it ends as the lane's brief. The loop emits `MessageEnd`
/// after the reply joins the transcript and before that reply's tool calls run, so a bare `yield` in
/// the same message already sees its own report.
pub fn record_assistant_text(agent: &frank_agent::agent::Agent, last: &LastAssistantText) {
    let last = last.clone();
    agent.subscribe(move |event| match event {
        frank_types::AgentEvent::MessageEnd {
            message: frank_types::Message::Assistant(message),
        } => last.record(&message.content),
        frank_types::AgentEvent::MessageEnd {
            message: frank_types::Message::User(message),
        } => last.brief.record(&message.content),
        frank_types::AgentEvent::ToolExecutionEnd {
            tool_call_id,
            duration_ms,
            result,
            ..
        } => last.finish_tool(
            tool_call_id,
            *duration_ms,
            result.is_error,
            result.details.as_ref(),
        ),
        _ => {}
    });
}

/// Seeds the brief from the messages already loaded into `agent`. A lane resumed after a restart
/// has its history loaded by `replace_messages`, which emits no `MessageEnd`, so the subscriber
/// never sees the original brief and the restart note sent next has no acceptance lines. Recording
/// each loaded user message lets the one with the acceptance lines win.
/// Records `text` as the brief. The journal's original brief is passed this way, because a
/// compaction drops it from the loaded window while the journal still holds it.
pub fn seed_brief_text(last: &LastAssistantText, text: &str) {
    last.brief
        .record(&frank_types::UserMessageContent::Text(text.to_owned()));
}

pub fn seed_brief(agent: &frank_agent::agent::Agent, last: &LastAssistantText) {
    agent.with_messages(|messages| {
        for message in messages {
            if let frank_types::Message::User(message) = message {
                last.brief.record(&message.content);
            }
        }
    });
}

pub struct YieldTool {
    definition: Tool,
    /// What the model is offered: `definition`, with `report` required when the seat has no
    /// `output` schema. A call is validated against `definition`, which keeps `report` optional so
    /// an empty one still reaches `prepare_empty` and its retry budget.
    offered_definition: Tool,
    output: Option<OutputSchema>,
    limits: YieldLimits,
    /// What the child has written and how many tool calls it has made, for an empty payload to
    /// resolve to and for the claim check's counts.
    last_text: LastAssistantText,
    /// The git view the claim check reads: the run's repo, the land line's tip at run start
    ///, the claim repos, and the gate ledger a writer lane's READY claim
    /// must have a passing run in, at any depth >= 1.
    view: ProcessGitView,
    /// Consecutive payloads that broke the schema. An accepted payload resets it.
    schema_failures: Cell<u32>,
    /// Consecutive empty payloads. An accepted payload resets it.
    empty_failures: Cell<u32>,
    /// Consecutive yields whose `READY <sha>` claim failed the check. An accepted payload resets it.
    claim_failures: Cell<u32>,
    /// Consecutive yields refused with `NoGateRun`. Counted apart from `claim_failures`.
    gate_run_failures: Cell<u32>,
    /// Consecutive results that opened with no required opener. An accepted payload resets it. A
    /// refusal after `limits.result_retries` ends the child. Separate from the stop-without-yield
    /// nudge, which the daemon grants on a stop, not on a yield.
    result_failures: Cell<u32>,
    /// Consecutive payloads whose report left an acceptance line of the brief unproven. An accepted
    /// payload resets it. Past `limits.check_retries` the payload is accepted.
    evidence_failures: Cell<u32>,
    /// `task.readyCheck`, the command an accepted `READY <sha>` claim runs. Blank turns it off.
    ready_check: String,
    /// The agent-directory env name the ready check's shell does not inherit.
    agent_dir_env: String,
    /// The lane's shell policy env, which the ready check's shell runs with.
    shell_env: Vec<(String, String)>,
    /// The lane's shell policy unset names, which the ready check's shell does not inherit.
    shell_unset: Vec<String>,
    /// Consecutive yields the ready check refused. An accepted payload resets it. Past
    /// `limits.check_retries` the payload is accepted.
    ready_failures: Cell<u32>,
    /// The lane's brief, read from `last_text`, whose acceptance lines the report check scores.
    brief: BriefText,
    /// The report check, `None` when `judge.checkModel` is empty or its catalog row cannot open.
    report_check: Option<ReportCheck>,
    /// The result openers the seat declares, from `task.resultOpeners`. Empty means any report is
    /// accepted.
    openers: Vec<String>,
    /// Whether the run may commit (`ToolEnv::can_write`). A run that cannot commit yields its `READY <sha>`
    /// as a report, not a landing claim.
    can_write: bool,
    /// The terminal message once a refusal ended this child. Every later `yield` is refused with it,
    /// since a terminal refusal beside another call in the same turn does not end the turn.
    aborted: RefCell<Option<String>>,
    /// What a `BLOCKED` yield is checked against; `None` for a seat that cannot start children or message.
    blocked: Option<BlockedGuard>,
    trunk: String,
    /// The commit the lane's worktree started at, `None` for a shared checkout. A ROUTINE yield whose HEAD
    /// is this commit made no commit of its own.
    start_head: Option<String>,
}

impl YieldTool {
    /// `output` is the running child's seat schema; `None` for a seat with no `output`.
    /// `last_text` is the run's prose and tool-call count, recorded as its assistant messages end.
    /// `view` is the git view the claim check reads; its fields say what each carries (#402, #420,
    /// #428). `openers` are the result openers the seat declares, from
    /// `task.resultOpeners`; empty means every report passes the gate. `report_check` is the judge that
    /// scores the report's acceptance lines, `None` when the check is off. `can_write` is whether the run
    /// may commit, which decides whether a `READY <sha>` is checked as a landing claim at all.
    pub fn new(
        output: Option<OutputSchema>,
        limits: YieldLimits,
        last_text: LastAssistantText,
        view: ProcessGitView,
        openers: Vec<String>,
        report_check: Option<ReportCheck>,
        can_write: bool,
        trunk: String,
        start_head: Option<String>,
        blocked: Option<BlockedGuard>,
        yield_text: YieldText,
        ready_check: String,
        agent_dir_env: String,
        shell_env: Vec<(String, String)>,
        shell_unset: Vec<String>,
    ) -> Self {
        // A seat's schema is what the child must fill, so it is advertised as the parameters. A seat
        // with no schema advertises a free object with one optional `report` string, because the report
        // string check runs on every seat, so the model must see its type. The providers' schema contract
        // requires `properties`, and there is no `minProperties`
        // because that has the harness's own validator refuse `{}` before `prepare` can count it, so
        // the empty-payload budget and its message never run and a weak caller can repeat the same
        // refused call without end. A gated seat advertises the `report` string the opener gate
        // reads, so the child sees where the required opener line goes.
        let parameters = match (&output, openers.is_empty()) {
            (Some(schema), _) => schema.checked.clone(),
            (None, true) => json!({
                "type": "object",
                "description": "The result object the parent receives.",
                "properties": {
                    "report": {
                        "type": "string",
                        "description": "The result text. A string, not an object or array."
                    }
                },
                "additionalProperties": true
            }),
            (None, false) => json!({
                "type": "object",
                "description": format!(
                    "The result object the parent receives. Pass the report text under `report`; \
                     its first line must open with one of {}.",
                    openers.join(", ")
                ),
                "properties": {
                    "report": {
                        "type": "string",
                        "description": format!(
                            "The result text. Its first line must open with one of {}.",
                            openers.join(", ")
                        )
                    }
                },
                "additionalProperties": true
            }),
        };
        // A seat with no `output` schema has `report` required on the wire, beside the injected
        // `intent`, so an intent-only call is not schema-complete and a model can see what its
        // result needs. The held definition keeps `report` optional so `{}` reaches
        // `prepare_empty` and spends the empty-result retry budget.
        let mut offered_parameters = parameters.clone();
        if output.is_none()
            && let Some(schema) = offered_parameters.as_object_mut()
        {
            schema.insert("required".to_owned(), json!(["report"]));
        }
        let brief = last_text.brief();
        let description = fill(
            &yield_text.description,
            &[("userOnlyChoices", yield_text.user_only_choices.as_str())],
        ) + &report_contract(output.as_ref())
            + &required_fields(output.as_ref());
        let name = NAME.as_str().to_owned();
        Self {
            definition: Tool {
                name: name.clone(),
                description: description.clone(),
                parameters,
            },
            offered_definition: Tool {
                name,
                description,
                parameters: offered_parameters,
            },
            output,
            limits,
            last_text,
            view,
            openers,
            schema_failures: Cell::new(0),
            empty_failures: Cell::new(0),
            claim_failures: Cell::new(0),
            gate_run_failures: Cell::new(0),
            result_failures: Cell::new(0),
            evidence_failures: Cell::new(0),
            ready_check,
            agent_dir_env,
            shell_env,
            shell_unset,
            ready_failures: Cell::new(0),
            brief,
            report_check,
            can_write,
            aborted: RefCell::new(None),
            trunk,
            start_head,
            blocked,
        }
    }

    /// The report check. `Some` is the refusal to return: the payload's report leaves an acceptance
    /// line of the brief unproven, and `limits.check_retries` refusals have not yet been spent. `None`
    /// lets the payload on to `prepare`: no check, no brief acceptance line, no report, a report that
    /// passes every line, or the budget spent. A line the judge could not score is refused like a
    /// failing line, and named in the refusal.
    async fn evidence_refusal(&self, args: &JsonObject) -> Option<AgentToolResult> {
        if self.aborted.borrow().is_some() {
            return None;
        }
        let check = self.report_check.clone()?;
        let brief = self.brief.read()?;
        if parse_acceptance(&brief).is_empty() {
            return None;
        }
        let code_lane = code_shape::brief_is_code_lane(&brief);
        let payload = unwrap_envelope(args, self.output.as_ref(), code_lane);
        // Score only the prose `prepare` submits. A string `report` is that prose. A bare `yield`
        // on a seat with no output schema submits the child's last reply, so score that. Anything
        // else submits an object or is refused by `prepare`, and is not a report to score.
        let report_field = resolved_report(&payload);
        let bare = payload.as_object().is_some_and(Map::is_empty)
            || payload
                .get("report")
                .and_then(Value::as_str)
                .is_some_and(is_empty_prose)
            || report_field.as_deref().is_some_and(is_empty_prose);
        let report = if let Some(text) = report_field.filter(|text| !is_empty_prose(text)) {
            text
        } else if bare && self.output.is_none() {
            self.last_text.read()?
        } else {
            return None;
        };
        evidence_refusal(&check, self.limits, &self.evidence_failures, &brief, &report)
            .await
            .map(|message| error_result(message, false))
    }

    /// The part of a `yield` call before the git verdict: everything the claim verdict does not
    /// need, plus a code lane's ancestor check on its blocking thread. `Ok` carries what to
    /// return, a finished result or a `READY <sha>` claim whose verdict the caller awaits; `Err`
    /// is the tool result to return instead of an acceptance.
    async fn prepare(&self, args: &JsonObject) -> Result<Prepared, AgentToolResult> {
        let aborted = self.aborted.borrow().clone();
        if let Some(text) = aborted {
            return Err(error_result(text, true));
        }
        let code_lane = self.brief.read().is_some_and(|brief| code_shape::brief_is_code_lane(&brief));
        let payload = unwrap_envelope(args, self.output.as_ref(), code_lane);
        if payload.as_object().is_some_and(Map::is_empty) {
            return self.prepare_empty().await;
        }
        // `report` is the parent's result text. A model that sends the UTF-8 bytes of that
        // text as a JSON array would otherwise land the array in the parent's `<data>`, so a
        // non-string is refused here, before the seat schema, the way other tools refuse a
        // field of the wrong JSON type.
        if let Some(issue) = report_type(args) {
            return Err(error_result(issue, false));
        }
        if let Some(Err((schema, issue))) = self
            .output
            .as_ref()
            .map(|schema| schema.check(&payload).map_err(|issue| (schema, issue)))
        {
            return Err(self.schema_mismatch(schema, &issue));
        }
        // An empty report is an empty result, the donor's empty-stop: the parent never receives
        // a payload whose report is blank prose. A payload with no `report` key is not empty, so
        // only a present, blank one routes here. The openers gate runs after it, so a blank
        // report spends the empty budget, not the opener one.
        if payload
            .get("report")
            .and_then(Value::as_str)
            .is_some_and(is_empty_prose)
        {
            return self.prepare_empty().await;
        }
        if !self.openers.is_empty()
            && let Err(result) = self.gate(resolved_report(&payload).as_deref(), false)
        {
            return Err(result);
        }
        self.prepare_data(json!({ "data": payload }), "Result submitted.").await
    }

    /// The openers gate. `report` is the whole gated text: the payload's `report` string, or, when
    /// `bare`, the child's last reply, of which only the first line is parsed. `Ok` means it opens a
    /// required opener; `Err` is the tool result to return instead of an acceptance: a refusal that
    /// names the openers and where the line goes and keeps the turn running, or, once the
    /// `task.resultRetries` budget is spent, the terminal refusal that carries the report, ends the
    /// child and settles its lane `failed`.
    fn gate(&self, report: Option<&str>, bare: bool) -> Result<(), AgentToolResult> {
        // A code lane's brief adds `ALREADY-FIXED` to the openers here, so its code check can rule on
        // the sha; a non-code lane keeps the configured list.
        let brief = self.brief.read().unwrap_or_default();
        let code_lane = code_shape::brief_is_code_lane(&brief);
        let openers = code_shape::report_openers(&brief, &self.openers);
        // The parse splits on all whitespace, so a bare reply is cut to its first line: a leading blank
        // line stays refused.
        let judged = report.and_then(|text| if bare { text.lines().next() } else { Some(text) });
        let parsed = judged.and_then(parse_ready_line);
        if parsed
            .as_ref()
            .is_some_and(|(word, _)| openers.iter().any(|open| code_shape::opener_matches(word, open, code_lane)))
        {
            return Ok(());
        }
        let failures = bump(&self.result_failures);
        let list = openers.join(", ");
        if failures > self.limits.result_retries {
            let report = report.unwrap_or_default();
            let line = report.lines().next().unwrap_or_default();
            let mut result = self.abort(format!(
                "yield stopped this child: required openers {list}; {failures} result(s) \
                 in a row opened with none (last first line: {line:?}). The parent gets a \
                 failure, not that object.\nThe report the refused yield carried:\n{report}"
            ));
            mark_refused_word(&mut result, judged);
            return Err(result);
        }
        let where_line = if bare {
            "your last reply's first line".to_owned()
        } else {
            format!(
                "the first line of the result's `report` string, for example \
                 {{\"report\": \"{} ...\"}}",
                openers.first().map_or("READY", String::as_str)
            )
        };
        let mut result = error_result(
            format!(
                "yield rejected the result: {where_line} must open with one of {list}. \
                 The turn continues: call yield again with the corrected result."
            ),
            false,
        );
        mark_refused_word(&mut result, judged);
        Err(result)
    }

    /// The empty-payload path. A bare call after the child wrote its report is that report, not a
    /// mistake: the model has said what it had to say and used `yield` to end the turn. A seat with
    /// an `output` schema is the exception, because prose cannot satisfy a schema; old Frank
    /// refuses the last-turn fallback there too, and the reference implementation's prompt says the same. The fallback
    /// report is prepared like a `report` payload: a gated seat gates its first line, and a
    /// `READY <sha>` prose is claim-checked the same way.
    async fn prepare_empty(&self) -> Result<Prepared, AgentToolResult> {
        if self.output.is_none()
            && let Some(text) = self.last_text.read()
        {
            if !self.openers.is_empty() {
                // A JSON-text report gates on the first line of its own `report`; other text on its raw first line.
                let code_lane = self.brief.read().is_some_and(|brief| code_shape::brief_is_code_lane(&brief));
                let gated = json_report(&text, code_lane).and_then(|object| {
                    object
                        .get("report")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
                if let Err(result) = self.gate(Some(gated.as_deref().unwrap_or(&text)), true) {
                    return Err(result);
                }
            }
            return self
                .prepare_data(json!({ "data": text }), "Result submitted: your last reply is the result.")
                .await;
        }
        let failures = bump(&self.empty_failures);
        let limit = self.limits.empty_result_retries;
        if failures > limit {
            return Err(self.abort(format!(
                "yield stopped this child: {failures} empty payload(s) in a row. The parent \
                 gets a failure, not an empty object."
            )));
        }
        let field = if self.output.is_none() {
            " For a free seat the result text goes under `report`."
        } else {
            ""
        };
        Err(error_result(
            format!(
                "yield got an empty object. Submit the result object itself, with the values the \
                 parent needs.{field} {} empty retry attempt(s) remain.",
                limit - failures
            ),
            false,
        ))
    }

    /// The acceptance for a result whose `data` is decided. A first line of `READY <sha>` from a run
    /// that may commit is a landing claim, read with the grammar the lander uses
    /// (`claim_check::landing_claim`), and defers to the git verdict. Every other first line makes no
    /// claim on the repo and is accepted now: a `BLOCKED` or `ROUTINE` yield, a `READY` that names no
    /// commit (the opener a checkout lane's brief gives it), a `READY <sha>` from a run that cannot
    /// commit, and any research report settle without inventing a sha; `code_shape.rs` gates a code lane.
    async fn prepare_data(
        &self,
        data: Value,
        content: &'static str,
    ) -> Result<Prepared, AgentToolResult> {
        // The report the payload carries, read through its `data` envelope by `resolved_report`. A bare
        // last-reply yield carries its text as a string, and a JSON-text report inside it is the report it carries.
        let code_lane = self.brief.read().is_some_and(|brief| code_shape::brief_is_code_lane(&brief));
        let report = match data.get("data") {
            Some(payload) if payload.is_object() => resolved_report(payload),
            Some(Value::String(text)) => Some(
                json_report(text, code_lane)
                    .and_then(|object| {
                        object
                            .get("report")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| text.clone()),
            ),
            _ => None,
        };
        // A run that cannot commit makes no landing claim, so the sha its report names is no claim for the
        // git check to refuse: its yield is a report, like a `BLOCKED` or `ROUTINE` one.
        let claimed = report
            .as_deref()
            .and_then(|text| landing_claim(text, self.can_write));
        // A run that may commit opening with READY but no sha makes no landing claim, yet it claims
        // readiness: refuse it retryably, as stopped text is refused, so the turn continues until it
        // yields READY <sha> or a BLOCKED/ROUTINE report. A run that cannot commit keeps READY-alone
        // as an intended report (`ready_without_sha` in `blocked.rs`). A shared-checkout writer,
        // whose brief forbids it a branch and tells it to open with READY alone, keeps that report
        // too; a worktree writer's READY-alone is still refused (an earlier issue).
        if self.can_write
            && !brief_is_shared_checkout(self.brief.read().as_deref())
            && let Some(Err(refusal)) = ready_without_sha(report.as_deref(), &claimed, &self.claim_failures, self.limits.claim_retries, |text| {
                self.abort(text)
            })
        {
            return Err(refusal);
        }
        let blocked = claimed.is_none() && report.as_deref().is_some_and(report_is_blocked);
        // The code lane's rule, run before a no-claim report is accepted: the git checks of an `ALREADY-FIXED`
        // or `ROUTINE` report run inside a blocking task, as `execute` runs every git call.
        let brief = self.brief.read();
        let report_text = report.as_deref().unwrap_or_default();
        let code_refusal = code_lane_refusal(
            brief.as_deref(),
            report_text,
            &self.view.cwd,
            &self.trunk,
            self.start_head.as_deref(),
        )
        .await
        .map(|why| {
            let mut result = error_result(why, false);
            if code_shape::opens_no_code_opener(report_text) {
                mark_refused_word(&mut result, report_text.lines().next());
            }
            result
        });
        // The report a claim came from. A terminal refusal of that claim ends the child, and the parent
        // gets only that failure, so the text it carries is the only place the report still reaches it.
        let refused = report.filter(|_| claimed.is_some()).unwrap_or_default();
        let accepted = AgentToolResult {
            content: vec![UserContent::Text(TextContent {
                text: content.to_owned(),
            })],
            details: Some(data),
            is_error: false,
            terminate: true,
        };
        if blocked {
            return Ok(Prepared::Blocked(accepted));
        }
        match claimed {
            Some(sha) => Ok(Prepared::Landing {
                sha,
                counts: CallCounts {
                    mutating: self.last_text.read_tool_calls(),
                    ..CallCounts::default()
                },
                accepted,
                report: refused,
            }),
            None => {
                if let Some(result) = code_refusal {
                    return Err(result);
                }
                self.reset_failures();
                Ok(Prepared::Now(accepted))
            }
        }
    }

    /// The git verdict's bookkeeping: an accepted claim emits the prepared acceptance; a refused
    /// one goes back as a tool error naming the verdict, and once the `task.claimRetries` budget
    /// is spent the terminal refusal ends the child, whose lane settles `failed` with the verdict
    /// and the report it refused on the lines after the verdict.
    fn settle_landing(
        &self,
        accepted: AgentToolResult,
        verdict: ClaimVerdict,
        report: &str,
        gate_text: Option<String>,
    ) -> AgentToolResult {
        if matches!(verdict, ClaimVerdict::Accept) {
            self.reset_failures();
            return self.with_gate_note(accepted);
        }
        let (counter, limit) = match gate_text {
            Some(_) => (&self.gate_run_failures, NO_GATE_RUN_RETRIES),
            None => (&self.claim_failures, self.limits.claim_retries),
        };
        if bump(counter) > limit {
            return self.abort(format!(
                "yield stopped this child: {verdict}\nThe report the refused yield carried:\n{report}"
            ));
        }
        if let Some(text) = gate_text {
            return error_result(text, false);
        }
        if matches!(
            verdict,
            ClaimVerdict::Refuse {
                reason: RefuseReason::AlreadyLanded,
                ..
            }
        ) {
            return error_result(
                format!(
                    "yield rejected the result: {verdict} That commit was on the trunk before this \
                     run, so it is not this lane's work. A job that needed no commit opens with \
                     `ROUTINE <what was done and why there is no commit>`; do not make an empty \
                     commit. The turn continues."
                ),
                false,
            );
        }
        error_result(
            format!(
                "yield rejected the result: {verdict} The turn continues: commit the work and call \
                 yield again with a real READY <sha>."
            ),
            false,
        )
    }

    /// The verdict on a `BLOCKED` yield, in order: a leaf seat with no guard is accepted; a running child
    /// refuses unconditionally, naming the children; a head already in trunk is accepted (it owes no
    /// review or gate, and the running check has already run, so it cannot mask a child); then a head git
    /// could not read, or else the owed cases (trunk unread for the review check, failing review with
    /// rounds left, gate-green unreviewed head, no hub message) refuse,
    /// and a case refused `BLOCKED_REFUSALS` times lets the next through.
    async fn settle_blocked(&self, mut accepted: AgentToolResult) -> AgentToolResult {
        // A leaf seat owes no waits, messages or reviews: it is accepted here.
        let Some(guard) = &self.blocked else {
            self.reset_failures();
            return accepted;
        };
        if guard.children.running_count() > 0 {
            return refusal(guard.running_children_text(), CASE_RUNNING);
        }
        let head = guard.read_head().await;
        // A head already in trunk owes no review or gate, so it is accepted here, not refused as "nothing owed".
        if let Ok(Some(head)) = &head
            && guard.head_in_trunk(head).await
        {
            return accepted;
        }
        let past = match since_accepted(&guard.session.borrow()) {
            Ok(past) => past,
            Err(error) => {
                append_report_line(
                    &mut accepted,
                    &format!(
                        "yield: BLOCKED accepted unchecked: the journal could not be read ({error:#})"
                    ),
                );
                return accepted;
            }
        };
        let brief = self.brief.read().unwrap_or_default();
        let owed = match head {
            Ok(head) => guard.owed(&brief, past.sent_hub, head).await,
            Err(why) => Some(git_unread(&why)),
        };
        let Some((case, text)) = owed else {
            return accepted;
        };
        let n = past.refused.iter().filter(|c| c.as_str() == case).count();
        if n >= BLOCKED_REFUSALS {
            append_report_line(
                &mut accepted,
                &format!("yield: BLOCKED accepted over {case} after {n} refusals"),
            );
            mark_blocked_cap(&mut accepted, case);
            self.reset_failures();
            return accepted;
        }
        refusal(text, case)
    }

    /// Runs `task.readyCheck` for a claim the git check accepted. `Some` is the refusal to return;
    /// `None` lets the claim be accepted, with a note on `accepted` when the check did not pass or passed with `FLAG ` lines.
    async fn ready_refusal(&self, accepted: &mut AgentToolResult) -> Option<AgentToolResult> {
        let mut command = self.ready_check.clone();
        // Exported in the command itself, so a refusal shows the line that reproduces it.
        if !command.is_empty()
            && let Some(start) = self
                .start_head
                .as_deref()
                .filter(|sha| !sha.is_empty() && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            command = format!("export FRANK_START_HEAD={start}; {command}");
        }
        match ready_check::run(
            &command,
            &self.view.cwd,
            ready_check::TIME_LIMIT,
            &self.shell_env,
            &self.shell_unset,
            &self.agent_dir_env,
        )
        .await
        {
            ready_check::Outcome::Passed(None) => {}
            ready_check::Outcome::Passed(Some(flags)) => ready_check::append_ready_note(accepted, 0, &flags),
            ready_check::Outcome::Failed(output) => {
                let failures = bump(&self.ready_failures);
                if failures <= self.limits.check_retries {
                    return Some(error_result(
                        format!(
                            "yield rejected the result: the ready check (task.readyCheck: {command}) \
                             failed:\n{output}\nThe turn continues: fix it, commit, and call yield \
                             again with the new READY <sha>."
                        ),
                        false,
                    ));
                }
                let refused = failures - 1;
                ready_check::append_ready_note(
                    accepted,
                    refused,
                    &format!("yield: READY accepted over a failing ready check after {refused} refusal(s):\n{output}"),
                );
            }
            ready_check::Outcome::NotRun(reason) => {
                append_report_line(accepted, &format!("yield: the ready check did not run: {reason}"));
            }
        }
        None
    }

    /// An accepted result says so when no landing script let the gate check its sha.
    fn with_gate_note(&self, mut accepted: AgentToolResult) -> AgentToolResult {
        if self.view.gate_unset() {
            accepted.content.push(UserContent::Text(TextContent {
                text: frank_archive::claim_check::UNGATED_NOTE.to_owned(),
            }));
        }
        accepted
    }

    /// An accepted result ends every run of consecutive failures.
    fn reset_failures(&self) {
        self.schema_failures.set(0);
        self.empty_failures.set(0);
        self.claim_failures.set(0);
        self.gate_run_failures.set(0);
        self.result_failures.set(0);
        self.evidence_failures.set(0);
        self.ready_failures.set(0);
    }

    fn schema_mismatch(&self, schema: &OutputSchema, issue: &SchemaIssue) -> AgentToolResult {
        let failures = bump(&self.schema_failures);
        let limit = self.limits.schema_retries;
        let schema_json = schema.as_value();
        if failures > limit {
            return self.abort(format!(
                "yield stopped this child: {failures} payload(s) in a row did not match the \
                 seat's output schema (last {issue}). The parent gets a failure, not that \
                 object. Schema: {schema_json}"
            ));
        }
        error_result(
            format!(
                "yield payload does not match this seat's output schema {issue}. Call yield again \
                 with the corrected shape. {} retry attempt(s) remain. Schema: {schema_json}",
                limit - failures
            ),
            false,
        )
    }

    /// Ends this child for good. The message is kept, so a later `yield` in the same turn gets the
    /// same refusal whatever its payload.
    fn abort(&self, text: String) -> AgentToolResult {
        *self.aborted.borrow_mut() = Some(text.clone());
        error_result(text, true)
    }
}

/// What one `yield` call prepared: a finished result, or a `READY <sha>` claim the git verdict
/// still has to decide.
enum Prepared {
    Now(AgentToolResult),
    /// A `BLOCKED` report: `settle_blocked` decides whether it is handed back.
    Blocked(AgentToolResult),
    Landing {
        sha: String,
        counts: CallCounts,
        /// The result the acceptance carries when the verdict accepts.
        accepted: AgentToolResult,
        /// The report the claim came from, handed back in the text of a terminal refusal.
        report: String,
    },
}

/// The claim check's named ref: the lane's own branch tip in the run's cwd, the branch the
/// landing flow lands. `DEFAULT_NAMED_REF` (`origin/master`) stays the lifted donor's fallback
/// for an empty named ref.
pub const LANE_TIP_REF: &str = "HEAD";

/// A seat that declares an `output` schema never takes a bare text, because prose cannot satisfy a schema.
pub fn text_fallback_allowed(output: Option<&OutputSchema>) -> bool {
    output.is_none()
}

/// The refusal text for a first line that opens none of `openers`, or `None` when its word is one of them.
/// `bare` says the line is the lane's last reply instead of a payload's `report`. When `stopped`, the lane
/// ended on its text with no `yield` call to correct, so a `READY` line must also name the commit it lands.
/// `code_lane` says the lane's brief is a code lane, which matches `ALREADY-FIXED` in any letter case.
pub fn opener_refusal(
    report: Option<&str>,
    openers: &[String],
    bare: bool,
    stopped: bool,
    code_lane: bool,
) -> Option<String> {
    let parsed = report.and_then(parse_ready_line);
    match parsed {
        Some((word, _)) if openers.iter().any(|open| code_shape::opener_matches(&word, open, code_lane)) => {
            let line = report.and_then(|text| text.trim_start().lines().next())?;
            (stopped && word.eq_ignore_ascii_case("ready") && landing_sha(line).is_none()).then(|| {
                "the first line names READY but no commit: a lane that stopped on its text must open \
                 `READY <sha>` or another opener"
                    .to_owned()
            })
        }
        _ => {
            let list = openers.join(", ");
            let where_line = if bare {
                "your last reply's first line".to_owned()
            } else {
                format!(
                    "the first line of the result's `report` string, for example \
                     {{\"report\": \"{} ...\"}}",
                    openers.first().map_or("READY", String::as_str)
                )
            };
            Some(format!(
                "yield rejected the result: {where_line} must open with one of {list}. \
                 The turn continues: call yield again with the corrected result."
            ))
        }
    }
}

/// The refusal the report check gives `report` against the brief's acceptance lines, or `None` when it
/// passes or `limits.check_retries` refusals are spent. `failures` counts the run of refusals; a line the
/// judge could not score is refused like a failing line. Shared by `yield` and a lane's stopped text.
pub async fn evidence_refusal(
    check: &ReportCheck,
    limits: YieldLimits,
    failures: &Cell<u32>,
    brief: &str,
    report: &str,
) -> Option<String> {
    let (check, brief, report) = (check.clone(), brief.to_owned(), report.to_owned());
    let judged = tokio::task::spawn_blocking(move || -> Vec<String> {
        let report = if check.max_state_chars > 0 {
            cut_from_front(&report, check.max_state_chars).0.to_owned()
        } else {
            report
        };
        let (verdicts, unjudged) = score_lines(
            &*check.judge,
            &parse_acceptance(&brief),
            &report,
            check.excerpt_chars,
            check.lexical_coverage,
        );
        verdicts
            .into_iter()
            .filter(|verdict| !verdict.pass(check.threshold))
            .map(|verdict| verdict.line)
            .chain(unjudged.into_iter().map(|unjudged| unjudged.line))
            .collect()
    })
    .await;
    let failing = match judged {
        Ok(failing) => failing,
        Err(error) => {
            if bump(failures) > limits.check_retries {
                return None;
            }
            return Some(format!(
                "yield rejected the result: the report check failed: {error:#}. The turn \
                 continues: call yield again."
            ));
        }
    };
    // No line refused: the report passes. Either way the run of refusals is broken, so the
    // refusal counter resets.
    if failing.is_empty() {
        failures.set(0);
        return None;
    }
    if bump(failures) > limits.check_retries {
        return None;
    }
    Some(format!(
        "yield rejected the result: acceptance line(s) with no quoted command and output: {}. \
         The turn continues: quote the command and its output for each line, then call yield \
         again.",
        failing.join("; ")
    ))
}

/// The refusal text for `text` when it is a `BLOCKED` report that still owes work, else `None`. A
/// stopped lane cannot retry, so the text `settle_blocked` would refuse it with refuses the stopped
/// text too. A journal that cannot be read is not held against the text.
pub async fn blocked_refusal(guard: &BlockedGuard, text: &str, brief: &str) -> Option<String> {
    if !report_is_blocked(text) {
        return None;
    }
    let past = since_accepted(&guard.session.borrow()).ok()?;
    // Only the review case needs the head here, so a lane that owes no review asks git nothing.
    let head = if guard.can_review && !frank_loader::brief::says_no_review(brief) {
        guard.read_head().await
    } else {
        Ok(None)
    };
    let (case, refusal_text) = match head {
        Ok(head) => guard.owed(brief, past.sent_hub, head).await?,
        Err(why) => git_unread(&why),
    };
    let n = past.refused.iter().filter(|c| c.as_str() == case).count();
    (n < BLOCKED_REFUSALS).then_some(refusal_text)
}

/// `report`, when present, is a string. Anything else is a tool error that names the
/// expected type, so the model retries with text instead of a byte array reaching the parent.
fn report_type(args: &JsonObject) -> Option<String> {
    let value = args.get("report")?;
    if value.is_string() {
        return None;
    }
    Some(format!(
        "yield `report` must be a string, not {}. Pass the report text, for example \
         {{\"report\": \"READY x\"}}.",
        json_type(value)
    ))
}

/// Children of the reference implementation submit `{"data": {...}}`, with an optional `type` (absent, null or `code`) and an empty `error` beside it.
/// Frank takes the `data` object as the payload, or the object its JSON text carries when that text is a
/// lane report, unless the seat's schema declares a `data` property (at its root or in an `anyOf`, `oneOf`
/// or `allOf` branch): then the arguments are the payload as they are, unless only the `data` object satisfies the schema.
fn unwrap_envelope(args: &JsonObject, output: Option<&OutputSchema>, code_lane: bool) -> Value {
    let whole = Value::Object(args.clone());
    let inner = match args.get("data") {
        Some(Value::Object(inner)) => inner.clone(),
        Some(Value::String(text)) => match json_report(text, code_lane) {
            Some(object) => object,
            None => return whole,
        },
        _ => return whole,
    };
    let envelope_keys = args
        .keys()
        .all(|key| matches!(key.as_str(), "data" | "type" | "error"));
    let type_ok = args
        .get("type")
        .is_none_or(|kind| kind.is_null() || kind.as_str() == Some("code"));
    let error_clear = args
        .get("error")
        .is_none_or(|error| error.is_null() || error.as_str() == Some(""));
    if !(envelope_keys && type_ok && error_clear) {
        return whole;
    }
    let inner = Value::Object(inner);
    match output {
        Some(schema) if schema.declares_property("data") => {
            if schema.check(&whole).is_err() && schema.check(&inner).is_ok() {
                inner
            } else {
                whole
            }
        }
        _ => inner,
    }
}

impl AgentTool for YieldTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn offered_definition(&self) -> &Tool {
        &self.offered_definition
    }

    /// A yield judges the list its reply's other calls write, so it runs alone once they have settled.
    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let mut result = self.yield_result(args).await?;
            // The images the report names are recorded in the result, so a verifier's review hold can
            // still read them after the lane's temporary files are gone.
            let pictures = yield_report_images(args, &self.view.cwd);
            if !result.is_error && !pictures.is_empty() {
                record_pictures(&mut result, &pictures);
            }
            Ok(result)
        })
    }
}

/// Stamps an opener refusal with `details.yield.refusedWord`: the first non-blank line of `judged`, the
/// text the opener check read, with its surrounding whitespace trimmed; empty when it has none. The line
/// is stored whole. The loop masks it whole, so a secret that contains a space is masked before the
/// daemon takes the first word after masking and logs it.
fn mark_refused_word(refused: &mut AgentToolResult, judged: Option<&str>) {
    let word = judged
        .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
        .unwrap_or_default()
        .trim();
    let details = refused.details.get_or_insert_with(|| json!({}));
    details["yield"]["refusedWord"] = json!(word);
}

/// Merges the image files of a yield's report into the result's `details` under `PICTURES_DETAIL`. A
/// `details` that is not an object is left alone.
fn record_pictures(result: &mut AgentToolResult, pictures: &[std::path::PathBuf]) {
    let paths = Value::Array(
        pictures
            .iter()
            .map(|path| Value::String(path.to_string_lossy().into_owned()))
            .collect(),
    );
    let details = result.details.get_or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(map) = details {
        map.insert(PICTURES_DETAIL.to_owned(), paths);
    }
}

impl YieldTool {
    /// The result of one `yield` call, before the picture record is merged into it.
    async fn yield_result(&self, args: &JsonObject) -> Result<AgentToolResult> {
        // The report check runs before the READY claim check, so a refused report never reaches it.
        if let Some(refusal) = self.evidence_refusal(args).await {
            return Ok(refusal);
        }
        match self.prepare(args).await {
            Ok(Prepared::Now(result)) => Ok(result),
            Ok(Prepared::Blocked(result)) => Ok(self.settle_blocked(result).await),
            Ok(Prepared::Landing {
                sha,
                counts,
                mut accepted,
                report,
            }) => {
                // The git run leaves the executor thread: the check's `git` subprocesses inline
                // would stop every session on this runtime (frank-daemon runs one
                // current-thread loop), the way grep and find move their own blocking work.
                let view = self.view.clone();
                let written = self.last_text.read_written_paths();
                let claim = YieldClaim::Landing { sha: sha.clone() };
                let claimed = claim.claimed_text();
                let (verdict, gate_text) = tokio::task::spawn_blocking(move || {
                    let verdict = check_claim_with_paths(&claim, counts, LANE_TIP_REF, &view, &written);
                    let gate_text = no_gate_run_text(&view.cwd, LANE_TIP_REF, &sha, &verdict);
                    (verdict, gate_text)
                })
                .await
                .unwrap_or((
                    ClaimVerdict::Refuse {
                        claimed,
                        mutating: counts.mutating,
                        non_mutating: counts.non_mutating,
                        unknown: counts.unknown,
                        reason: RefuseReason::GitUnavailable,
                    },
                    None,
                ));
                if matches!(verdict, ClaimVerdict::Accept)
                    && !self.ready_check.trim().is_empty()
                    && let Some(refused) = self.ready_refusal(&mut accepted).await
                {
                    return Ok(refused);
                }
                Ok(self.settle_landing(accepted, verdict, &report, gate_text))
            }
            Err(result) => Ok(result),
        }
    }
}

