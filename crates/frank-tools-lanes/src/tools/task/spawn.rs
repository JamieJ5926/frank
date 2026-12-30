//! The `task` tool itself: the call's items, one daemon lane per child, and the settle that
//! writes each child's end into its card row.

use frank_settings::{
    addr::AddrSettings, factory::FactorySettings, lanes::LanesSettings, prompt::PromptSettings,
    task::{DispatchMode, Review, TaskSettings, WaitMode}, tools::ToolsSettings,
};
use frank_archive::session_archive::head_sha_of;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use frank_loader::{Seat, Seats};
use frank_tool_api::dispatch::Catalog;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, ToolName, Usage, UserContent};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use crate::msg::{AgentState, Hub};
use crate::spawn_host::SpawnHost;
use crate::tools::hub::{ResultCap, unrun_sentence};
use crate::tools::wait::WaitMail;
use frank_tools::env::MailWatcher;
use frank_tool_api::output::text_result;
use frank_lanes::children::{
    ChildHandle, ChildId, ChildResult, ChildRow, ChildStatus, LaneSpawn, LaneSpawnError,
    LaneSpawner, Phase, SpawnedLane, WidthCap,
};
use frank_loader::brief::BRIEFS;
use frank_tool_trait::reader_role::writes_only_run_dir;

use super::NAME;
use super::Subagents;
use super::TOOL_DESCRIPTION;
/// The brief rules of the task tool text for a strict seat, filled into `{brief_rules}`.
const BRIEF_RULES_STRICT: &str = include_str!("../../../../../assets/prompts/task_tool_strict.md");
/// The brief rules of the task tool text for a plain seat, filled into `{brief_rules}`.
const BRIEF_RULES_PLAIN: &str = include_str!("../../../../../assets/prompts/task_tool_plain.md");
use super::agents;
use super::brief_check;
use super::cancel::{self, Followed, progress_tick};
use super::child::{
    TaskDetails, failed, hold_passed, new_child_result, slots_line, wait_note, waiting_result,
};
use super::envelope::wait_envelope;
use super::grants::models_refusal;
use super::names::{
    WidthLaunchInputs, capped_delegation, check_spawn, child_tool_names, reviewers_line_applies,
    seat_delegation, unknown_agent_message, width_launch,
};
use super::label::{derived_label_of, label_explicit, label_of};
use super::params::{TaskItem, TaskParams, agent_of, cwd_of, effort_of, model_level_of, model_of, non_empty, parameters, relayed_level, reviewers_of, reviewers_refusal, repo_dir, unwritable_target, width_of};
use super::progress::{
    Card, ChildProgress, Progress, emit, emit_transcripts, note_progress, settle, tool_summary,
    wait_update,
};
use super::result;
use super::workers;
use super::panel_bind::{DEFAULT_PANEL_MARKER, HostCopy, ItemPlaybooks, PanelBinding, caller_panel, sender_playbooks};
use super::spawn_facts;
use super::spawn_settled::append_ledger_settled_rows;
use super::spawn_text::{
    brief_text, child_text, image_model, lane_model_refusal, research_for, reviews_or_verifies,
    spawn_text,
};
use super::target_listing::tracked_listings;
use super::verifier_build::{MissingInput, PairHold, hold_scripted_pairs, missing_inputs, verifier_pair_holds};
use super::verifier_head::{VerifierHead, isolated_here, verifier_head};
pub(super) use super::params::head_dir;
pub(super) use super::preset_playbook::default_playbook;
#[path = "spawn_seat_gate.rs"]
mod spawn_seat_gate;
use self::spawn_seat_gate::refuse_required_seat;

/// Why a wait ended when a steering message or mail ended it.
const MESSAGE_ENDED_WAIT: &str = "A message arrived, so the wait ended.";

/// The `research.online` setting a target host's briefs render with: the target's own when its
/// project is trusted, else the sender's.
fn brief_research_online(sender: &dyn SpawnHost, target: &dyn SpawnHost) -> bool {
    if target.project_trusted() {
        target.settings().get::<frank_settings::research::ResearchSettings>().online
    } else {
        sender.settings().get::<frank_settings::research::ResearchSettings>().online
    }
}

/// The sender's template globals with `research_online` from the target project. `with_playbook`
/// still applies the brief's own `Research:` override on top through `Globals::for_brief`.
fn brief_globals<'a>(sender: &'a dyn SpawnHost, target: &dyn SpawnHost) -> frank_loader::template::Globals<'a> {
    frank_loader::template::Globals {
        research_online: brief_research_online(sender, target),
        ..sender.settings().template_globals()
    }
}

/// A child's launch model in the order the launch resolves it: the item's own `model`, else
/// this lane's `Workers:` binding for the seat, else the image model for a visual brief, else
/// the first of the seat's launch chain that resolves in this catalog.
fn launch_model(
    subagents: &Subagents,
    item: &TaskItem,
    host: &dyn SpawnHost,
    workers: Option<&str>,
    seat: Option<&Seat>,
    visual: bool,
) -> Option<String> {
    model_of(item, host)
        .ok()
        .flatten()
        .or_else(|| workers.map(str::to_owned))
        .or_else(|| visual.then(|| seat.and_then(|seat| image_model(subagents, host, seat))).flatten())
        .or_else(|| {
            seat.and_then(|seat| {
                subagents
                    .launch_models(host, seat)
                    .into_iter()
                    .find(|id| host.find_model(id).is_ok())
            })
        })
}

#[derive(Clone)]
pub struct TaskTool {
    depth: u16,
    subagents: Rc<Subagents>,
    definition: Tool,
    /// The child this tool belongs to, `None` for the root agent.
    owner: Option<ChildId>,
    /// The calling lane's record id (`lane-NNNNN`), the id the repeat check exempts the children of.
    repeat_owner: Option<String>,
    /// The hub this run's children join, from the tool host's mount. `None` when the build has
    /// `msg.enabled` off, and then the children are tracked on no hub at all.
    hub: Option<Arc<Hub>>,
    /// Whether `task.briefCheck` and `task.repeatCheck` apply to this tool's items. `vibe_spawn` hands this tool a
    /// free-form prompt, which is not a lane brief, so it turns the check off.
    checks_brief: bool,
    /// The byte cap on `wait` results, which the `task` tool always sets. `vibe_spawn` never waits.
    cap: Option<Rc<ResultCap>>,
    /// The newest message of the mail a `wait` last failed to save, so the same failure does not
    /// end the next wait too.
    unsaved: Rc<Cell<Option<u64>>>,
}

impl TaskTool {
    /// `depth` is the depth of the agent that owns this tool; its children run at `depth + 1`.
    pub fn new(depth: u16, subagents: Rc<Subagents>, hub: Option<Arc<Hub>>) -> Self {
        // The roster lists only the seats this agent's delegation level and `spawns` permit, so the
        // model never picks a child the policy refuses.
        let host = subagents.source.current();
        let reader_roles = &host.settings().get::<ToolsSettings>().reader_roles;
        let review_seat = &host.settings().get::<LanesSettings>().review_seat;
        let roster = subagents
            .spawnable_seats(
                host.seats(),
                reader_roles,
                review_seat,
                &host.settings().enabled_agents,
                host.settings().get::<FactorySettings>().enabled,
            )
            .into_iter()
            .map(|seat| format!("- `{}`: {}", seat.name, seat.description))
            .collect::<Vec<_>>()
            .join("\n");
        // The same test and panel `execute` refuses a lane's model fields by.
        let lane = (!subagents.lands_children).then(|| {
            let panel = host.settings().get::<TaskSettings>().review_panel(review_seat);
            caller_panel(subagents.brief_text().as_deref(), panel).models
        });
        let factory = host.settings().get::<FactorySettings>().enabled;
        let brief_rules = if super::preset_playbook::strict_brief(super::DEFAULT_AGENT, &host.settings().get::<TaskSettings>(), factory) {
            BRIEF_RULES_STRICT
        } else {
            BRIEF_RULES_PLAIN
        };
        let definition = Tool {
            name: NAME.as_str().to_owned(),
            description: TOOL_DESCRIPTION.replace("{brief_rules}", brief_rules).replace("{agents}", &roster),
            parameters: parameters(lane.as_deref()),
        };
        let owner = subagents.spawning.borrow().clone();
        Self {
            hub,
            depth,
            subagents,
            definition,
            owner,
            repeat_owner: None,
            checks_brief: true,
            cap: None,
            unsaved: Rc::default(),
        }
    }

    /// The same tool with the cap its `wait` results take.
    pub(crate) fn with_result_cap(mut self, cap: ResultCap) -> Self {
        self.cap = Some(Rc::new(cap));
        self
    }

    /// The same tool for a lane whose record id is `lane`.
    pub fn with_repeat_owner(mut self, lane: Option<String>) -> Self {
        self.repeat_owner = lane;
        self
    }

    /// The same tool without the `task.briefCheck` and `task.repeatCheck` refusals, for a caller
    /// whose items are not lane briefs.
    pub fn without_brief_check(mut self) -> Self {
        self.checks_brief = false;
        self
    }

    /// The problems for each item of `items` as one list per item, and the notes on them. A list is empty when its item is a
    /// complete brief: the item's own words or the skeleton of the playbook it names, so both forms
    /// meet one check, and a filled brief that lost a section is refused here. Each item is held to
    /// the scope of its seat. A brief with no `playbook:` line gets its seat's `task.seatPlaybooks`
    /// row or `task.defaultPlaybook`, and the notes name that playbook. The third vector holds, per item, the
    /// scripted pairs a verifier item holds; the caller writes an item's holds only after that item's child
    /// starts, so an item lane admission refuses pins no pair. Lines name each item by its original 1-based index in `indices`; `Err` is a whole-call failure.
    /// The check parses settled lanes' transcripts and runs git, so all of it runs in one blocking job (`CheckItems::run`).
    async fn brief_problems(
        &self,
        items: Vec<TaskItem>,
        host: &dyn SpawnHost,
        child_hosts: &[Arc<dyn SpawnHost>],
        disk_seats: &Seats,
        task: &TaskSettings,
        tracked: Vec<Option<brief_check::Tracked>>,
        repo_tracked: Vec<Option<brief_check::Tracked>>,
        dirs: Vec<PathBuf>, scopes: Vec<brief_check::Scope>, indices: Vec<usize>, relayed: &[String],
    ) -> std::result::Result<Checked, String> {
        let settings = host.settings();
        let review_seat = &settings.get::<LanesSettings>().review_seat;
        // Taken before any child of this call spawns, so a panel round is never refused by its own siblings.
        let mut rows = self.subagents.children.snapshot();
        // The registry holds only this session's children, so a reviewer another session launched is
        // invisible to it. The daemon roster names every running lane with its review head; append
        // those this snapshot does not already carry (by lane) as spawned rows, so the running check
        // counts them whatever their launcher. Taken here, with the snapshot, so a reviewer launched
        // concurrently after this point is not seen either.
        if let Some(spawner) = self.subagents.lane_spawner() {
            let known: std::collections::HashSet<String> = rows
                .iter()
                .filter_map(|row| row.lane.clone())
                .collect();
            for lane in spawner.running_lanes() {
                if lane.review_head.is_empty() || lane.review_head.ends_with(WORKTREE_PIN) || known.contains(&lane.lane) {
                    continue;
                }
                rows.push(ChildRow {
                    // `ChildId`'s field is private to frank-lanes, so the lane name stands in as
                    // the id: `review_head_problems` names the lane, never this id, for a running row.
                    id: serde_json::from_value(serde_json::Value::String(lane.lane.clone()))
                        .unwrap_or_default(),
                    parent: None,
                    seat: lane.seat,
                    model: lane.model,
                    head: lane.review_head,
                    label: String::new(),
                    label_explicit: false,
                    phase: Phase::Spawned,
                    started: Instant::now(),
                    lane: Some(lane.lane),
                });
            }
        }
        append_ledger_settled_rows(host, self.subagents.children_dir().as_deref(), self.owner.as_ref(), self.subagents.journal.borrow().as_ref().is_some_and(|session| session.borrow().header().is_lane()), &mut rows).await;
        // The models each reviewer or verifier item can launch on, from the host, which the job cannot hold.
        let launch: Vec<LaunchModels> = items
            .iter()
            .map(|item| {
                let agent = agent_of(item);
                if !reviews_or_verifies(&agent, review_seat) {
                    return LaunchModels::default();
                }
                if let Some(named) = model_of(item, host).ok().flatten() {
                    return LaunchModels { named: Some(named), ..LaunchModels::default() };
                }
                let seat = disk_seats.seats.iter().find(|seat| seat.name == agent);
                LaunchModels {
                    named: None,
                    workers: self
                        .subagents
                        .workers_line(disk_seats)
                        .and_then(|line| line.model(&agent).map(str::to_owned)),
                    visual: seat
                        .filter(|_| non_empty(item.model.as_deref()).is_none())
                        .and_then(|seat| image_model(&self.subagents, host, seat)),
                    seat: seat.and_then(|seat| {
                        self.subagents.launch_models(host, seat).into_iter().find(|id| {
                            host.find_model(id).is_ok()
                        })
                    }),
                }
            })
            .collect();
        // Each item's brief renders with the playbooks of the host its child runs on; `indices` maps each item to its host.
        let playbooks: Vec<ItemPlaybooks> = indices.iter().zip(&items).map(|(&index, item)| ItemPlaybooks::of(host, &*child_hosts[index], item)).collect();
        let research_online: Vec<bool> = indices.iter().map(|&index| brief_research_online(host, &*child_hosts[index])).collect();
        let repeat_owner = self.repeat_owner.clone();
        let check = CheckItems {
            host: HostCopy::of(host),
            panel: PanelBinding::of(&self.subagents, relayed, self.owner.as_ref(), task),
            task: task.clone(),
            owner: self.owner.clone(),
            repeat_owner,
            unit_caller: self.subagents.unit_caller(),
            rows,
            items,
            launch,
            tracked,
            repo_tracked,
            dirs,
            scopes,
            indices,
            playbooks,
            research_online,
        };
        tokio::task::spawn_blocking(move || check.run())
            .await
            .map_err(|error| format!("task refused, no child spawned. brief check failed: {error}"))
    }

