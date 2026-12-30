//! Which arm of an enabled `[experiments.<name>]` a new lane runs (docs/lanes.md).

use frank_runtime::generation::Generation;
use frank_runtime::runtime::setup::ProfilePlace;
use frank_settings::Origin;
use frank_settings::experiments::{self, Arm};
use frank_settings::task::LaunchPreset;
use frank_settings::task_reviewers::split_model_level;

use super::*;
use crate::orch::{SpawnTags, lane_seq};

/// What one arm's preset sets on a lane.
struct Launch {
    model: Option<String>,
    thinking: Option<ThinkingLevel>,
    budget: Budget,
}

impl Launch {
    /// The preset read as a `task` item reads it: a model written `id@level` gives the bare id, and
    /// the level applies where the preset sets no `effort`.
    fn of(arm: &Arm, presets: &BTreeMap<String, LaunchPreset>) -> Self {
        let preset = arm.preset.as_ref().and_then(|name| presets.get(name));
        let (model, level) = preset
            .and_then(|preset| preset.model.as_deref())
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(split_model_level)
            .map_or((None, None), |(id, level)| (Some(id.to_owned()), level));
        Self {
            model,
            thinking: preset.and_then(|preset| preset.effort).or(level),
            budget: lane_budget(preset.and_then(|preset| preset.budget).unwrap_or_default()),
        }
    }

    /// Set every value the lane does not have yet. A price cap the caller sent stays, `0` (no price
    /// cap) included, though `budget` holds `None` for it.
    fn fill(self, request: &mut LaneSpawn, budget: &mut Budget) {
        request.model = request.model.take().or(self.model);
        request.thinking = request.thinking.or(self.thinking);
        let arm = self.budget;
        budget.max_requests = budget.max_requests.or(arm.max_requests);
        budget.max_input_tokens = budget.max_input_tokens.or(arm.max_input_tokens);
        budget.max_output_tokens = budget.max_output_tokens.or(arm.max_output_tokens);
        if request.budget.usd_micros.is_none() {
            budget.max_usd_micros = budget.max_usd_micros.or(arm.max_usd_micros);
        }
        budget.max_wall = budget.max_wall.or(arm.max_wall);
        budget.max_account_usage = budget.max_account_usage.or(arm.max_account_usage);
    }
}

/// Whether the lane's own setup, not the global layer, gives the seat its model or level: the project's own
/// settings file, a setup the run, the chat or a task item chose, or an overlay. Such a seat's lanes run the
/// row that setup gives, so they stay out of the trial. A row from the global files or from the default
/// setup (`activeProfile` in the agent folder) is not the lane's own, so the seat stays enrolled.
fn set_outside_global(generation: &Generation, seat: &str) -> bool {
    let setup = &generation.setup;
    let loaded = &setup.loaded;
    let project = loaded.project_origin();
    let chosen = setup.profile_place() != ProfilePlace::Default;
    let outside_global = [format!("modelRoles.{seat}"), format!("thinkingLevelsByRole.{seat}")]
        .iter()
        .filter_map(|key| loaded.origin(key))
        .any(|origin| match origin {
            Origin::File(_) => Some(origin) == project,
            Origin::Profile(_) => chosen,
            Origin::Overlay => true,
        });
    let selected = setup.selected_profile();
    let launch_playbook = generation
        .seats
        .seats
        .iter()
        .find(|found| found.name == seat)
        .and_then(|found| found.spec.playbook.as_deref());
    outside_global
        || chosen
            && (selected.profile.models.contains_key(seat)
                || launch_playbook.is_some_and(|name| selected.profile.playbooks.contains_key(name)))
}

fn has_planner(text: &str) -> bool {
    text.lines().any(|line| line.starts_with("Planner:"))
}

fn add_planner(request: &mut LaneSpawn, plan: Option<&str>) {
    if let Some(plan) = plan {
        request.task.push_str("\nPlanner: ");
        request.task.push_str(plan);
    }
}

