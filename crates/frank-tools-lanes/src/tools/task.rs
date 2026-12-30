//! The `task` tool starts daemon lanes and delivers their results to the parent session.

use std::rc::Rc;

use crate::host::LaneHost;
use crate::spawn_host::SpawnHost;
use anyhow::{Result, anyhow};
use frank_lanes::children::ChildId;
use frank_loader::Seat;
use frank_settings::tools::ToolsSettings;
use frank_tools::{device, write};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, ToolName, UserContent};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

pub const NAME: ToolName = ToolName::new("task");

use crate::tools::hub::ResultCap;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::spill::SpillConfig;

pub fn entry<C: AsRef<SpillConfig>, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card {
            args: Some(card::card_args),
            ..Card::NONE
        },
    }
}

fn build<C: AsRef<SpillConfig>, H: LaneHost>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(subagents) = env.host.services.subagents() else {
        anyhow::bail!("task needs subagents");
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(Amending {
            task: TaskTool::new(
                env.depth,
                subagents.clone(),
                env.host.services.msg().map(|mount| mount.hub.clone()),
            )
            // The board mount's lane is the calling lane's record id (`lane-NNNNN`), set at
            // runtime/turn.rs from the lane row; the hub mount agent is a child id for a task-born lane.
            .with_repeat_owner(env.host.services.board().map(|board| board.lane.clone()))
            .with_result_cap(ResultCap::new(
                env.limits,
                env.config.as_ref(),
                env.scratch_dir,
            )),
            owner: subagents.spawning.borrow().clone(),
            subagents: subagents.clone(),
        }),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

/// The `task` tool the agent holds. An `amend` call edits a running child's brief here; every other
/// call runs the `TaskTool` it wraps.
struct Amending {
    task: TaskTool,
    subagents: Rc<Subagents>,
    /// The child this tool belongs to, read at build as `TaskTool` reads it.
    owner: Option<ChildId>,
}

impl Amending {
    /// The edit an `amend` call asks for: `None` for any other call, and a refusal when the call
    /// also spawns or waits.
    fn amend_call(args: &JsonObject) -> Option<Result<params::Amend>> {
        match params::TaskParams::deserialize(args).ok()?.call() {
            params::Call::Amend(amend) => Some(Ok(amend)),
            params::Call::MixedAmend => Some(Err(anyhow!(
                "task amend edits a running child's brief; do not combine it with tasks or wait"
            ))),
            params::Call::Wait(..) | params::Call::Other => None,
        }
    }

    fn amend(&self, amend: &params::Amend) -> Result<AgentToolResult> {
        let lane = self.lane_of(&amend.id)?;
        let spawner = self.subagents.lane_spawner().ok_or_else(|| {
            anyhow!("no lane spawner: this mode does not run children on the daemon")
        })?;
        let text = spawner
            .amend(&lane, &amend.section, &amend.text)
            .map_err(|error| anyhow!("{}: {error}", amend.id))?;
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: None,
            is_error: false,
            terminate: false,
        })
    }

    /// The daemon lane of child `id`: its registry row, else its ledger row beside this session's
    /// journal, the two places `message_child` finds a child.
    fn lane_of(&self, id: &str) -> Result<String> {
        let lane = match self.subagents.children.addressed(self.owner.as_ref(), id)? {
            Some(row) => row.lane,
            None => {
                self.subagents
                    .children_dir()
                    .into_iter()
                    .flat_map(|dir| frank_archive::child_ledger::read(&dir))
                    .find(|entry| entry.id == id)
                    .ok_or_else(|| anyhow!("no child {id} in this session"))?
                    .lane
            }
        };
        lane.ok_or_else(|| anyhow!("{id} has no lane yet: its spawn has not returned"))
    }
}

impl AgentTool for Amending {
    fn definition(&self) -> &Tool {
        self.task.definition()
    }

    fn offered_definition(&self) -> &Tool {
        self.task.offered_definition()
    }