    /// The repeat refusals alone, for `task.repeatCheck` on with `task.briefCheck` off: each item's
    /// brief is read and nothing else about it is checked.
    async fn repeat_only(
        &self,
        items: &[TaskItem],
        host: &dyn SpawnHost,
        child_hosts: &[Arc<dyn SpawnHost>],
        scopes: &[brief_check::Scope],
        task: &TaskSettings,
        dirs: &[PathBuf],
        indices: &[usize],
    ) -> std::result::Result<Vec<(usize, String)>, String> {
        let settings = host.settings();
        let briefs = host.agent_dir().join(BRIEFS);
        let own_briefs: Vec<(brief_check::Scope, String)> = items
            .iter()
            .zip(scopes)
            .zip(indices)
            .map(|((item, &scope), &index)| {
                let agent = agent_of(item);
                let default = super::preset_playbook::default_playbook(&agent, task);
                match brief_text(item, sender_playbooks(host, &*child_hosts[index], item), child_hosts[index].project_lookup(), host.cwd(), Some(&briefs), host.seed(), &brief_globals(host, &*child_hosts[index]), default) {
                    Ok(brief) => (checked_scope(&agent, scope), brief.own),
                    // There is no text to weigh; the launch renders the same brief and reports why.
                    Err(_) => (brief_check::Scope::ReadOnly, String::new()),
                }
            })
            .collect();
        let items = items.to_vec();
        let dirs = dirs.to_vec();
        let indices = indices.to_vec();
        let agent_dir = host.agent_dir().to_path_buf();
        let settings = settings.clone();
        let repeat_owner = self.repeat_owner.clone();
        let unit_caller = self.subagents.unit_caller();
        tokio::task::spawn_blocking(move || {
            repeat_refusals(&items, &own_briefs, &dirs, &agent_dir, &settings, repeat_owner.as_deref(), unit_caller, &indices)
        })
        .await
        .map_err(|error| format!("writer dispatch repository check failed: {error}"))
    }
}

/// What `brief_problems` returns: the problems per item, the notes, the pair holds per item and each item as bound.
type Checked = (Vec<Vec<String>>, Vec<String>, Vec<Vec<PairHold>>, Vec<TaskItem>);

/// One reviewer or verifier item's launch models, in the order `start_child` resolves them: the item's
/// own, else the `Workers:` line's binding for the seat, else the seat's `[modelRoles]` rows (`visual`
/// first on a visual brief).
#[derive(Default)]
struct LaunchModels {
    named: Option<String>,
    workers: Option<String>,
    visual: Option<String>,
    seat: Option<String>,
}

/// The inputs of one call's brief check, owned so the whole check runs as one blocking job.
struct CheckItems {
    host: HostCopy,
    panel: Option<PanelBinding>,
    task: TaskSettings,
    owner: Option<ChildId>,
    repeat_owner: Option<String>,
    unit_caller: bool,
    rows: Vec<ChildRow>,
    items: Vec<TaskItem>,
    launch: Vec<LaunchModels>,
    tracked: Vec<Option<brief_check::Tracked>>,
    repo_tracked: Vec<Option<brief_check::Tracked>>,
    dirs: Vec<PathBuf>,
    scopes: Vec<brief_check::Scope>,
    indices: Vec<usize>,
    /// Each item's child host's playbooks and project lookup, parallel to `items`.
    playbooks: Vec<ItemPlaybooks>,
    /// Each item's target `research.online` value, parallel to `items`.
    research_online: Vec<bool>,
}

impl CheckItems {
    fn run(self) -> Checked {
        let Self { host, panel, task, owner, repeat_owner, unit_caller, rows, items, launch, tracked, repo_tracked, dirs, scopes, indices, playbooks, research_online } = self;
        let settings = &host.settings;
        let factory = settings.get::<FactorySettings>().enabled;
        let briefs = host.agent_dir.join(BRIEFS);
        let seed = &host.seed;
        let mut found: Vec<Vec<String>> = Vec::new();
        // The items not refused so far, each as `PanelBinding::bind` binds it, in order.
        let mut kept: Vec<TaskItem> = Vec::new();
        let mut kept_dirs: Vec<PathBuf> = Vec::new();
        let mut kept_playbooks: Vec<&ItemPlaybooks> = Vec::new();
        // Each item as bound, in order, whether or not it is refused: the launch takes these models.
        let mut checked: Vec<TaskItem> = Vec::with_capacity(items.len());
        let mut notes = Vec::new();
        let mut holds: Vec<Vec<PairHold>> = Vec::with_capacity(items.len());
        // Each item's own brief text and the scope it is checked at: the repeat check weighs the
        // same words the brief check just read.
        let mut own_briefs: Vec<(brief_check::Scope, String)> = Vec::with_capacity(items.len());
        let named = super::panel_bind::named_reviewer_models(&settings.get::<LanesSettings>().review_seat, &items);
        let machines = machine_names(settings);
        for (index, item) in items.iter().enumerate() {
            let label = label_of(item);
            let agent = agent_of(item);
            // The item as `PanelBinding::bind` binds it after the non-refused items before it.
            let bound = panel.as_ref().filter(|_| agent == settings.get::<LanesSettings>().review_seat).and_then(|panel| {
                let mut batch = kept.clone();
                batch.push(item.clone());
                let mut batch_dirs = kept_dirs.clone();
                batch_dirs.push(dirs[index].clone());
                let mut batch_playbooks = kept_playbooks.clone();
                batch_playbooks.push(&playbooks[index]);
                panel.bind(&host, &mut batch, &batch_dirs, &named, &batch_playbooks);
                batch.pop()
            });
            let scope = checked_scope(&agent, scopes[index]);
            let default = super::preset_playbook::default_playbook(&agent, &task);
            let strict = super::preset_playbook::strict_brief(&agent, &task, factory);
            let globals = frank_loader::template::Globals { research_online: research_online[index], ..settings.template_globals() };
            let problems = match brief_text(
                item,
                &playbooks[index].playbooks,
                playbooks[index].project,
                &host.cwd,
                Some(&briefs),
                seed,
                &globals,
                default,
            ) {
                Ok(brief) => {
                    if brief.defaulted {
                        notes.push(format!(
                            "task item {} ({label}): no playbook line; used {default}",
                            indices[index] + 1,
                        ));
                    }
                    let playbook = brief_check::playbook_of(&brief.text);
                    let placement = brief_check::PlacementRule {
                        playbook: playbook.as_deref(),
                        playbooks: &task.placement_playbooks,
                        values: &task.placement_values,
                    };
                    let run = tracked.get(index).and_then(Option::as_ref);
                    let target = repo_tracked.get(index).and_then(Option::as_ref).or(run);
                    // The path checks below each read their own listing; check_brief runs the rest of the brief.
                    let mut problems = brief_check::check_brief(
                        &brief.own,
                        scope,
                        strict,
                        None,
                        &placement,
                        &task.metric_list,
                    );
                    if strict && let (brief_check::Scope::Writer, Some(target)) = (scope, target) {
                        problems.extend(brief_check::missing_targets(&brief.own, target));
                        problems.extend(brief_check::screen_problems(&brief.own, scope, target));
                    }
                    if strict && let (brief_check::Scope::Writer, Some(run)) = (scope, run) {
                        problems.extend(brief_check::missing_acceptance_paths(&brief.own, run));
                    }
                    let mut item_holds: Vec<PairHold> = Vec::new();
                    if reviews_or_verifies(&agent, &settings.get::<LanesSettings>().review_seat) {
                        // The launch model as `start_child` resolves it (`LaunchModels`), so the check compares the
                        // model the lane will actually run.
                        // A blank reviewer item on a relayed panel runs the model it is bound to, so its same-model check compares that model.
                        let models = &launch[index];
                        let incoming_model = models.named.clone()
                            .or_else(|| bound.as_ref().and_then(|bound| bound.model.clone()))
                            .or_else(|| models.workers.clone())
                            .or_else(|| models.visual.clone().filter(|_| brief_check::surface_is_visual(&brief.text)))
                            .or_else(|| models.seat.clone());
                        problems.extend(brief_check::review_head_problems(
                            &agent,
                            &brief.own,
                            agent == VERIFIER_SEAT,
                            factory,
                            incoming_model.as_deref(),
                            owner.as_ref(),
                            &rows,
                            head_dir(item, &dirs[index]),
                            &task.cheap_reviewers,
                            &machines,
                        ));
                        if agent == VERIFIER_SEAT {
                            item_holds.extend(verifier_pair_holds(&brief.own));
                        }
                    }
                    let lanes = settings.get::<LanesSettings>();
                    if !lanes.playbook_roles.is_empty() {
                        let (refused, unchecked) = brief_check::playbook_problems(
                            &agent,
                            playbook.as_deref(),
                            default,
                            Path::new(&lanes.playbook_roles),
                            &lanes.read_only_seats,
                        );
                        problems.extend(refused);
                        notes.extend(unchecked.into_iter().map(|note| {
                            format!("task item {} ({label}): {note}", indices[index] + 1)
                        }));
                    }
                    holds.push(item_holds);
                    own_briefs.push((scope, brief.own));
                    problems
                }
                Err(problem) => {
                    // Keep `own_briefs` parallel to `items`: a failed load has no text to weigh, and
                    // a read-only entry is never weighed, so the repeat check skips this item.
                    holds.push(Vec::new());
                    own_briefs.push((brief_check::Scope::ReadOnly, String::new()));
                    vec![problem]
                }
            };
            let clear = problems.is_empty();
            found.push(brief_check::refusal_lines(
                &format!("task item {} ({label})", indices[index] + 1),
                problems,
            ));
            checked.push(bound.clone().unwrap_or_else(|| item.clone()));
            if clear {
                kept.push(bound.unwrap_or_else(|| item.clone()));
                kept_dirs.push(dirs[index].clone());
                kept_playbooks.push(&playbooks[index]);
            }
        }
        if task.repeat_check() {
            for (slot, line) in repeat_refusals(&items, &own_briefs, &dirs, &host.agent_dir, settings, repeat_owner.as_deref(), unit_caller, &indices) {
                found[slot].push(line);
            }
        }
        (found, notes, holds, checked)
    }
}

/// The names of the other machines the settings list, for the checks that skip a path read there.
fn machine_names(settings: &frank_settings::Settings) -> Vec<String> {
    settings.get::<frank_settings::remote::MachinesSettings>().list().into_iter().map(|machine| machine.name).collect()
}

/// The scope `agent`'s item is checked at. reviewer-fast is checked read-only by name, whatever
/// its seat's tools name.
fn checked_scope(agent: &str, scope: brief_check::Scope) -> brief_check::Scope {
    if agent == "reviewer-fast" { brief_check::Scope::ReadOnly } else { scope }
}

/// The repeat-launch refusals as `(position in items, line)`, each line naming its item by the
/// original 1-based index in `indices`. `own_briefs` is parallel to `items`.
#[allow(clippy::too_many_arguments)]
fn repeat_refusals(
    items: &[TaskItem],
    own_briefs: &[(brief_check::Scope, String)],
    dirs: &[PathBuf],
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    owner: Option<&str>,
    unit_caller: bool,
    indices: &[usize],
) -> Vec<(usize, String)> {
    // Only writer items are weighed (`repeat_problems` skips the rest).
    if !own_briefs.iter().any(|(scope, _)| *scope == brief_check::Scope::Writer) {
        return Vec::new();
    }
    brief_check::repeat_problems(items, own_briefs, dirs, agent_dir, settings, owner, unit_caller)
        .into_iter()
        .filter_map(|line| {
            let (number, rest) = line.strip_prefix("task item ")?.split_once(' ')?;
            let slot = number.parse::<usize>().ok()?.checked_sub(1)?;
            Some((slot, format!("task item {} {rest}", indices.get(slot)? + 1)))
        })
        .collect()
}

/// One child of a call: its row, its slot, and the call-wide context and sink it runs with.
struct ChildCall<'a> {
    index: usize,
    item: &'a TaskItem,
    handle: ChildHandle,
    goal: &'a str,
    lane: &'a str,
    cancel: &'a CancellationToken,
    progress: &'a Progress,
    seats: Arc<Seats>,
    /// The host this child runs on: the caller's, or the setup the item names.
    child_host: Arc<dyn SpawnHost>,
}

/// The children a spawn allocated and has not started. Dropped while it still holds them, it
/// settles each as failed, so no wait counts one as running.
struct Unstarted<'a> {
    tool: &'a TaskTool,
    hub: &'a Hub,
    results: Vec<ChildResult>,
}

impl Drop for Unstarted<'_> {
    fn drop(&mut self) {
        for mut result in self.results.drain(..) {
            (result.status, result.output, result.error) = failed("the task call was cancelled before this child started".to_owned());
            self.tool.subagents.note_end(&result);
            let id = result.id.clone();
            self.tool.subagents.children.settle(&id, result);
            park(self.hub, &id);
        }
    }
}

/// Marks a child finished on the hub: parked, so it takes no more mail, out of every channel, and
/// `finished`, so the roster stops showing it as `working`. `close_agent` is the one path that
/// leaves a channel, and a parked ghost member would collect a failed receipt on every group send.
pub(super) fn park(hub: &Hub, id: &ChildId) {
    hub.close_agent(id.as_str());
    hub.set_activity(id.as_str(), "finished");
}