impl LaneRuntime {
    /// Put a lane of an experiment's seat on an arm: fill what the arm sets and return the tags to
    /// record. `None` leaves the lane as the caller asked for it.
    pub(super) fn enroll(
        &self,
        request: &mut LaneSpawn,
        budget: &mut Budget,
    ) -> Option<SpawnTags> {
        let seat = request.role.as_deref()?;
        // Not the caller's generation: a detached spawn holds the last one an async reader loaded, which
        // can predate an `[experiments]` edit that `reserve` already sees.
        let generation = self.orch.borrow().live_generation()?;
        let settings = &generation.setup.global_only.settings;
        let (name, experiment) = experiments::for_seat(settings, seat)?;
        if request.revive.is_none() && request.resume.is_some() {
            return None;
        }
        let task = settings.get::<TaskSettings>();
        let launch = |arm: &Arm| Launch::of(arm, &task.presets);
        let sets = |set: fn(&Launch) -> bool| experiment.arms.values().any(|arm| set(&launch(arm)));
        let sets_model = sets(|launch| launch.model.is_some());
        let sets_thinking = sets(|launch| launch.thinking.is_some());
        let grants = super::grants::model_grants(self, request);
        let asked_model = request
            .model
            .as_ref()
            .or_else(|| request.chain.first())
            .or_else(|| grants.get(seat));

        if let Some(revive) = &request.revive {
            let orch = self.orch.borrow();
            let tags = orch.spawn_tags(&revive.from).cloned()?;
            if tags.experiment.as_deref() != Some(name) {
                return None;
            }
            let arm = experiment.arms.get(tags.arm.as_deref()?)?;
            let mut kept = launch(arm);
            // Revive paths fill the model and effort from the origin row themselves, so a value the
            // origin holds is carried over, not chosen by the caller.
            let origin = orch.lane_or_archived(&revive.from);
            let origin = origin.as_deref();
            let origin_holds = |asked: &String| {
                origin.is_some_and(|row| {
                    row.model.as_ref() == Some(asked)
                        || row.launch_model.as_ref() == Some(asked)
                        || row.model_grants.get(seat) == Some(asked)
                })
            };
            let origin_thinking = origin
                .and_then(|row| row.thinking.as_deref())
                .and_then(ThinkingLevel::from_name);
            let own_model = asked_model.filter(|asked| Some(*asked) != kept.model.as_ref());
            if sets_model && own_model.is_some_and(|asked| !origin_holds(asked))
                || sets_thinking
                    && request.thinking.is_some_and(|asked| {
                        Some(asked) != kept.thinking && Some(asked) != origin_thinking
                    })
            {
                return None;
            }
            // A carried model may sit in the chain or a grant, which the arm's model would override.
            if own_model.is_some() {
                kept.model = None;
            }
            kept.fill(request, budget);
            if request.resume.is_none()
                && !has_planner(&request.task)
                && !request.context.as_deref().is_some_and(has_planner)
            {
                add_planner(request, arm.plan.as_deref());
            }
            return Some(tags);
        }

        // A model or level the lane's own setup gives the seat is the job's own: the job is left out of the
        // trial, neither run on an arm nor recorded as one. Checked on the setup this lane runs in (its cwd,
        // profile and trust), not the daemon's boot folder. A revived lane keeps its tags above.
        let cwd = request.cwd.clone()?;
        let own = self
            .host_shared(&cwd, request.profile.as_deref(), request.trust)
            .map(|shared| shared.generation())
            .unwrap_or_else(|_| generation.clone());
        if set_outside_global(&own, seat) {
            return None;
        }
        // A value the caller set that ANY arm sets keeps the lane out, not only one the chosen arm
        // sets: otherwise some arms would take such lanes and others not, and could not be compared.
        if sets_model && asked_model.is_some()
            || sets_thinking && request.thinking.is_some()
            || budget.max_requests.is_some() && sets(|arm| arm.budget.max_requests.is_some())
            || budget.max_input_tokens.is_some() && sets(|arm| arm.budget.max_input_tokens.is_some())
            || budget.max_output_tokens.is_some() && sets(|arm| arm.budget.max_output_tokens.is_some())
            || (budget.max_usd_micros.is_some() || request.budget.usd_micros.is_some())
                && sets(|arm| arm.budget.max_usd_micros.is_some())
            || budget.max_wall.is_some() && sets(|arm| arm.budget.max_wall.is_some())
            || budget.max_account_usage.is_some() && sets(|arm| arm.budget.max_account_usage.is_some())
            || experiment.arms.values().any(|arm| arm.plan.is_some())
                && (has_planner(&request.task) || request.context.as_deref().is_some_and(has_planner))
        {
            return None;
        }
        // A unit that already carries an arm for this experiment (a revived unit keeps its origin's) passes
        // it on to its lanes; only a unit without one takes the arm its number gives.
        let unit = self.top_job(request.parent.as_deref());
        let inherited = unit.as_deref().and_then(|unit| {
            let orch = self.orch.borrow();
            let tags = orch.spawn_tags(unit)?;
            (tags.experiment.as_deref() == Some(name)).then_some(tags.arm.clone()).flatten()
        });
        let (arm_name, arm) = match inherited.as_deref().and_then(|arm| experiment.arms.get_key_value(arm)) {
            Some(found) => found,
            None => {
                let number = match unit.as_deref() {
                    Some(unit) => lane_seq(unit)?,
                    None => {
                        let taken = crate::lane_workspace::lane_ids_with_branch(request.cwd.as_deref()?);
                        let lane = self.orch.borrow().next_lane_id(&taken);
                        lane_seq(&lane)?
                    }
                };
                experiment.arms.iter().nth(number as usize % experiment.arms.len())?
            }
        };
        launch(arm).fill(request, budget);
        add_planner(request, arm.plan.as_deref());
        Some(SpawnTags {
            experiment: Some(name.to_owned()),
            arm: Some(arm_name.clone()),
            plan: arm.plan.clone(),
        })
    }

    /// The id of the unit a lane with `parent` belongs to: the highest `lane-N` ancestor that is not a lead,
    /// walked by `parent` and then `revived_from`. A lead's own row is skipped, so the units under one lead
    /// take their own arms. `None` when no such ancestor is a `lane-N` id.
    fn top_job(&self, parent: Option<&str>) -> Option<String> {
        let orch = self.orch.borrow();
        let mut seen = BTreeSet::new();
        let mut top = None;
        let mut next = parent.map(str::to_owned);
        while let Some(id) = next {
            if lane_seq(&id).is_none() {
                break;
            }
            if !seen.insert(id.clone()) {
                break;
            }
            let row = orch.lane_or_archived(&id);
            let lead = row.as_deref().is_some_and(|row| {
                frank_archive::session_archive::job_labels::is_lead(Some(row.seat.as_str()), row.playbook.as_deref())
            });
            next = row.and_then(|row| row.parent.clone().or_else(|| row.revived_from.clone()));
            if !lead {
                top = Some(id);
            }
        }
        top
    }
}