    /// An empty `tasks` beside `wait` or `amend` is absent, and an empty `wait` beside `tasks` is
    /// absent, as `TaskParams::call` reads them. Both are dropped here so the call reads as its items.
    fn prepare_arguments(&self, mut args: JsonObject) -> JsonObject {
        if (args.contains_key("wait") || args.contains_key("amend"))
            && args
                .get("tasks")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty)
        {
            args.remove("tasks");
        }
        let items_present = args
            .get("tasks")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| !items.is_empty());
        let wait_empty = args
            .get("wait")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty);
        if items_present && wait_empty {
            args.remove("wait");
        }
        args
    }

    fn interruptible(&self, arguments: &JsonObject) -> bool {
        self.task.interruptible(arguments)
    }

    /// A wait resolves child names in the shared registry, so it runs after earlier calls in the
    /// same step: a sibling `task` spawn before it has registered its names (or refused) by then.
    /// Spawn calls keep running alongside each other.
    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        params::TaskParams::deserialize(arguments).is_ok_and(|params| params.wait.is_none())
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        match Self::amend_call(args) {
            Some(edit) => Box::pin(std::future::ready(
                edit.and_then(|amend| self.amend(&amend)),
            )),
            None => self.task.execute(call_id, args, cancel, on_update),
        }
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        match Self::amend_call(args) {
            Some(edit) => Box::pin(std::future::ready(
                edit.and_then(|amend| self.amend(&amend)),
            )),
            None => self.task.execute_with(call_id, args, signals, on_update),
        }
    }
}

#[path = "task/adopt.rs"]
mod adopt;
pub use adopt::undelivered;
#[path = "task/agents.rs"]
pub mod agents;
#[path = "task/brief_check.rs"]
pub mod brief_check;
#[path = "task/brief_check_repeat.rs"]
pub mod brief_check_repeat;
#[path = "task/brief_check_cache.rs"]
pub mod brief_check_cache;
#[path = "task/brief_check_metric.rs"]
pub mod brief_check_metric;
pub mod brief_check_rows;
#[path = "task/spawn_settled.rs"]
pub mod spawn_settled;
#[path = "task/budget.rs"]
pub mod budget;
#[path = "task/cancel.rs"]
mod cancel;
#[path = "task/card.rs"]
pub mod card;
#[path = "task/child.rs"]
mod child;
#[path = "task/envelope.rs"]
pub(crate) mod envelope;
#[path = "task/verifier_build.rs"]
pub mod verifier_build;
#[path = "task/verifier_head.rs"]
mod verifier_head;
#[path = "task/label.rs"]
mod label;
#[path = "task/lane_ancestors.rs"]
mod lane_ancestors;
#[path = "task/land.rs"]
pub mod land;
#[path = "task/names.rs"]
mod names;
#[path = "task/panel.rs"]
pub mod panel;
#[path = "task/panel_bind.rs"]
mod panel_bind;
#[path = "task/params.rs"]
mod params;
#[path = "task/preset_playbook.rs"]
mod preset_playbook;
#[path = "task/progress.rs"]
mod progress;
#[path = "task/result.rs"]
pub(super) mod result;
#[path = "task/result_check.rs"]
mod result_check;
#[path = "task/revive.rs"]
mod revive;
#[path = "task/review_facts.rs"]
pub(super) mod review_facts;
#[path = "task/reviewed_head.rs"]
pub(super) mod reviewed_head;
#[path = "task/reviewer_tier.rs"]
mod reviewer_tier;
#[path = "task/grants.rs"]
mod grants;
pub use grants::STEP_DOWN_GRANT;
#[path = "task/schemas.rs"]
mod schemas;
#[path = "task/spawn.rs"]
mod spawn;
#[path = "task/spawn_text.rs"]
mod spawn_text;
#[path = "task/spawn_facts.rs"]
mod spawn_facts;
#[path = "task/subagents.rs"]
mod subagents;
#[path = "task/tail.rs"]
pub mod tail;
#[path = "task/target_listing.rs"]
mod target_listing;
#[path = "task/workers.rs"]
mod workers;

const TOOL_DESCRIPTION: &str = include_str!("../../../../assets/prompts/task_tool.md");
const TASK_RESULT: &str = include_str!("../../../../assets/prompts/task_result.md");
const TASK_PROGRESS: &str = include_str!("../../../../assets/prompts/task_progress.md");