/// The first `priority:` line's level word in `brief`, lower-cased: the parse `review_rounds`
/// (frank_settings::priority) reads a brief's level by.
fn named_priority(brief: &str) -> Option<String> {
    brief
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("priority:"))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_lowercase)
}

/// The priority level a fresh spawn exports as `LaneSpawn.priority`: the level `brief`'s first
/// `priority:` line names, refused when no `[priority.<level>]` table defines it, else the seat's
/// `task.seatPriority` row, else `None`.
pub(crate) fn spawn_priority(
    settings: &frank_settings::Settings,
    brief: Option<&str>,
    task: &TaskSettings,
    seat: &str,
) -> std::result::Result<Option<String>, String> {
    if let Some(named) = brief.and_then(named_priority) {
        frank_settings::priority::check_level(settings, &named)?;
        return Ok(Some(named));
    }
    Ok(task.seat_priority.get(seat).cloned())
}

/// The priority level a revive exports: the settled child's brief re-parsed, else the seat's
/// `task.seatPriority` row. A level no table defines falls back to the seat row instead of
/// refusing, so a revive never fails on a stale brief.
pub(crate) fn revive_priority(
    settings: &frank_settings::Settings,
    brief: Option<&str>,
    task: &TaskSettings,
    seat: &str,
) -> Option<String> {
    match spawn_priority(settings, brief, task, seat) {
        Ok(priority) => priority,
        Err(_) => task.seat_priority.get(seat).cloned(),
    }
}

/// Resolves when mail reaches the waiting agent's hub, or never where the wait has no mount.
async fn arrival(arrivals: Option<&mut watch::Receiver<u64>>) {
    match arrivals {
        Some(arrivals) => {
            let _ = arrivals.changed().await;
        }
        None => std::future::pending().await,
    }
}

/// Whether unread mail ends the wait of the agent `mail` names (`WaitMail`). It reads the inbox and its
/// position files, so it runs on the blocking pool.
async fn ends_wait(mail: &Arc<WaitMail>) -> Result<bool> {
    let mail = Arc::clone(mail);
    Ok(tokio::task::spawn_blocking(move || mail.pending()).await?)
}

/// What a wait says of the `count` messages it could not save, which stay unread.
fn unsaved_line(count: usize, error: &anyhow::Error) -> String {
    format!("{count} message(s) wait unread: this wait could not hand them over ({error:#}).")
}

/// One item of a `task` call ready to start: its allocated handle, its place in the call's rows,
/// and the checks that already ran on it. `refused` names a check's refusal, so the item settles
/// failed without starting a lane.
struct LaunchItem {
    index: usize,
    item: TaskItem,
    handle: ChildHandle,
    dir: PathBuf,
    explicit: bool,
    scope: brief_check::Scope,
    child_host: Arc<dyn SpawnHost>,
    head: Option<VerifierHead>,
    holds: Vec<PairHold>,
    refused: Option<String>,
}

impl TaskTool {
    /// Runs the call. A call that fails keeps its refusal with the labels of the items it named, so a
    /// later wait on one of those labels can say why it is unknown. A call that succeeds clears them.
    async fn run(
        &self,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
        call_id: &str,
    ) -> Result<AgentToolResult> {
        let names: Vec<String> = TaskParams::deserialize(args)
            .map(|params| params.tasks.iter().map(label_of).collect::<Vec<String>>())
            .unwrap_or_default();
        let outcome = self.run_inner(args, signals, on_update, call_id).await;
        match &outcome {
            Ok(_) => self.subagents.spawn_refusals.borrow_mut().clear(),
            Err(error) if !names.is_empty() => self
                .subagents
                .spawn_refusals
                .borrow_mut()
                .push((names, error.to_string())),
            Err(_) => {}
        }
        outcome
    }

    /// The error a wait gives when some of its ids are no child of this agent: every such id, the known
    /// ids, this agent's own children, and the refusal of up to two starts that named a missing id.
    fn missing_children_error(&self, missing: &[&str], known: &[&str]) -> String {
        let mut message = format!("unknown child {}", missing.join(", "));
        if !known.is_empty() {
            message.push_str(&format!("; known: {}", known.join(", ")));
        }
        let children: Vec<String> = self
            .subagents
            .children
            .snapshot()
            .into_iter()
            .filter(|row| row.parent.as_ref() == self.owner.as_ref())
            .map(|row| row.id.as_str().to_owned())
            .collect();
        if !children.is_empty() {
            message.push_str(&format!("; this agent's children: {}", children.join(", ")));
        }
        let refusals = self.subagents.spawn_refusals.borrow();
        for (name, refusal) in refusals
            .iter()
            .filter_map(|(names, refusal)| {
                names
                    .iter()
                    .find(|name| missing.contains(&name.as_str()))
                    .map(|name| (name, refusal))
            })
            .take(2)
        {
            message.push_str(&format!("; start of {name} was refused: {refusal}"));
        }
        message
    }

    async fn run_inner(
        &self,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
        call_id: &str,
    ) -> Result<AgentToolResult> {
        let cancel = signals.cancel;
        if self.subagents.delegation() == frank_types::Delegation::Off {
            bail!(
                "delegation off: this agent runs at delegation off and spawns no children (levels: off < swarm < delegate < orchestrate)"
            );
        }
        let mut params = TaskParams::deserialize(args)
            .map_err(|error| anyhow!("Invalid task arguments: {error}"))?;
        if params.mode.is_some() && params.wait.is_none() {
            bail!("task mode needs wait; mode only chooses how task wait returns");
        }
        if let Some(ids) = params.wait {
            if !params.tasks.is_empty() || ids.is_empty() {
                bail!("task wait needs child ids and cannot also spawn tasks");
            }
            let cap = self
                .cap
                .clone()
                .ok_or_else(|| anyhow!("task wait needs a result cap"))?;
            let host = self.subagents.source.current();
            let any = params.mode.unwrap_or(
                host
                    .settings()
                    .get::<TaskSettings>()
                    .wait_mode,
            ) == WaitMode::Any;
            let mut watch = self.subagents.children.settled_watch();
            let mut resolved = Vec::with_capacity(ids.len());
            for id in &ids {
                resolved.push(self.subagents.resolve(self.owner.as_ref(), id).await);
            }
            let ids = resolved;
            // A name this agent holds no child for fails the wait here, with every such name, before any mail
            // is taken or any child claimed.
            let mut known = Vec::new();
            let mut missing = Vec::new();
            for id in &ids {
                match self.subagents.children.addressed(self.owner.as_ref(), id)? {
                    Some(_) => known.push(id.as_str()),
                    None => missing.push(id.as_str()),
                }
            }
            if !missing.is_empty() {
                bail!("{}", self.missing_children_error(&missing, &known));
            }
            let progress_ms = host
                .settings()
                .get::<TaskSettings>()
                .progress_tick_ms;
            let mut tick = interval(progress_tick(progress_ms));
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // Only a lane has a mount: the root's own wait reads no mail.
            let mail = self.subagents.mount().map(|mount| {
                Arc::new(WaitMail {
                    hub: mount.hub,
                    agent: mount.agent,
                })
            });
            let mut arrivals = mail.as_ref().map(|mail| mail.arrivals());
            let stall_secs = host
                .settings()
                .get::<LanesSettings>()
                .stall_secs;
            let waited_since = agents::now_ms();
            // The newest message this call tried to hand over, and what to say of mail it could not.
            let mut tried = None;
            let mut stuck: Option<String> = None;
            loop {
                if cancel.is_cancelled() {
                    bail!("task wait cancelled");
                }
                // The unread mail goes back with the results. It is taken before any child is claimed,
                // so nothing is claimed while that await is pending.
                let mut handed = None;
                if self.claim_ready(any, &ids)
                    && let Some(mail) = &mail
                {
                    (handed, stuck) = self.take_mail(&cap, mail).await;
                }
                let claimed = if any {
                    let selection = self.subagents.claim_settled_of(self.owner.as_ref(), &ids)?;
                    if !selection.settled.is_empty() {
                        Some((selection.settled, selection.running))
                    } else if selection.running.is_empty() {
                        // Every selected child was delivered by an earlier wait: read them all
                        // again, as an all wait does. A child a completion notice delivered counts
                        // as settled in `claim_settled_of`, so it is not here.
                        self.subagents
                            .claim_selected(self.owner.as_ref(), &ids)?
                            .map(|results| (results, Vec::new()))
                    } else {
                        None
                    }
                } else {
                    self.subagents
                        .claim_selected(self.owner.as_ref(), &ids)?
                        .map(|results| (results, Vec::new()))
                };
                // A wait only reads a child stalled when nothing settled: the children that settled are
                // then claimed and returned, and each stalled one stays running, named, never cancelled.
                let stalled = if claimed.is_none() {
                    self.wait_notes(&ids, waited_since, stall_secs)
                } else {
                    Vec::new()
                };
                let claimed = match claimed {
                    None if !stalled.is_empty() => {
                        if handed.is_none()
                            && let Some(mail) = &mail
                        {
                            (handed, stuck) = self.take_mail(&cap, mail).await;
                        }
                        let selection =
                            self.subagents.claim_settled_of(self.owner.as_ref(), &ids)?;
                        Some((selection.settled, selection.running))
                    }
                    claimed => claimed,
                };
                if let Some((results, running)) = claimed {
                    let host = self.subagents.source.current();
                    let window = host.row_window(self.subagents.route.borrow().current().0);
                    let limits = host.app().tools.for_window(
                        window,
                        host.settings().tool_result_context_permille,
                        host.app().compaction.chars_per_token,
                    );
                    let reports = results
                        .iter()
                        .map(|result| wait_envelope(result, limits))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let mut after: Vec<String> = handed.into_iter().collect();
                    if !running.is_empty() {
                        after.push(format!(
                            "Still running: {}. Call task wait again to read them as they settle.{}",
                            running.join(", "),
                            slots_line(self.subagents.lane_spawner())
                        ));
                    }
                    after.extend(
                        stalled
                            .iter()
                            .filter(|(id, _, _)| running.contains(id))
                            .map(|(_, _, note)| note.clone()),
                    );
                    after.extend(stuck);
                    after.extend(unrun_sentence(signals));
                    let mut after = after.join("\n\n");
                    if !reports.is_empty() && !after.is_empty() {
                        after.insert_str(0, "\n\n");
                    }
                    let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
                    let text = cap.reports(&reports, &ids, &after);
                    return Ok(AgentToolResult {
                        content: vec![UserContent::Text(TextContent { text })],
                        details: Some(serde_json::to_value(TaskDetails { results, running })?),
                        is_error: false,
                        terminate: false,
                    });
                }
                // Another call took the children while this one took the mail, which is marked read now.
                if let Some(handed) = handed {
                    let mut text = format!(
                        "{handed}\n\n{}",
                        self.steered_text(&ids, MESSAGE_ENDED_WAIT)
                    );
                    if let Some(sentence) = unrun_sentence(signals) {
                        text.push_str("\n\n");
                        text.push_str(&sentence);
                    }
                    return Ok(text_result(text));
                }
                if let Some(mail) = &mail {
                    // A peek: the mail is marked read only once its result text is saved.
                    let envelopes = mail
                        .hub
                        .peek_inbox(&mail.agent, None, None)
                        .await
                        .map_err(anyhow::Error::msg)?;
                    let newest = envelopes.last().map(|envelope| envelope.seq);
                    // Mail that ends no wait stays unread here, and goes back when something ends it.
                    if newest.is_some() && newest != tried && ends_wait(mail).await? {
                        tried = newest;
                        let mut after = self.steered_text(&ids, MESSAGE_ENDED_WAIT);
                        after.extend(
                            unrun_sentence(signals).map(|sentence| format!("\n\n{sentence}")),
                        );
                        match cap
                            .hand_over_mail(&mail.hub, &mail.agent, &envelopes, &after)
                            .await
                        {
                            Ok(Some(text)) => {
                                self.unsaved.set(None);
                                return Ok(text_result(text));
                            }
                            // Another reader took the mail the peek saw: this wait goes on as if the peek found none.
                            Ok(None) => {}
                            Err(error) => {
                                let why = unsaved_line(envelopes.len(), &error);
                                if self.unsaved.replace(newest) != newest {
                                    return Ok(text_result(format!(
                                        "{why} The next `task wait` tries once more and, if that fails too, waits for the children.\n{after}"
                                    )));
                                }
                                stuck = Some(format!(
                                    "{why} It failed on the same mail before, so this wait did not end for it."
                                ));
                            }
                        }
                    }
                }
                // The card shows every child's row as it stands: each wake (a settle or a tick)
                // re-emits it, so a running row's spinner and elapsed seconds move.
                let rows = ids
                    .iter()
                    .enumerate()
                    .filter_map(|(index, id)| {
                        self.subagents
                            .children
                            .row(id)
                            .map(|row| waiting_result(index, &row))
                    })
                    .collect();
                on_update(wait_update(rows));
                tokio::select! {
                    () = cancel.cancelled() => bail!("task wait cancelled"),
                    () = signals.steer.cancelled() => {
                        let unrun = signals.unrun_notice();
                        let mut text =
                            self.steered_text(&ids, unrun.as_deref().unwrap_or(MESSAGE_ENDED_WAIT));
                        if let Some(stuck) = stuck {
                            text = format!("{stuck}\n{text}");
                        }
                        return Ok(text_result(text));
                    }
                    changed = watch.changed() => if changed.is_err() { bail!("child registry closed"); },
                    () = arrival(arrivals.as_mut()) => {}
                    _ = tick.tick() => {}
                }
            }
        }
        if params.tasks.is_empty() {
            bail!("task needs at least one item in tasks");
        }
        let host = self.subagents.source.current();
        let (disk_seats, task_now) = Arc::clone(&host).task_check_inputs().await;
        let dispatch = params.dispatch.unwrap_or(task_now.dispatch);
        // A window of 0 counts as 1, as `task.progressTickMs` does; the call's `concurrency` wins over
        // `task.streamConcurrency`, clamped to at least 1.
        let stream_window = params
            .concurrency
            .map(|value| value.max(1) as usize)
            .unwrap_or_else(|| task_now.stream_concurrency.max(1) as usize);
        let presets = &task_now.presets;
        let total = params.tasks.len();
        // One slot per original item, in original order: a refused item keeps its slot (row k is item k, `lane: null`).
        let mut slot_refused: Vec<Option<String>> = vec![None; total];
        // Each item's child directory, resolved once here and parallel to the items; empty for a refused slot.
        let mut dirs: Vec<PathBuf> = vec![PathBuf::new(); total];
        // Whether the item's model came from its preset: the model refusal below names the preset
        // only then, because an item's own `model` is a free string its schema never checks.
        let mut model_from_preset: Vec<Option<String>> = vec![None; total];
        // Whether the item named its own `model` (not one its preset filled): `task.allowModelOverride`
        // decides those items only.
        let mut model_own: Vec<bool> = vec![false; total];
        // The preset that filled the item's reviewer list, when the item named none of its own.
        let mut reviewers_from_preset: Vec<Option<String>> = vec![None; total];
        // What a started verifier's caller is told about a build that is not there yet, by item.
        let mut build_notes: Vec<(usize, String)> = Vec::new();
        let seats: Vec<String> = disk_seats.seats.iter().map(|seat| seat.name.clone()).collect();
        let review_panel = task_now.review_panel(&host.settings().get::<LanesSettings>().review_seat);
        let caller = caller_panel(self.subagents.brief_text().as_deref(), review_panel);
        let relayed = &caller.models;
        let reader_roles = &host.settings().get::<ToolsSettings>().reader_roles;
        let defaults = host
            .resolve_tool_names(&host.settings().default_tools)
            .map_err(|error| anyhow!("defaultTools does not resolve: {error:#}"))?;
        let ceiling = self.subagents.ceiling();
        // Whether each item's child writes, worked out here once; every later step reads it.
        // Each item's child host: the caller's, or the setup the item names. It is built inside the loop below, before the
        // item's brief renders, so every render reads the playbooks of the host its child runs on. A load error is kept and
        // applied where the item's child would start.
        let mut child_hosts: Vec<Arc<dyn SpawnHost>> = vec![Arc::clone(&host); total];
        let mut build_errors: Vec<Option<String>> = vec![None; total];
        let mut loaded: Vec<(PathBuf, Option<String>, Arc<dyn SpawnHost>)> = Vec::new();
        let mut scopes = vec![brief_check::Scope::Writer; total];
        for index in 0..params.tasks.len() {
            let mut item = params.tasks[index].clone();
            caller.drop_stale(&mut item, super::panel_bind::member_down(&self.subagents));
            // The seat the item runs once its preset has filled it.
            let runs = item.clone().with_preset(presets).map_or_else(|_| agent_of(&item), |filled| agent_of(&filled));
            let runs = disk_seats.seats.iter().find(|seat| seat.name == runs);
            scopes[index] = brief_check::seat_scope(host.catalog(), runs, &defaults, reader_roles, ceiling.as_deref());
            if non_empty(item.effort.as_deref()).is_none() && let Some(model) = non_empty(item.model.as_deref()) && let Some(level) = relayed_level(relayed, model) { item.effort = Some(level); }
            // An item whose folder does not place is refused below, so it needs no host here.
            let placed = cwd_of(&item, host.cwd());
            if let Ok(dir) = &placed {
                let profile = non_empty(item.profile.as_deref()).map(str::to_owned);
                if let Some((_, _, child)) = loaded.iter().find(|(known, name, _)| known == dir && *name == profile) {
                    child_hosts[index] = Arc::clone(child);
                } else {
                    match Arc::clone(&host).for_child(dir.clone(), profile.clone()).await {
                        Ok(child) => {
                            loaded.push((dir.to_path_buf(), profile, Arc::clone(&child)));
                            child_hosts[index] = child;
                        }
                        Err(error) => build_errors[index] = Some(format!("{error:#}")),
                    }
                }
            }
            let refusal = if self.subagents.lands_children {
                None
            } else {
                let agent = agent_of(&item);
                let seat = disk_seats.seats.iter().find(|seat| seat.name == agent);
                let can_spawn = super::preset_playbook::seat_can_spawn(
                    host.catalog(),
                    seat,
                    &defaults,
                    reader_roles,
                    self.depth + 1,
                    self.subagents.max_depth,
                );
                let mut brief = brief_text(
                    &item,
                    sender_playbooks(&*host, &*child_hosts[index], &item),
                    child_hosts[index].project_lookup(),
                    host.cwd(),
                    Some(&host.agent_dir().join(BRIEFS)),
                    host.seed(),
                    &brief_globals(&*host, &*child_hosts[index]),
                    super::preset_playbook::default_playbook(&agent, &task_now),
                )
                .map_or_else(|_| String::new(), |brief| brief.text);
                let research = research_for(
                    scopes[index],
                    can_spawn,
                    self.checks_brief,
                    &task_now,
                    host.agent_dir(),
                    host.seed(),
                    host.settings().get::<FactorySettings>().enabled,
                )
                .ok()
                .flatten();
                let writer = scopes[index] == brief_check::Scope::Writer;
                let seat_default = seat.and_then(|seat| seat.spec.deliverable.as_deref());
                let named = placed.as_ref().is_ok_and(|dir| spawn_facts::brief_lines(&mut brief, research, &item, seat_default, writer, dir).is_ok());
                if !named {
                    brief.clear();
                }
                let delegable = item
                    .solution_space
                    .as_deref()
                    .filter(|scope| !scope.trim().is_empty());
                let brief = child_text(brief, delegable);
                lane_model_refusal(&item, &brief, relayed, &seats)
            };
            if let Some(error) = refusal {
                slot_refused[index] = Some(format!("item {}: {error}", index + 1));
                continue;
            }
            // A lane only relays models: under a default panel its `reviewers` list is no choice, so the child follows the live panel.
            if !self.subagents.lands_children && !caller.chosen { item.reviewers = None; }
            let model_blank = item
                .model
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .is_none();
            let preset = item.preset.clone();
            let own_reviewers = item.reviewers.is_some();
            match item.with_preset(presets) {
                Ok(item) => match super::preset_playbook::preset_playbook_refusal(&item, presets, &task_now, &*host, &*child_hosts[index]) {
                    Ok(()) => {
                        let agent = agent_of(&item);
                        let confined = item.machine.is_none()
                            && disk_seats.seats.iter().any(|seat| {
                                seat.name == agent
                                    && writes_only_run_dir(&seat.name, seat.tool_scopes.contains_key("write"))
                            });
                        let chat_cwd = host.cwd().to_path_buf();
                        let verifies = agent == VERIFIER_SEAT;
                        let context = params.context.clone();
                        let fetch_limit = std::time::Duration::from_secs(u64::from(task_now.claim_push_timeout_secs));
                        let machines = machine_names(host.settings());
                        // Both checks read the disk and run git, so they leave the loop thread.
                        let (item, placed) = tokio::task::spawn_blocking(move || {
                            let placed = cwd_of(&item, &chat_cwd).map(|dir| {
                                let unwritable = confined.then(|| unwritable_target(&item, &dir)).flatten();
                                let missing = verifies.then(|| missing_inputs(&item, context.as_deref(), &dir, &machines, fetch_limit)).flatten();
                                (dir, unwritable, missing)
                            });
                            (item, placed)
                        })
                        .await
                        .map_err(|error| anyhow!("task refused, no child spawned. run directory check failed: {error}"))?;
                        match placed {
                            Ok((dir, unwritable, missing)) => {
                                if let Some(path) = unwritable {
                                    let own_worktree = if item.shared && !item.isolated { "under" } else { "its own worktree of" };
                                    slot_refused[index] = Some(format!(
                                        "item {}: # Target names {path}, but this implementer can write only {own_worktree} {dir}; set cwd to the checkout that holds it (or shared/repo so it runs there), or keep scratch files inside {dir}",
                                        index + 1,
                                        dir = dir.display(),
                                    ));
                                    continue;
                                }
                                match missing {
                                    Some(MissingInput::Refuse(why)) => {
                                        slot_refused[index] = Some(format!("item {} ({}): {why}", index + 1, label_of(&item)));
                                        continue;
                                    }
                                    Some(MissingInput::Note(why)) => build_notes.push((index, format!("{}: {why}", label_of(&item)))),
                                    None => {}
                                }
                                if !own_reviewers && item.reviewers.is_some() { reviewers_from_preset[index] = preset.clone(); }
                                if model_blank { model_from_preset[index] = preset.clone(); }
                                model_own[index] = !model_blank;
                                dirs[index] = dir;
                                params.tasks[index] = item;
                            }
                            Err(error) => slot_refused[index] = Some(format!("item {}: {error}", index + 1)),
                        }
                    }
                    Err(error) => slot_refused[index] = Some(format!("item {}: {error}", index + 1)),
                },
                Err(error) => slot_refused[index] = Some(format!("item {}: {error}", index + 1)),
            }
        }
        // The derived label for each item, computed now but materialized onto `item.name`
        // only after every brief render below has run: `form()` feeds `item.name` into the
        // skeleton's name slot, so writing it here would put the derived label in the
        // delivered brief where the refusal-scan brief (rendered before this point) had the
        // caller's explicit name only. Carrying it separately keeps `BriefParts.name`
        // explicit-only while allocate/hub/ChildResult below still use the derived label.
        let derived_names: Vec<Option<String>> = params
            .tasks
            .iter()
            .map(|item| {
                if item.name.as_deref().is_some_and(|name| !name.is_empty()) {
                    None
                } else {
                    derived_label_of(item)
                }
            })
            .collect();
        // Whether each item's label is the caller's explicit name, taken now, before the
        // derived names are materialized onto `item.name` below: allocate carries it on the
        // row so the cheap-label gate fires only for a name the caller wrote.
        let mut explicit_labels: Vec<bool> = params.tasks.iter().map(label_explicit).collect();
        let mut ready: Vec<usize> = (0..total).filter(|index| slot_refused[*index].is_none()).collect();
        let (mut ready_items, mut ready_dirs): (Vec<TaskItem>, Vec<PathBuf>) = ready.iter().map(|index| (params.tasks[*index].clone(), dirs[*index].clone())).unzip();
        self.subagents.count_serial_launch(&ready_items, host.settings())?;
        let limit = host.settings().get::<TaskSettings>().inline_max_bytes;
        let brief_check = host.settings().get::<TaskSettings>().brief_check;
        let review_seat = &host.settings().get::<LanesSettings>().review_seat;
        if let [item] = params.tasks.as_slice() && slot_refused[0].is_none()
            && self.checks_brief
            && brief_check
            && limit != 0
            && !reviews_or_verifies(&agent_of(item), review_seat)
        {
            let bytes: usize = [
                &item.task,
                &item.goal,
                &item.target,
                &item.change,
                &item.acceptance,
            ]
            .into_iter()
            .map(|text| text.as_deref().map_or(0, |text| text.trim().len()))
            .sum();
            if bytes > 0 && bytes <= limit {
                bail!(
                    "task: this job is one small thing ({bytes} bytes, task.inlineMaxBytes is {limit}): do it inline in this turn. No lane was started."
                );
            }
        }
        let mut notes = Vec::new();
        let mut holds: Vec<Vec<PairHold>> = (0..total).map(|_| Vec::new()).collect();
        // Set when the check bound the items, so the launch takes the models it checked, not a fresh bind.
        let mut bound_at_check = false;
        if self.checks_brief {
            let host = self.subagents.source.current();
            let task = host.settings().get::<TaskSettings>();
            if task.brief_check {
                // The Acceptance path check reads each run directory, as it always has. The Target check reads the
                // item's repo when it names one and git answers there, else the run directory.
                let run_dirs = ready_dirs.clone();
                let targets: Vec<PathBuf> = ready_items
                    .iter()
                    .zip(&ready_dirs)
                    .map(|(item, dir)| repo_dir(item).unwrap_or(dir.as_path()).to_path_buf())
                    .collect();
                let tracked = tokio::task::spawn_blocking(move || tracked_listings(&run_dirs, &targets)).await;
                let (tracked, repo_tracked) = match tracked {
                    Ok(tracked) => tracked,
                    Err(error) => bail!(
                        "task refused, no child spawned. tracked-file check failed: {error}"
                    ),
                };
                let ready_scopes: Vec<_> = ready.iter().map(|index| scopes[*index]).collect();
                let (found, brief_notes, mut found_holds, checked) = self
                    .brief_problems(ready_items, &*host, &child_hosts, &disk_seats, &task_now, tracked, repo_tracked, ready_dirs, ready_scopes, ready.clone(), relayed)
                    .await.map_err(anyhow::Error::msg)?;
                notes = brief_notes;
                bound_at_check = true;
                for (position, lines) in found.into_iter().enumerate() {
                    let index = ready[position];
                    if lines.is_empty() { holds[index] = std::mem::take(&mut found_holds[position]); params.tasks[index] = checked[position].clone(); } else { slot_refused[index] = Some(lines.join("\n")); }
                }
            } else if task.repeat_check() {
                let ready_scopes: Vec<_> = ready.iter().map(|index| scopes[*index]).collect();
                let lines = self
                    .repeat_only(&ready_items, &*host, &child_hosts, &ready_scopes, &task, &ready_dirs, &ready)
                    .await
                    .map_err(anyhow::Error::msg)?;
                for (position, line) in lines {
                    slot_refused[ready[position]] = Some(line);
                }
            }
        }
        ready.retain(|index| slot_refused[*index].is_none());
        ready_items = ready.iter().map(|index| params.tasks[*index].clone()).collect::<Vec<TaskItem>>();
        ready_dirs = ready.iter().map(|index| dirs[*index].clone()).collect::<Vec<PathBuf>>();
        if !bound_at_check && let Some(panel) = PanelBinding::of(&self.subagents, relayed, self.owner.as_ref(), &task_now) {
            let copy = HostCopy::of(&*self.subagents.source.current());
            let named = super::panel_bind::named_reviewer_models(&copy.settings.get::<LanesSettings>().review_seat, &ready_items);
            let playbooks: Vec<ItemPlaybooks> = ready.iter().zip(&ready_items).map(|(&index, item)| ItemPlaybooks::of(&*host, &*child_hosts[index], item)).collect();
            ready_items = tokio::task::spawn_blocking(move || {
                let playbooks: Vec<&ItemPlaybooks> = playbooks.iter().collect();
                panel.bind(&copy, &mut ready_items, &ready_dirs, &named, &playbooks);
                ready_items
            })
            .await
            .map_err(|error| anyhow!("task refused, no child spawned. panel binding failed: {error}"))?;
        }
        for (index, item) in ready.iter().zip(ready_items) { params.tasks[*index] = item; }
        {
            let host = self.subagents.source.current();
            let allow_override = task_now.allow_model_override;
            for (index, (((item, model_from_preset), own), reviewers_preset)) in params
                .tasks
                .iter()
                .zip(&model_from_preset)
                .zip(&model_own)
                .zip(&reviewers_from_preset)
                .enumerate()
            {
                if slot_refused[index].is_some() { continue; }
                if *own && !allow_override {
                    let seat_name = agent_of(item);
                    let role_model = disk_seats
                        .seats
                        .iter()
                        .find(|seat| seat.name == seat_name)
                        .and_then(|seat| {
                            self.subagents
                                .launch_models(&*host, seat)
                                .into_iter()
                                .next()
                        })
                        .unwrap_or_else(|| "no role model: unknown seat".to_owned());
                    slot_refused[index] = Some(format!("item {} ({}): model overrides are off (task.allowModelOverride = false): the seat's role row decides. Seat {seat_name} runs {role_model} from its role row; drop the item's model field, or set task.allowModelOverride = true.", index + 1, label_of(item)));
                    continue;
                }
                if let Err(error) = model_of(item, &*host) {
                    slot_refused[index] = Some(format!("item {} ({}): {}", index + 1, label_of(item), match model_from_preset { Some(name) => format!("preset \"{name}\": {error}"), None => error }));
                    continue;
                }
                if let Err(error) = models_refusal(item, &*host, &seats) { slot_refused[index] = Some(format!("item {} ({}): {error}", index + 1, label_of(item))); continue; }
                let reviewers = reviewers_of(item, if caller.chosen { relayed } else { task_now.review_panel(review_seat) });
                if let Err(error) =
                    reviewers_refusal(&reviewers, &*host, reviewers_preset.as_deref())
                {
                    slot_refused[index] = Some(format!("item {} ({}): {error}", index + 1, label_of(item)));
                }
            }
        }
        // A setup that fails to load refuses an item that names it; for one that names none the caller's host stays and the
        // error is noted. The host was built in the loop above, so the error is only applied here, as before.
        for index in 0..total {
            if slot_refused[index].is_some() { continue; }
            let Some(error) = build_errors[index].take() else { continue };
            if non_empty(params.tasks[index].profile.as_deref()).is_some() {
                slot_refused[index] = Some(format!("item {} ({}): {error}", index + 1, label_of(&params.tasks[index])));
            } else {
                notes.push(format!("item {} ({}): its child runs on the caller's setup: {error}", index + 1, label_of(&params.tasks[index])));
            }
        }
        notes.extend(build_notes.into_iter().filter(|(index, _)| slot_refused[*index].is_none()).map(|(_, note)| note));
        if slot_refused.iter().all(|reason| reason.is_some()) {
            bail!(
                "task refused, no child spawned. Fix each line and call task again:\n{}",
                slot_refused.iter().flatten().cloned().collect::<Vec<_>>().join("\n")
            );
        }
        // Every brief render above (the refusal scan, the brief check and the panel bind)
        // has run with the caller's explicit names only; materialize the derived labels now
        // so allocation, the hub and `start_child`'s brief render read the same label.
        // The delivered `start_child` render therefore sees the derived name in the skeleton
        // slot for a named item, exactly as the materialize-before-render shape did.
        for (item, derived) in params.tasks.iter_mut().zip(&derived_names) {
            if item.name.as_deref().is_none_or(|name| name.is_empty())
                && let Some(derived) = derived
            {
                item.name = Some(derived.clone());
            }
        }
        // An unnamed reviewer or verifier on a `task.cheapReviewers` model gets the hyphenated
        // `cheap-review-` label, so `ChildRow.label`, `is_cheap_label` and `lane_runs.label` all
        // mark it cheap. A caller's explicit name (`explicit_labels`) is left unchanged.
        if !task_now.cheap_reviewers.is_empty() {
            let label_host = self.subagents.source.current();
            let workers = self.subagents.workers_line(&disk_seats);
            for index in 0..total {
                if slot_refused[index].is_some() || explicit_labels[index] {
                    continue;
                }
                let item = &mut params.tasks[index];
                let agent = agent_of(item);
                if !reviews_or_verifies(&agent, review_seat) {
                    continue;
                }
                let visual = [&item.task, &item.goal, &item.target, &item.change, &item.acceptance]
                    .into_iter()
                    .flatten()
                    .any(|text| brief_check::surface_is_visual(text));
                let model = launch_model(
                    &self.subagents,
                    item,
                    &*label_host,
                    workers.as_ref().and_then(|line| line.model(&agent)),
                    disk_seats.seats.iter().find(|seat| seat.name == agent),
                    visual,
                );
                if model.as_deref().is_some_and(|model| {
                    super::brief_check_rows::model_is_cheap(model, &task_now.cheap_reviewers)
                }) {
                    item.name = Some(format!("cheap-review-{}", label_of(item)));
                    explicit_labels[index] = true;
                }
            }
        }
        // A verifier's commit check runs git, so every verifier item's runs on one blocking thread, before any
        // child is allocated. Scan the rendered goal before `brief_lines` adds the checkout path: a hex
        // directory name is not a named commit. `start_child` refuses a brief that does not render.
        let mut verifiers: Vec<(usize, PathBuf, TaskItem, String)> = Vec::new();
        for (index, item) in params.tasks.iter().enumerate() {
            let agent = agent_of(item);
            if slot_refused[index].is_some() || agent != VERIFIER_SEAT { continue; }
            let host = self.subagents.source.current();
            let Ok(brief) = brief_text(
                item,
                sender_playbooks(&*host, &*child_hosts[index], item),
                child_hosts[index].project_lookup(),
                host.cwd(),
                Some(&host.agent_dir().join(BRIEFS)),
                host.seed(),
                &brief_globals(&*host, &*child_hosts[index]),
                super::preset_playbook::default_playbook(&agent, &task_now),
            ) else { continue };
            verifiers.push((index, dirs[index].clone(), item.clone(), brief.text));
        }
        let mut heads: Vec<Option<VerifierHead>> = (0..total).map(|_| None).collect();
        if !verifiers.is_empty() {
            heads = tokio::task::spawn_blocking(move || {
                for (index, dir, item, text) in verifiers {
                    heads[index] = Some(verifier_head(&item, &dir, &text));
                }
                heads
            })
            .await
            .map_err(|error| anyhow!("task refused, no child spawned. verifier commit check failed: {error}"))?;
        }
        // A cancel can land while a check above runs off the loop; a cancelled call starts nothing.
        if cancel.is_cancelled() {
            bail!("task cancelled, no child spawned");
        }
        // An item's holds are written in the loop below, only after that item's child starts, so an item
        // lane admission refuses (lane: null) pins no pair. The hold waits until the model and reviewers
        // refusals above have also passed.
        let children = &self.subagents.children;
        // The hub is shared by every chat and lane of this directory, so an id another one holds, or the root's,
        // is taken too.
        if let Some(hub) = &self.hub {
            children.seed(hub.ids().into_iter().chain([hub.root()]));
        }
        let handles: Vec<_> = params
            .tasks
            .iter()
            .zip(&explicit_labels)
            .map(|(item, explicit)| {
                children.allocate(self.owner.as_ref(), &label_of(item), *explicit)
            })
            .collect();
        if let Some(hub) = &self.hub {
            // In a lane `owner` is unset and the mount holds the lead's own hub id.
            let caller = self.subagents.mount().map_or_else(|| hub.root(), |mount| mount.agent);
            let parent = self.owner.as_ref().map_or(caller.as_str(), ChildId::as_str);
            let unread = |id: &str, error: String| eprintln!("frank: hub agent {id} may read earlier mail: {error}");
            let mut skips = Vec::new();
            for (item, handle) in params.tasks.iter().zip(&handles) {
                let id = handle.id.as_str();
                // Read before the agent can be sent to, so no mail meant for it is skipped.
                match hub.newest(id) {
                    Ok(0) => {}
                    Ok(upto) => skips.push((id.to_owned(), upto)),
                    Err(error) => unread(id, error),
                }
                hub.open_agent(id, Some(parent), &label_of(item));
            }
            if !skips.is_empty() {
                // The cursor writes sync, so they run on the blocking pool, and no child starts
                // until they are done. A cancel drops this future there, and the guard settles
                // the children it allocated.
                let mut unstarted = Unstarted {
                    tool: self,
                    hub,
                    results: params
                        .tasks
                        .iter()
                        .zip(&handles)
                        .enumerate()
                        .map(|(index, (item, handle))| new_child_result(index, handle.id.clone(), item, agent_of(item)))
                        .collect(),
                };
                let skipping = Arc::clone(hub);
                let skipped = tokio::task::spawn_blocking(move || {
                    for (id, upto) in skips {
                        if let Err(error) = skipping.skip_backlog(&id, upto) {
                            unread(&id, error);
                        }
                    }
                })
                .await;
                unstarted.results.clear();
                if let Err(error) = skipped {
                    eprintln!("frank: new hub agents may read earlier mail: {error}");
                }
            }
        }
        let progress: Progress = Rc::new(Card {
            rows: RefCell::new(
                params
                    .tasks
                    .iter()
                    .zip(&handles)
                    .enumerate()
                    .map(|(index, (item, handle))| ChildProgress {
                        result: new_child_result(index, handle.id.clone(), item, agent_of(item)),
                        last_tool: None,
                    })
                    .collect(),
            ),
            look: Rc::clone(&self.subagents.look),
        });
        let batch_started = Instant::now();
        let write_mark = self.subagents.lane_spawner().map_or(0, |spawner| spawner.write_mark());
        let mut started = Vec::new();
        let mut spawned_lanes: Vec<(String, String)> = Vec::new();
        let mut fact_writes = Vec::with_capacity(params.tasks.len());
        let mut refused: Vec<(String, LaneSpawnError)> = Vec::new();
        let context = params.context.clone().filter(|value| !value.is_empty());
        let stream = dispatch == DispatchMode::Stream;
        // Items `stream` dispatch holds back until a running child of this call settles; empty in
        // `batch` mode, where every ready item starts at once as before.
        let mut stream_queue: VecDeque<LaunchItem> = VecDeque::new();
        let mut stream_active: Vec<ChildId> = Vec::new();
        for (index, (((item, handle), dir), explicit)) in
            params.tasks.into_iter().zip(handles).zip(dirs).zip(explicit_labels).enumerate()
        {
            let call = LaunchItem {
                index,
                item,
                handle,
                dir,
                explicit,
                scope: scopes[index],
                child_host: Arc::clone(&child_hosts[index]),
                head: heads[index].take(),
                // `holds` is empty when the brief check did not run, and parallel to the items when it did.
                holds: std::mem::take(&mut holds[index]),
                refused: slot_refused[index].clone(),
            };
            if stream && call.refused.is_none() && stream_active.len() >= stream_window {
                stream_queue.push_back(call);
                continue;
            }
            let id = call.handle.id.clone();
            if self.launch_one(
                call,
                context.as_deref(),
                &disk_seats,
                &task_now,
                &progress,
                &mut notes,
                &mut started,
                &mut refused,
                &mut spawned_lanes,
                &mut fact_writes,
            ) {
                stream_active.push(id);
            }
        }
        // The spawns above answered their ids before their rows were stored. A failed reservation write settles the lane
        // Failed, unrun; after a later failed write the lane stays started, and a refusal would launch it twice.
        if let Some(spawner) = self.subagents.lane_spawner() {
            for (id, lane) in &spawned_lanes {
                if let Err(message) = spawner.persisted(write_mark, std::slice::from_ref(lane)).await {
                    let unrun = super::revive::never_ran(spawner.as_ref(), lane).await;
                    if unrun && let Some(row) = started.iter_mut().find(|row| row["lane"] == lane.as_str()) { row["lane"] = json!(null); }
                    notes.push(if unrun { format!("{id}: lane {lane} failed to launch and never ran: {message}; spawn it again once the lane store can be written") } else { format!("{id}: lane {lane} was started, but {message}; its result arrives as usual, so do not spawn it again") });
                }
            }
        }
        host.print_warnings(&spawn_facts::write_batch(fact_writes).await);
        let ticker = self.clone();
        let ticker_progress = Rc::clone(&progress);
        let spawner = self.subagents.lane_spawner();
        let ticker_call = call_id.to_owned();
        tokio::task::spawn_local(async move {
            ticker
                .tick_batch(ticker_progress, spawner, ticker_call, batch_started)
                .await;
        });
        if !stream_queue.is_empty() {
            let queued_ids: Vec<String> = stream_queue
                .iter()
                .map(|item| item.handle.id.as_str().to_owned())
                .collect();
            notes.push(format!(
                "stream dispatch (concurrency {stream_window}): {} item(s) queued to start as running children settle: {}",
                stream_queue.len(),
                queued_ids.join(", "),
            ));
            let tool = self.clone();
            let stream_progress = Rc::clone(&progress);
            let stream_seats = Arc::clone(&disk_seats);
            let stream_task = task_now.clone();
            tokio::task::spawn_local(async move {
                tool.stream_spawner(
                    stream_queue,
                    stream_window,
                    stream_active,
                    context,
                    write_mark,
                    stream_progress,
                    stream_seats,
                    stream_task,
                )
                .await;
            });
        }
        notes.extend(
            self.subagents
                .workers_line(&disk_seats)
                .map(|line| line.dropped)
                .unwrap_or_default(),
        );
        let text = spawn_text(&started, &refused, total, &notes);
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: Some(
                json!({"children": started, "results": progress.rows.borrow().iter().map(|row| &row.result).collect::<Vec<_>>() }),
            ),
            is_error: false,
            terminate: false,
        })
    }

    /// Starts one item of a `task` call and returns whether a child lane started. A refused item
    /// settles failed in its slot without a lane. On success the child's holds, spawn facts and
    /// progress row are recorded and the local `run_child` task follows its lane to the settle
    /// that registers the result in `self.subagents.children`, waking `task wait` and the
    /// completion notice exactly as in batch mode. `started` and `refused` collect what the
    /// call's tool result names.
    #[allow(clippy::too_many_arguments)]
    fn launch_one(
        &self,
        call: LaunchItem,
        context: Option<&str>,
        disk_seats: &Arc<Seats>,
        task_now: &TaskSettings,
        progress: &Progress,
        notes: &mut Vec<String>,
        started: &mut Vec<serde_json::Value>,
        refused: &mut Vec<(String, LaneSpawnError)>,
        spawned_lanes: &mut Vec<(String, String)>,
        fact_writes: &mut Vec<spawn_facts::Pending>,
    ) -> bool {
        let LaunchItem {
            index,
            item,
            handle,
            dir,
            explicit,
            scope,
            child_host,
            head,
            holds,
            refused: slot_refused,
        } = call;
        let id = handle.id.clone();
        let attempt = slot_refused.map_or_else(
            || {
                self.start_child(
                    &item,
                    &handle,
                    context,
                    &dir,
                    scope,
                    disk_seats,
                    task_now,
                    &*child_host,
                    explicit,
                    head,
                    notes,
                )
            },
            |reason| Err(LaneSpawnError::Failed(reason)),
        );
        match attempt {
            Ok((spawned, goal, write)) => {
                self.subagents.children.mark_started(&id);
                hold_scripted_pairs(&holds);
                let lane = spawned.lane.clone();
                spawned_lanes.push((id.as_str().to_owned(), lane.clone()));
                let agent = agent_of(&item);
                let seat_default = disk_seats
                    .seats
                    .iter()
                    .find(|seat| seat.name == agent)
                    .and_then(|seat| seat.spec.deliverable.as_deref());
                fact_writes.push(spawn_facts::pending(
                    self.subagents.source.as_ref(),
                    &lane,
                    &item,
                    seat_default,
                    write,
                    &dir,
                ));
                progress.rows.borrow_mut()[index].result.lane = Some(lane.clone());
                progress.rows.borrow_mut()[index].result.brief = Some(goal.clone());
                started.push(json!({"id": id.as_str(), "lane": lane, "placed": spawned.placed}));
                let tool = self.clone();
                let progress = Rc::clone(progress);
                let call_seats = Arc::clone(disk_seats);
                tokio::task::spawn_local(async move {
                    let token = handle.cancel.clone();
                    let result = tool
                        .run_child(ChildCall {
                            index,
                            item: &item,
                            handle,
                            goal: &goal,
                            lane: &lane,
                            cancel: &token,
                            progress: &progress,
                            seats: call_seats,
                            child_host,
                        })
                        .await;
                    tool.subagents.note_end(&result);
                    tool.subagents.children.settle(&result.id, result.clone());
                    if let Some(hub) = &tool.hub {
                        park(hub, &result.id);
                    }
                });
                true
            }
            Err(error) => {
                let result = settle(
                    progress,
                    index,
                    failed(error.message().to_owned()),
                    Instant::now(),
                );
                self.subagents.note_end(&result);
                self.subagents.children.settle(&id, result);
                if let Some(hub) = &self.hub {
                    park(hub, &id);
                }
                started.push(json!({"id": id.as_str(), "lane": null, "placed": null}));
                refused.push((id.as_str().to_owned(), error));
                false
            }
        }
    }

    /// Settles an allocated child whose handle was cancelled before its lane started, as the
    /// `Unstarted` guard does when a call drops its unstarted children.
    fn cancel_unstarted(&self, call: LaunchItem, progress: &Progress) {
        let result = settle(
            progress,
            call.index,
            failed("the task call was cancelled before this child started".to_owned()),
            Instant::now(),
        );
        self.subagents.note_end(&result);
        self.subagents.children.settle(&call.handle.id, result);
        if let Some(hub) = &self.hub {
            park(hub, &call.handle.id);
        }
    }

    /// The windowed spawner of a `stream` dispatch call: starts the queued items as the running
    /// children of this call settle, keeping at most `window` lanes running at once. It runs after
    /// the tool call returns; every child it starts settles into the same registry and completion
    /// notice path as a batch child, so `agent://<id>`, `task wait` and the result notice are
    /// unchanged.
    #[allow(clippy::too_many_arguments)]
    async fn stream_spawner(
        &self,
        mut queue: VecDeque<LaunchItem>,
        window: usize,
        mut active: Vec<ChildId>,
        context: Option<String>,
        write_mark: u64,
        progress: Progress,
        disk_seats: Arc<Seats>,
        task_now: TaskSettings,
    ) {
        let children = Arc::clone(&self.subagents.children);
        let mut watch = children.settled_watch();
        while !queue.is_empty() {
            active.retain(|id| {
                children
                    .row(id.as_str())
                    .is_some_and(|row| row.phase.result().is_none())
            });
            while let Some(call) = queue.pop_front_if(|item| item.handle.cancel.is_cancelled()) {
                self.cancel_unstarted(call, &progress);
            }
            let Some(front) = queue.front() else { break };
            if active.len() >= window {
                tokio::select! {
                    changed = watch.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    () = front.handle.cancel.cancelled() => {}
                }
                continue;
            }
            let Some(call) = queue.pop_front() else { break };
            let id = call.handle.id.clone();
            let mut notes = Vec::new();
            let mut started = Vec::new();
            let mut refused = Vec::new();
            let mut spawned_lanes = Vec::new();
            let mut fact_writes = Vec::new();
            let launched = self.launch_one(
                call,
                context.as_deref(),
                &disk_seats,
                &task_now,
                &progress,
                &mut notes,
                &mut started,
                &mut refused,
                &mut spawned_lanes,
                &mut fact_writes,
            );
            if launched {
                active.push(id);
            }
            if let Some(spawner) = self.subagents.lane_spawner() {
                for (id, lane) in &spawned_lanes {
                    if let Err(message) = spawner
                        .persisted(write_mark, std::slice::from_ref(lane))
                        .await
                    {
                        let unrun = super::revive::never_ran(spawner.as_ref(), lane).await;
                        notes.push(if unrun {
                            format!("{id}: lane {lane} failed to launch and never ran: {message}; spawn it again once the lane store can be written")
                        } else {
                            format!("{id}: lane {lane} was started, but {message}; its result arrives as usual, so do not spawn it again")
                        });
                    }
                }
            }
            let host = self.subagents.source.current();
            let warnings = spawn_facts::write_batch(fact_writes).await;
            host.print_warnings(&warnings);
            host.print_warnings(&notes);
        }
    }

    /// Whether a claim of `ids` returns results now, as their rows show it and with nothing claimed: every
    /// one has settled or, for an `any` wait, one has whose result nothing took yet. False too for ids the
    /// claim refuses, and in an `any` wait for a result only the registry knows is owed while others run (a
    /// notice delivered it, or its child was revived before it was read): the claim itself answers those.
    fn claim_ready(&self, any: bool, ids: &[String]) -> bool {
        let mut settled = 0;
        let mut unread = false;
        for (index, id) in ids.iter().enumerate() {
            let Ok(Some(row)) = self.subagents.children.addressed(self.owner.as_ref(), id) else {
                return false;
            };
            if ids[..index].contains(id) {
                return false;
            }
            settled += usize::from(row.phase.result().is_some());
            unread |= matches!(row.phase, Phase::Settled(_));
        }
        settled == ids.len() || (any && unread)
    }

    /// All unread mail of a wait that ends for its children, marked read once it is saved, and what to say
    /// of mail that could not be read or saved: it stays unread, and the children's results go without it.
    async fn take_mail(&self, cap: &ResultCap, mail: &WaitMail) -> (Option<String>, Option<String>) {
        let envelopes = match mail.hub.peek_inbox(&mail.agent, None, None).await {
            Ok(envelopes) => envelopes,
            Err(error) => return (None, Some(format!("This wait could not read your mail ({error})."))),
        };
        let Some(newest) = envelopes.last().map(|envelope| envelope.seq) else {
            return (None, None);
        };
        match cap
            .half()
            .hand_over_mail(&mail.hub, &mail.agent, &envelopes, "")
            .await
        {
            Ok(text) => {
                self.unsaved.set(None);
                let text = text.map(|text| format!("Your unread mail:\n{}", text.trim_end()));
                (text, None)
            }
            Err(error) => {
                self.unsaved.set(Some(newest));
                (None, Some(unsaved_line(envelopes.len(), &error)))
            }
        }
    }

    /// What this wait says about each selected child that has held past a full threshold, as
    /// `(id, lane, note)`: the daemon's activity or its silence, from the one `progress_all` read.
    /// The hold is checked before any lane is read, so a wait reads none during its first threshold.
    /// A child with no lane, whose lane the daemon cannot read, or that is waiting on its own
    /// helpers has no note here: its run settles it.
    fn wait_notes(
        &self,
        ids: &[String],
        waited_since: u64,
        stall_secs: u64,
    ) -> Vec<(String, String, String)> {
        let now = agents::now_ms();
        if !hold_passed(waited_since, now, stall_secs) {
            return Vec::new();
        }
        let Some(spawner) = self.subagents.lane_spawner() else {
            return Vec::new();
        };
        let waited: Vec<(String, String)> = ids
            .iter()
            .filter_map(|id| {
                let row = self.subagents.children.row(id)?;
                if row.phase.result().is_some() {
                    return None;
                }
                Some((id.clone(), row.lane?))
            })
            .collect();
        let progress = {
            let lanes: Vec<&str> = waited.iter().map(|(_, lane)| lane.as_str()).collect();
            spawner.progress_all(&lanes)
        };
        let held = now.saturating_sub(waited_since);
        progress
            .into_iter()
            .zip(waited)
            .filter_map(|(progress, (id, lane))| {
                let note = wait_note(&id, &lane, progress.as_ref()?, held, now)?;
                Some((id, lane, note))
            })
            .collect()
    }

    /// What a wait says when it ends early: the selected children that settled without their result
    /// delivered yet, then `why` it ended, then the children still running, which keep working and
    /// deliver their results when they settle.
    fn steered_text(&self, ids: &[String], why: &str) -> String {
        let rows = self
            .subagents
            .children
            .snapshot()
            .into_iter()
            .filter(|row| ids.iter().any(|id| id == row.id.as_str()));
        let mut settled = Vec::new();
        let mut running = Vec::new();
        for row in rows {
            match row.phase {
                Phase::Settled(_) => settled.push(row.id.as_str().to_owned()),
                Phase::Spawned | Phase::Running => running.push(row.id.as_str().to_owned()),
                Phase::Delivered(_) => {}
            }
        }
        let mut text = String::new();
        if !settled.is_empty() {
            text.push_str(&format!(
                "Settled while you waited: {}; their results follow as a message. ",
                settled.join(", ")
            ));
        }
        text.push_str(&if running.is_empty() {
            format!(
                "{why} No child of this wait is running now; `task wait` with the same ids reads \
                 what settled."
            )
        } else {
            format!(
                "{why} Still running: {}. Each one keeps working, \
                 and its result arrives as a message when it settles; `task wait` with the same \
                 ids reads them again.{}",
                running.join(", "),
                slots_line(self.subagents.lane_spawner())
            )
        });
        text
    }

    #[allow(clippy::too_many_arguments)]
    fn start_child(
        &self,
        item: &TaskItem,
        handle: &ChildHandle,
        context: Option<&str>,
        cwd: &Path,
        scope: brief_check::Scope,
        disk_seats: &Seats,
        task_now: &TaskSettings,
        child: &dyn SpawnHost,
        explicit: bool,
        head: Option<VerifierHead>,
        notes: &mut Vec<String>,
    ) -> std::result::Result<(SpawnedLane, String, bool), LaneSpawnError> {
        // An explicit `effort` wins over the level a `model` entry carries as `id@level`.
        let thinking = effort_of(item)?.or_else(|| model_level_of(item));
        let host = self.subagents.source.current();
        let agent = agent_of(item);
        let workers = self.subagents.workers_line(disk_seats);
        let mut model = model_of(item, &*host)?;
        let named_model = model.clone();
        if model.is_none()
            && let Some(bound) = workers.as_ref().and_then(|line| line.model(&agent))
        {
            host.find_model(bound)
                .map_err(|error| format!("{error:#}"))?;
            model = Some(bound.to_owned());
        }
        let seat = disk_seats
            .seats
            .iter()
            .find(|seat| seat.name == agent)
            .ok_or_else(|| {
                let spawnable = self.subagents.spawnable_seats(
                    disk_seats,
                    &host.settings().get::<ToolsSettings>().reader_roles,
                    &host.settings().get::<LanesSettings>().review_seat,
                    &host.settings().enabled_agents,
                    host.settings().get::<FactorySettings>().enabled,
                );
                unknown_agent_message(&agent, disk_seats, &spawnable)
            })?;
        let reader_roles = &host.settings().get::<ToolsSettings>().reader_roles;
        let review_seat = &host.settings().get::<LanesSettings>().review_seat;
        check_spawn(
            self.subagents.spawn_policy.borrow().as_ref(),
            &self.subagents.spawner_seat.borrow(),
            self.subagents.delegation(),
            seat,
            reader_roles,
            review_seat,
            &host.settings().enabled_agents,
            host.settings().get::<FactorySettings>().enabled,
        )?;
        if let Some(line) = &workers {
            refuse_required_seat(&*host, self.subagents.brief_text().as_deref(), &agent, line)?;
            line.refuse(&agent)?;
        }
        let spawner = self.subagents.lane_spawner().ok_or_else(|| {
            "no lane spawner: this mode does not run children on the daemon".to_owned()
        })?;
        if let Some((filter, scope)) = self.subagents.gate() {
            let settings_gate = host.tool_gate();
            if !settings_gate
                .is_ok_and(|(base, base_scope)| *base == *filter && *base_scope == *scope)
            {
                return Err(LaneSpawnError::Failed("a child lane builds its gate from settings, not from this run's --allow or --read-root, so a run that narrows the gate cannot spawn one".to_owned()));
            }
        }
        let defaults = host
            .resolve_tool_names(&host.settings().default_tools)
            .map_err(|error| format!("{error:#}"))?;
        let mut tools = child_tool_names(
            host.catalog(),
            seat,
            &defaults,
            reader_roles,
            self.depth + 1,
            self.subagents.max_depth,
        );
        let ceiling = self.subagents.ceiling();
        if let Some(ceiling) = &ceiling {
            tools.retain(|name| ceiling.contains(name));
        }
        if tools.contains(&frank_tool_api::names::WEB_SEARCH) {
            // Only refuse a dispatch the child would actually build: a gate that positively
            // denies web_search leaves it unoffered, and a cross-cwd or named-machine
            // child's own settings decide (its build bails with the same message if
            // truly invalid). A gate error stays fail-closed and refuses. An unnamed
            // fresh spawn may auto-place to a peer (remote.autoPlace on by default), so
            // refuse only when local placement is guaranteed (shared checkout or
            // autoPlace off); the peer build decides otherwise.
            let gate_allows = host.tool_gate().map_or(true, |(filter, _)| {
                filter.allows(frank_tool_api::names::WEB_SEARCH, host.catalog())
            });
            let same_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
                == std::fs::canonicalize(host.cwd())
                    .unwrap_or_else(|_| host.cwd().to_path_buf());
            if gate_allows && same_cwd && item.machine.is_none()
                && ((item.shared && !item.isolated)
                    || !host.settings().get::<frank_settings::remote::RemoteSettings>().auto_place)
                && let Some(message) = host
                    .settings()
                    .get::<frank_settings::web::WebSearchSettings>()
                    .refusal(host.agent_dir(), &host.settings().disabled_providers)
            {
                return Err(LaneSpawnError::Failed(message));
            }
        }
        let write = scope == brief_check::Scope::Writer;
        let width = width_launch(WidthLaunchInputs {
            catalog: host.catalog(),
            seat,
            defaults: &defaults,
            reader_roles,
            depth: self.depth,
            max_depth: self.subagents.max_depth,
            asked: width_of(item)?,
            counts: task_now.width.into(),
            loaded: disk_seats,
            enabled: &host.settings().enabled_agents,
            factory: host.settings().get::<FactorySettings>().enabled,
        });
        // One panel line per seat `spawns` permits: the review seat needs one model, others two.
        let level = capped_delegation(
            seat_delegation(seat, host.settings().get::<PromptSettings>().default_level()),
            Some(self.subagents.delegation()),
        );
        let caller = caller_panel(self.subagents.brief_text().as_deref(), task_now.review_panel(review_seat));
        // A named setup narrows the ask, so the caller's chosen list no longer applies to the child.
        let chosen = caller.chosen && non_empty(item.profile.as_deref()).is_none();
        // The review the child runs is its own setup's: its review panels and review seat.
        let child_settings = child.settings();
        let child_task = child_settings.get::<TaskSettings>();
        let child_review_seat = &child_settings.get::<LanesSettings>().review_seat;
        let mut panel_lines = Vec::new();
        for panel_seat in &disk_seats.seats {
            let review = panel_seat.name == *child_review_seat;
            if review && child_task.review == Review::None && item.reviewers.is_none() && !chosen {
                if tools.contains(&NAME)
                    && reviewers_line_applies(seat, &disk_seats.seats, &panel_seat.name, level, reader_roles, &host.settings().enabled_agents, host.settings().get::<FactorySettings>().enabled)
                {
                    panel_lines.push(frank_loader::brief::NO_REVIEW_LINE.to_owned());
                }
                continue;
            }
            let models = if review {
                reviewers_of(item, if chosen { &caller.models } else { child_task.review_panel(child_review_seat) })
            } else {
                child_task.panel(&panel_seat.name).to_vec()
            };
            let needed = if review { 1 } else { 2 };
            if tools.contains(&NAME)
                && models.len() >= needed
                && reviewers_line_applies(seat, &disk_seats.seats, &panel_seat.name, level, reader_roles, &host.settings().enabled_agents, host.settings().get::<FactorySettings>().enabled)
            {
                reviewers_refusal(&models, child, None)?;
                let mut line = frank_loader::brief::reviewers_line(&panel_seat.name, &models, review);
                if !review || (item.reviewers.is_none() && !chosen) {
                    line.push(' ');
                    line.push_str(DEFAULT_PANEL_MARKER);
                }
                panel_lines.push(line);
            }
        }
        let reviewers_line = (!panel_lines.is_empty()).then(|| panel_lines.join("\n"));
        let mut goal = brief_text(
            item,
            sender_playbooks(&*host, child, item),
            child.project_lookup(),
            host.cwd(),
            Some(&host.agent_dir().join(BRIEFS)),
            host.seed(),
            &brief_globals(&*host, child),
            super::preset_playbook::default_playbook(&agent, task_now),
        )?
        .text;
        if model.is_none() && brief_check::surface_is_visual(&goal) {
            match image_model(&self.subagents, child, seat) {
                Some(id) => model = Some(id),
                None => goal.push_str(
                    "\nNo image-capable model was in this seat's chain, so this lane runs on the chain's first model and cannot read an image; report BLOCKED naming it.\n",
                ),
            }
        }
        if reviewers_line.as_deref().is_some_and(frank_loader::brief::says_no_review) {
            goal = frank_loader::brief::drop_required_reviewer(&goal);
        }
        let research = research_for(
            scope,
            tools.contains(&NAME),
            self.checks_brief,
            task_now,
            host.agent_dir(),
            host.seed(),
            host.settings().get::<FactorySettings>().enabled,
        )
        .map_err(|error| error.to_string())?;
        spawn_facts::brief_lines(&mut goal, research, item, seat.spec.deliverable.as_deref(), write, cwd)?;
        let priority = spawn_priority(host.settings(), Some(&goal), task_now, &seat.name)?;
        let lean = frank_settings::priority::lean(host.settings(), priority.as_deref());
        let delegable = item
            .solution_space
            .as_deref()
            .filter(|scope| !scope.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let default = task_now.brief_defaults.delegable.trim();
                (write && !lean && tools.contains(&NAME) && !default.is_empty())
                    .then(|| default.to_owned())
            });
        // The head a reviewer or verifier child reviews, as `run_child` records it on the child's
        // row from the same goal, so the daemon lane carries it too and another session's launch
        // check can refuse a second reviewer on it while this lane runs.
        // A verifier's commits were read off the loop thread (`verifier_head`); a reviewer's needs no git.
        let VerifierHead { target, unpicked, stale } = match head {
            Some(head) => head,
            None => VerifierHead {
                target: if reviews_or_verifies(&seat.name, review_seat) { head_sha_of(&goal).ok().flatten() } else { None },
                ..VerifierHead::default()
            },
        };
        let isolated_here = isolated_here(item);
        // With nothing picked, an isolated verifier's worktree is pinned to the directory's HEAD. Any other
        // row records the brief's first commit, which the second-verifier check reads; not when isolated,
        // where the daemon cuts the worktree at it and must not guess.
        let review_head = match &unpicked {
            Some((Some(at), ..)) if isolated_here => Some(format!("{at}{WORKTREE_PIN}")),
            _ => target.clone().or_else(|| {
                head_sha_of(&goal).ok().flatten().filter(|_| !item.isolated && reviews_or_verifies(&seat.name, review_seat))
            }),
        };
        let unpicked = unpicked
            .filter(|_| non_empty(item.cwd.as_deref()).is_none())
            .map(|(at, none_left, named)| {
                let short = |sha: &str| sha.get(..12).unwrap_or(sha).to_owned();
                let at = at.map_or_else(|| "no commit".to_owned(), |at| short(&at));
                let named = named.iter().map(|sha| short(sha)).collect::<Vec<_>>().join(", ");
                let why = if none_left {
                    "The brief names only work already on origin's default branch, not a unit's tip"
                } else {
                    "The brief names several commits and none of them contains the others"
                };
                format!("your directory is at {at}. {why}, so nothing was moved; test the one the brief means through the build it names or your own checkout of it, and say which. Named: {named}")
            });
        if let Some(why) = &unpicked {
            goal.push_str(&format!("\n\nCheckout note: {why}"));
        }
        // A `stale` verifier gets its own worktree at the named head; a `shared` or `machine` item only gets
        // told. The lines put no `head` or `commit` word before a sha, so `head_sha_of` still reads the named head.
        let own_worktree = stale.is_some() && !item.shared && non_empty(item.machine.as_deref()).is_none();
        if let Some((at, _)) = &stale {
            goal.push_str(&if own_worktree {
                format!("\n\nCheckout note: you get your own detached worktree at the named head, not the parent's checkout, which is at {at}, so the gitignored files and builds of that checkout are not in yours. The daemon refuses a spawn whose named commit is missing.")
            } else {
                format!("\n\nCheckout note: {at} is checked out in your directory, not the named head, so test the named head through the build the brief names or your own checkout of it, and say which.")
            });
        }
        let board = self
            .subagents
            .board
            .borrow()
            .as_ref()
            .map(|mount| mount.parent.clone());
        // A panel-bound model heads the seat's own rows, which the lane takes only on quota (`build.rs`).
        // A model the caller, a preset or a `Workers:` line named carries no chain and runs alone.
        let chain = match &model {
            Some(bound) if item.panel_bound => {
                let mut chain = vec![bound.clone()];
                for id in self.subagents.launch_models(&*host, seat) {
                    if !chain.contains(&id) {
                        chain.push(id);
                    }
                }
                chain
            }
            _ => Vec::new(),
        };
        let request = LaneSpawn {
            task: goal.clone(),
            verbatim: false,
            // The child's own level never sits above this run's, so a swarm parent's delegate
            // seat still runs at swarm.
            delegation: Some(self.subagents.delegation()), gate_handoff: self.subagents.child_gate_handoff(), result_check: false,
            approval_target: self.subagents.approval_target(),
            role: Some(seat.name.clone()),
            parent: self.owner.as_ref().map(|id| id.as_str().to_owned()),
            // The metrics join keys the roster on this label. The call row's lane is
            // `{session}#{child id}`, and a reused task name gets a suffixed id, so the
            // label has to be the id, not the task name. The hub still shows the task name.
            label: handle.id.as_str().to_owned(),
            report_to: None,
            trust: None,
            // Queued-at: the instant this child was decided to run. The interval up to
            // `started_ms` (the session header's timestamp, written inside the daemon) covers
            // its wait for a concurrency permit when its group is full, plus placement and
            // workspace setup. A spawn carrying no stamp records queued_at_ms = started_ms.
            queued_at_ms: Some(agents::now_ms() as i64),
            model,
            model_grants: item.models.clone().unwrap_or_default(),
            role_routes: BTreeMap::new(),
            chain,
            thinking,
            approval_mode: self.subagents.approval_mode(),
            priority,
            write,
            isolated: item.isolated || own_worktree,
            shared: item.shared,
            cwd: Some(cwd.to_path_buf()),
            hub_cwd: Some(host.cwd().to_path_buf()),
            agent: Some(handle.id.as_str().to_owned()),
            concurrency: self.subagents.journal.borrow().as_ref().map(|session| {
                (
                    session.borrow().header().id.clone(),
                    task_now.max_concurrency,
                )
            }),
            transcripts: self
                .subagents
                .journal
                .borrow()
                .as_ref()
                .and_then(|session| session.borrow().path().map(|path| path.with_extension(""))),
            resume: None,
            board,
            profile: non_empty(item.profile.as_deref()).map(str::to_owned).or_else(|| host.profile_override().map(str::to_owned)),
            machine: item.machine.clone(),
            context: context.map(str::to_owned),
            delegable,
            width_cap: width.as_ref().map(|launch| WidthCap {
                key: format!("task.width.{}", launch.width.name()),
                count: launch.counts.of(launch.width),
            }),
            width: width.map(|launch| frank_loader::brief::width_line(&launch)),
            reviewers: reviewers_line,
            tools: ceiling.map(|names| {
                names
                    .into_iter()
                    .map(|name| name.as_str().to_owned())
                    .collect()
            }),
            budget: item.budget.unwrap_or_default(),
            review_head,
            revive: None,
        };
        self.subagents.asked.borrow_mut().insert(handle.id.as_str().to_owned(), request.clone());
        let spawned = spawner.spawn(request)?;
        if let Some((at, sha)) = stale {
            notes.push(if own_worktree {
                format!("{}: it gets its own detached worktree at the named head {sha}, not the parent's checkout, which is at {at}, so the gitignored files and builds of that checkout are not in it; the daemon refuses a missing commit", label_of(item))
            } else {
                format!("{}: its directory is at {at}, not the named head {sha}", label_of(item))
            });
        }
        if let Some(why) = unpicked {
            notes.push(format!("{}: the child is told: {why}", label_of(item)));
        }
        self.subagents
            .children
            .attach_lane(&handle.id, &spawned.lane);
        self.subagents.note(frank_archive::child_ledger::Record::Start {
            id: handle.id.as_str().to_owned(),
            lane: spawned.lane.clone(),
            seat: seat.name.clone(),
            model: named_model,
            label: explicit.then(|| label_of(item)),
            at: agents::now_ms(),
        });
        Ok((spawned, goal, write))
    }

    /// The one ticker of a task batch: each tick reads every running child's lane and emits the
    /// card once, so a batch of any size costs one update per tick. It ends on the first tick that
    /// finds no child running, after that tick's emit.
    async fn tick_batch(
        &self,
        progress: Progress,
        spawner: Option<Rc<dyn LaneSpawner>>,
        call_id: String,
        started: Instant,
    ) {
        let host = self.subagents.source.current();
        let every = progress_tick(
            host
                .settings()
                .get::<TaskSettings>()
                .progress_tick_ms,
        );
        let mut tick = interval(every);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let events = self.subagents.children.event_sink();
        loop {
            tick.tick().await;
            let running: Vec<usize> = progress
                .rows
                .borrow()
                .iter()
                .enumerate()
                .filter(|(_, row)| row.result.status == ChildStatus::Running)
                .map(|(index, _)| index)
                .collect();
            for &index in &running {
                let (lane, id, agent) = {
                    let rows = progress.rows.borrow();
                    let result = &rows[index].result;
                    (result.lane.clone(), result.id.clone(), result.agent.clone())
                };
                let seen = match (&spawner, &lane) {
                    (Some(spawner), Some(lane)) => spawner.progress(lane),
                    _ => None,
                };
                if let Some(model) = note_progress(&progress, index, started, seen) {
                    if let Some(hub) = &self.hub {
                        hub.bind_agent(id.as_str(), &agent, &model);
                    }
                    self.subagents.children.bind(&id, &agent, &model);
                }
            }
            // The event bus reaches every chat, so a card whose children belong to another session sends
            // nothing: the chat now running would draw its rows as its own.
            let here = progress.rows.borrow().iter().any(|row| {
                self.subagents.children.belongs_here(&row.result.id)
            });
            if here {
                let send = |update: AgentToolResult| {
                    let _ = events.send(frank_types::AgentEvent::ToolExecutionUpdate {
                        tool_call_id: call_id.clone(),
                        tool_name: NAME.as_str().to_owned(),
                        args: JsonObject::new(),
                        content: update.content,
                        details: update.details,
                    });
                };
                emit(&progress, &send);
                emit_transcripts(&progress, &send);
            }
            if running.is_empty() {
                break;
            }
        }
    }

    async fn run_child(&self, call: ChildCall<'_>) -> ChildResult {
        let ChildCall {
            index,
            item,
            handle,
            goal,
            lane,
            cancel,
            progress,
            seats: disk_seats,
            child_host,
        } = call;
        let agent_name = agent_of(item);
        let started = Instant::now();
        let host = self.subagents.source.current();
        let Some(seat) = disk_seats.seats.iter().find(|seat| seat.name == agent_name) else {
            let spawnable = self.subagents.spawnable_seats(
                &disk_seats,
                &host.settings().get::<ToolsSettings>().reader_roles,
                &host.settings().get::<LanesSettings>().review_seat,
                &host.settings().enabled_agents,
                host.settings().get::<FactorySettings>().enabled,
            );
            let message = unknown_agent_message(&agent_name, &disk_seats, &spawnable);
            return settle(progress, index, failed(message), started);
        };
        let Some(spawner) = self.subagents.lane_spawner() else {
            let message =
                "no lane spawner: this mode does not run children on the daemon".to_owned();
            return settle(progress, index, failed(message), started);
        };
        let hub = self.hub.clone();
        if let Some(hub) = &hub {
            hub.bind_agent(handle.id.as_str(), &seat.name, "");
            hub.set_activity(handle.id.as_str(), "working");
        }
        // The same resolution the launch check weighed, so the row carries the model the check
        // compared against: the item's own, else this lane's `Workers:` binding for the seat, else
        // the first of the seat's `[modelRoles]` rows that resolves in this catalog, as the lane's
        // own launch picks it (`build.rs`).
        let workers = self.subagents.workers_line(&disk_seats);
        let requested_model = launch_model(
            &self.subagents,
            item,
            &*host,
            workers.as_ref().and_then(|line| line.model(&seat.name)),
            Some(seat),
            brief_check::surface_is_visual(goal),
        )
        .unwrap_or_default();
        self.subagents
            .children
            .bind(&handle.id, &seat.name, &requested_model);
        if reviews_or_verifies(
            &seat.name,
            &host.settings().get::<LanesSettings>().review_seat,
        ) && let Ok(Some(head)) = head_sha_of(goal)
        {
            self.subagents.children.set_head(&handle.id, &head);
        }
        if let Some(hub) = &hub {
            hub.set_state(handle.id.as_str(), AgentState::Running);
        }
        let session = self
            .subagents
            .journal
            .borrow()
            .as_ref()
            .map(|journal| journal.borrow().header().id.clone());
        let mut followed = cancel::follow(spawner.as_ref(), lane, session.as_deref(), cancel).await;
        // A reviewer seat whose output has no VERDICT line is revived once on its saved session to
        // give one. The revived lane's result is the child's result, unless it still has none: then
        // the child settles failed below.
        let reviewer = agent_name == host.settings().get::<LanesSettings>().review_seat;
        let reviewer_steer = host.settings().get::<TaskSettings>().review_verdict_steer && reviewer;
        let mut steered = false;
        let mut steer_unstored = None;
        if let Followed::Report(boxed) = &followed
            && let Ok(report) = &**boxed
            && reviewer_steer
            // A reviewer the daemon restarted that failed again is not steered a third time: only the lane this call
            // started, or a restarted lane that completed, can be steered.
            && (report.lane == lane || report.state == frank_types::LaneState::Completed)
            // A failed lane's shape text is what it wrote before it failed, not a verdict, so the steer does not read it.
            && result::needs_verdict_steer(report, reviewer)
            && let Some(transcript) = report.transcript.as_deref()
        {
            steered = true;
            let write_mark = spawner.write_mark();
            followed = match self.subagents.spawn_revive(
                &handle.id,
                seat,
                "Your last message has no VERDICT line; give it now: VERDICT: PASS, FAIL or BLOCKED, then the findings.",
                transcript,
                Some(report.lane.as_str()),
                report.model.as_deref(),
                None,
                self.subagents
                    .revive_priority_for(Some(goal), &seat.name)
                    .as_deref(),
            ) {
                Ok(revived) => {
                    // The revived lane is followed either way; a row that was not stored is told with its result.
                    steer_unstored = spawner
                        .persisted(write_mark, std::slice::from_ref(&revived))
                        .await
                        .err();
                    cancel::follow(spawner.as_ref(), &revived, session.as_deref(), cancel).await
                }
                Err(error) => Followed::Report(Box::new(Err(error.message().to_owned()))),
            };
        }
        let ((mut finished, verdict), report) = match followed {
            Followed::Report(boxed) => match *boxed {
                Ok(report) => (result::shape(&report, reviewer), Some(report)),
                Err(error) => ((failed(error), None), None),
            },
            Followed::Cancelled(error) => {
                (((ChildStatus::Cancelled, String::new(), error), None), None)
            }
        };
        let steer = if steered {
            result::Steer::Revived
        } else {
            result::Steer::NoSession
        };
        finished = result::verdict_guard(finished, reviewer_steer, steer, &verdict);
        if let Some(message) = steer_unstored {
            if !finished.1.is_empty() {
                finished.1.push_str("\n\n");
            }
            finished.1.push_str(&message);
        }
        if let Some(report) = &report
            && let Some(line) = result::playbook_verdict(&*child_host, sender_playbooks(&*host, &*child_host, item), seat, report).await
        {
            if !finished.1.is_empty() {
                finished.1.push_str("\n\n");
            }
            finished.1.push_str(&line);
        }
        if self.subagents.lands_children && host.settings().get::<TaskSettings>().auto_land {
            let timeout = Duration::from_secs(host.settings().get::<LanesSettings>().land_timeout_secs);
            // This chat's own lane record id, `None` from the root chat: a lane's chat holds a hub
            // mount, the root's none, and its board names its session. The child's claim is `Final`
            // unless this chat hands its gate off at `delegate`.
            let parent = self.subagents.mount().and_then(|_| self.subagents.board.borrow().as_ref().map(|board| board.lane.clone()));
            let write = report.as_ref().is_some_and(|report| report.write);
            let final_claim = self.subagents.delegation() != frank_types::Delegation::Delegate;
            host.land_lane(&mut finished.1, goal, timeout, lane, parent.as_deref(), write, final_claim).await;
            self.subagents.rework_after_review(&mut finished.1, &handle.id, seat, report.as_ref(), Some(lane)).await;
        }
        if let Some(report) = &report {
            let journal = self.subagents.journal.borrow().clone();
            if let Some(journal) = journal {
                let root = journal.borrow().header().id.clone();
                for mut call in report.calls.iter().cloned() {
                    let lane = format!("{root}#{}", handle.id.as_str());
                    call.lane = Some(match call.lane.take() {
                        Some(below) => format!("{lane}.{below}"),
                        None => lane,
                    });
                    if let Err(error) = journal.borrow_mut().append_call(&call) {
                        finished
                            .1
                            .push_str(&format!("\n\nFailed to journal child calls: {error:#}"));
                        break;
                    }
                }
            }
        }
        let model = report
            .as_ref()
            .and_then(|report| report.model.clone())
            .unwrap_or_else(|| progress.rows.borrow()[index].result.model.clone());
        if let Some(hub) = &hub {
            hub.bind_agent(handle.id.as_str(), &seat.name, &model);
        }
        self.subagents.children.bind(&handle.id, &seat.name, &model);
        self.subagents.children.record_exchange(
            &handle.id,
            goal,
            report.as_ref().and_then(|report| report.output.as_deref()),
            &model,
            host.settings().get::<AddrSettings>().history_messages,
        );
        {
            let mut rows = progress.rows.borrow_mut();
            let result = &mut rows[index].result;
            result.model = model;
            if let Some(report) = &report {
                result.usage = Usage {
                    total_tokens: report.tokens,
                    ..Usage::default()
                };
                result.turns = report.turns.unwrap_or(0).try_into().unwrap_or(u32::MAX);
                result.tool_count = report.tools.unwrap_or(0).try_into().unwrap_or(u32::MAX);
                result.data = report.data.clone();
                if let Some(transcript) = &report.transcript {
                    result.transcript = Some(transcript.clone());
                }
                rows[index].last_tool = report
                    .last_tool
                    .as_ref()
                    .map(|tool| tool_summary(&tool.name, &tool.args, &progress.look));
            }
        }
        settle(progress, index, finished, started)
    }
}