/// The seat a task item runs when it names none, matching the bundled `task` seat, which a root chat
/// spawns and a seat with a `spawns` list does not: `check_spawn` refuses it and names the seats that
/// seat allows, so the tool text tells every caller to name `agent` on every item.
const DEFAULT_AGENT: &str = "task";

/// Nano-USD per dollar, the unit of `Cost`.
const NANO_PER_USD: f64 = 1_000_000_000.0;

pub const PROMPT_SNIPPET: &str =
    "Delegate self-contained assignments to subagents that run concurrently";

pub use self::child::{TaskDetails, launch_errors, protocol_word};
pub use self::envelope::completion_text;
pub use self::names::{
    WidthLaunchInputs, capped_delegation, child_tool_names, is_reader, min_level_for,
    reviewers_line_applies, seat_delegation, seat_tools, width_launch,
};
pub use self::params::wait_of;
pub use self::result_check::{RESULT_CHECK_TYPE, RESULT_CHECK_VERDICT_TYPE, ResultCheck};
pub use self::preset_playbook::{default_playbook, strict_brief};
pub use self::progress::tool_summary;
pub use self::spawn::{ResearchSectionInputs, TaskTool};
pub use self::spawn_text::{RunPlaybooks, research_section_of, run_playbooks, with_playbook};
pub use self::subagents::Subagents;
pub use self::workers::{ChildSpawn, WorkersAudit, audit_transcript, started_lanes};

/// The tools a child of `seat` is offered as `fr://` devices: its tool set (`child_tool_names`) cut by
/// the settings gate (`tools.allow`, `tools.deny`), then the names a new run of that seat defers
/// (`Devices::deferred`: `tools.lazy`, plus `tools.laneLazy` for every seat but the root's) when the
/// set carries `write` (`device_names`). Such a tool has no schema in the run's request.
pub fn seat_devices(host: &dyn SpawnHost, seat: &Seat) -> anyhow::Result<Vec<ToolName>> {
    let defaults = host.resolve_tool_names(&host.settings().default_tools)?;
    let settings = host.settings().get::<ToolsSettings>();
    let gate = host.tool_filter()?;
    let catalog = host.catalog();
    let names = names::child_tool_names(catalog, seat, &defaults, &settings.reader_roles, 0, u16::MAX);
    let devices = device::Devices::new();
    if seat.name != frank_tool_api::ROOT_ROLE {
        // As `mark_new_lane`: a new lane has sent no schema yet.
        devices.set_lane(Default::default());
    }
    Ok(device_names(
        &gate.apply(&names, catalog),
        &devices.deferred(&settings.lazy, &settings.lane_lazy),
    ))
}

/// The names in `active`, a list the run's gate has already cut, that the run mounts as `fr://`
/// devices: the ones `lazy` (the deferred names, `Devices::deferred`) lists, when `active` also
/// carries `write`, the tool that runs a device. `read` and `write` carry that transport and are
/// never devices. A tool whose gate is closed (`web_search` without `webSearch.model`) is not built,
/// so it is not mounted either way. `frank seats` marks exactly these.
fn device_names(active: &[ToolName], lazy: &[String]) -> Vec<ToolName> {
    if !active.contains(&write::NAME) {
        return Vec::new();
    }
    active
        .iter()
        .copied()
        .filter(|name| {
            lazy.iter().any(|lazy| lazy == name.as_str())
                && !device::TRANSPORT.contains(&name.as_str())
        })
        .collect()
}

/// Whether a child of `seat` is offered the `todo` tool, so its lanes owe step copies: the child
/// tool set (`child_tool_names`) and the settings gate (`tools.allow`, `tools.deny`) both have to
/// offer it. No seat (a session file names none) counts as having it.
pub fn seat_has_todo(host: &dyn SpawnHost, seat: Option<&Seat>) -> anyhow::Result<bool> {
    let Some(seat) = seat else { return Ok(true) };
    let defaults = host.resolve_tool_names(&host.settings().default_tools)?;
    let reader_roles = &host.settings().get::<ToolsSettings>().reader_roles;
    let gate = host.tool_filter()?;
    let todo = frank_tools::todo::NAME;
    Ok(
        names::child_tool_names(host.catalog(), seat, &defaults, reader_roles, 0, u16::MAX)
            .contains(&todo)
            && gate.allows(todo, host.catalog()),
    )
}