impl AgentTool for TaskTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// Only the `wait` form blocks. A call that spawns returns as soon as its children start.
    fn interruptible(&self, arguments: &JsonObject) -> bool {
        TaskParams::deserialize(arguments).is_ok_and(|params| params.wait.is_some())
    }

    /// A caller with no steering channel, such as a hook, gets a signal that never fires.
    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let never = CancellationToken::new();
            let no_note = OnceLock::new();
            let signals = CallSignals {
                cancel,
                steer: &never,
                steer_note: &no_note,
            };
            self.run(args, signals, on_update, call_id).await
        })
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, signals, on_update, call_id))
    }
}

/// The brief an item carries, in two forms. `own` is what the item's words make, the text the brief
/// check reads so its line numbers are the model's. `text` is the brief the child reads: `own` with
/// the `playbook:` line the spawn adds. `defaulted` is set when that line is the spawn's default
/// (the seat's `task.seatPlaybooks` row or `task.defaultPlaybook`), not the item's or the brief's.
pub(super) struct Brief {
    pub(super) own: String,
    pub(super) text: String,
    pub(super) defaulted: bool,
}

/// The section a child of `seat` gets, as `frank prompt --brief` previews it. A spawned child is
/// checked at the depth of its own children, so the preview asks at depth one, as its
/// `child_has_task` does.
pub struct ResearchSectionInputs<'a> {
    pub catalog: Catalog,
    pub agent_dir: &'a Path,
    pub seed: &'a Path,
    pub seat: &'a Seat,
    pub defaults: &'a [ToolName],
    pub reader_roles: &'a [String],
    pub max_depth: u16,
    pub task: &'a TaskSettings,
    pub factory: bool,
}

/// The seat a verifier runs. No setting names it, so the inline gate exempts it by name, as it
/// exempts `lanes.reviewSeat`.
pub(super) const VERIFIER_SEAT: &str = "verifier";

/// Ends a `review_head` that only places a verifier's worktree: git reads `<sha>^0` as the commit, so the
/// daemon cuts the worktree there and finds it again on a revive, while no review check reads it as a
/// head under review.
const WORKTREE_PIN: &str = "^0";
