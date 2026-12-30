//! `Op::LaneMove`: stops a lane running here and continues it on another machine as a new lane.

use super::remote::{Placement, refused_without_code};
use super::resume::workspace_owner;
use super::*;
use crate::orch::budget::BudgetRemainder;
use crate::orch::registry::Lane;

impl LaneRuntime {
    /// Moves `lane` to `machine`, answering the successor's row and the warnings. At most one writer runs on
    /// the work: the successor starts only after the old run's report has fired, and the lane is restarted
    /// here only after the machine answered that it holds no lane.
    pub async fn move_lane(
        self: &Rc<Self>,
        lane: &str,
        machine: &str,
        session: Option<&str>,
    ) -> Result<(LaneRow, Vec<String>), SpawnFailure> {
        if let Some(refusal) = self.move_refusal(lane, machine, session) {
            return Err(refusal.into());
        }
        let (row, worktree) = self.movable(lane)?;
        if let Some(refusal) = self.checkout_refusal(&row, &worktree).await {
            return Err(refusal.into());
        }
        let no_brief =
            || SpawnFailure::from(format!("lane {lane} has no saved brief to continue from"));
        let transcript = row.transcript.clone().ok_or_else(no_brief)?;
        let brief = tokio::task::spawn_blocking(move || {
            SessionManager::open_read_only(&transcript)?.original_brief()
        })
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .ok_or_else(no_brief)?;

        let project = row
            .project
            .clone()
            .unwrap_or_else(|| frank_rpc::project::project_root(&worktree));
        let mut request = LaneSpawn {
            task: brief.clone(),
            verbatim: true,
            queued_at_ms: None,
            delegation: None,
            gate_handoff: row.gate_handoff,
            result_check: row.result_check,
            approval_target: row.approval_target.clone(),
            role: Some(row.seat.clone()),
            parent: row.parent.clone(),
            label: row.label.clone().unwrap_or_default(),
            model: row.launch_model.clone(),
            model_grants: row.model_grants.clone(),
            role_routes: row.role_routes.clone(),
            report_to: None,
            trust: row.trust,
            chain: row.chain.clone(),
            thinking: row.thinking.as_deref().and_then(ThinkingLevel::from_name),
            approval_mode: row.approval_mode,
            priority: row.priority.clone(),
            write: row.write,
            cwd: Some(worktree.clone()),
            hub_cwd: row.hub_cwd.clone(),
            // No agent: the old agent's spawn key would answer the old lane as `Existing`.
            agent: None,
            concurrency: row
                .session
                .clone()
                .map(|session| self.continued_group(session)),
            transcripts: None,
            resume: None,
            board: None,
            profile: row.profile.clone(),
            machine: Some(machine.to_owned()),
            context: self.orch.borrow().context(lane),
            delegable: None,
            width: None,
            width_cap: row.width_cap.clone(),
            reviewers: None,
            isolated: false,
            shared: false,
            tools: row.tool_ceiling.clone(),
            budget: SpawnBudget::default(),
            review_head: (!row.review_head.is_empty()).then(|| row.review_head.clone()),
            revive: Some(Revive::new(lane.to_owned(), Reviver::Auto)),
        };
        // The paths a placement checks include the context's, as a spawn's do, so a refusal comes
        // before the lane is stopped.
        let checked = match &request.context {
            Some(context) => format!("{brief}\n{context}"),
            None => brief.clone(),
        };
        let PlacedLaunch { chain, approval_mode: mode, role_routes } = self.placed_launch(&request).await?;
        let models = match &request.model {
            Some(model) => vec![model.clone()],
            None => chain.clone(),
        };
        let placement = self
            .place(
                machine,
                &row.seat,
                Some(&worktree),
                &checked,
                models,
                row.write,
            )
            .await?;
        let Placement::Remote(plan) = placement else {
            return Err(format!("{machine} does not answer; lane {lane} was not moved").into());
        };
        let generation = self.admission_generation().await?;

        // The folder the lane moves to is read off the runtime thread first; the checks below and the reservation
        // after them run with no await between them.
        let warmed = self.warm_settings(&project).await?;
        // Placement awaited, so the lane is checked again; nothing from here to the stop awaits.
        if let Some(refusal) = self.checkout_refusal(&row, &worktree).await {
            return Err(refusal.into());
        }
        if let Some(refusal) = self.move_refusal(lane, machine, session) {
            return Err(refusal.into());
        }
        let (row, _) = self.movable(lane)?;
        // The old worktree may be swept at the settle; the successor attaches from the project.
        request.cwd = Some(project.clone());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let admission = match self.reserve_admission(
            request,
            left_of(&row, now),
            None,
            self.cpu_sample.get(),
            None,
            &generation,
            None,
            false,
            None,
            None,
            Some(&warmed),
        )? {
            Reserved::New(admission) => *admission,
            Reserved::Existing(other) => {
                return Err(format!(
                    "lane {lane} was not moved: the successor's reservation answered lane {other}"
                )
                .into());
            }
        };
        let new = admission.lane.clone();
        let reserved = Admitting {
            runtime: Rc::clone(self),
            lane: new.clone(),
        };
        // Held until the handoff is decided, so a follower of the old lane waits for its successor.
        self.admitting
            .borrow_mut()
            .insert(lane.to_owned(), watch::channel(false).0);
        let moving = Admitting {
            runtime: Rc::clone(self),
            lane: lane.to_owned(),
        };
        let Some(mut report) = self.report_watch(lane) else {
            let refusal = self.not_running(lane);
            self.fail_successor(&new, &refusal);
            return Err(refusal.into());
        };
        // A revived lane works in its origin's directory, so its leftovers are saved under the origin.
        let owner = workspace_owner(&self.orch.borrow(), &row);
        let wip = git_peer::wip_branch(&owner);
        let wip_before = git_peer::branch_tip(&project, &owner, Some(&wip)).ok();
        if let Err(refusal) = self.cancel(lane, &frank_types::moved_reason(machine, &new), session)
        {
            self.fail_successor(&new, &refusal);
            return Err(refusal.into());
        }

        // The lane is stopped: the rest runs on its own task, so a caller that goes away cannot leave it half moved.
        let runtime = Rc::clone(self);
        let lane = lane.to_owned();
        let machine = machine.to_owned();
        let handoff = crate::slow_step::spawn_named("move_lane_handoff", async move {
            let _moving = moving;
            // A dropped sender means the run is over too, with no last reply.
            let last_reply = match report.wait_for(Option::is_some).await {
                Ok(report) => report.as_ref().and_then(|report| report.output.clone()),
                Err(_) => None,
            };
            let wip_after = git_peer::branch_tip(&project, &owner, Some(&wip)).ok();
            let mut warnings = Vec::new();
            let base = match wip_after.filter(|after| wip_before.as_ref() != Some(after)) {
                Some(sha) => {
                    warnings.push(format!(
                        "lane {lane} wrote files while it was being stopped; they are in {sha} on {wip}, and {new} starts from that commit"
                    ));
                    Some(sha)
                }
                None if crate::lanes::settle::worktree_dirty(worktree, true).await
                    == Some(true) =>
                {
                    None
                }
                None => runtime
                    .orch
                    .borrow()
                    .lane(&lane)
                    .and_then(|row| row.head.clone()),
            };
            let Some(base) = base else {
                let why =
                    format!("the last changes of {lane} could not be saved, so it was not moved");
                runtime.fail_successor(&new, &why);
                drop(reserved);
                return Err(runtime.restart_here(&lane, brief, None, why).await);
            };
            // A cancel or a pause that settled the successor meanwhile has ended the work.
            if !runtime.is_running(&new) {
                return Err(runtime.settled_refusal(&new));
            }
            if let Err(message) = admission.written.await {
                let why = format!("lane store write failed: {message}");
                runtime.fail_successor(&new, &why);
                drop(reserved);
                return Err(runtime.restart_here(&lane, brief, None, why).await);
            }
            let mut request = admission.request;
            request.task = format!(
                "{brief}\n\n# Continuation\nThis lane continues {lane}, moved from {host}. Your checkout starts at {base}, which holds its work so far. Its conversation was not carried. Read `git log` and the diff before you go on.\nIts last reply:\n{reply}",
                host = runtime.host(),
                reply = last_reply.as_deref().unwrap_or("none"),
            );
            if request.approval_mode.is_none() {
                request.approval_mode = mode;
            }
            // Only the request the machine is sent takes the routes this daemon resolved.
            request.role_routes = role_routes;
            let attached = runtime.start_on(
                &new,
                request,
                plan.with_base(base),
                chain,
                format!("placed={machine} why=moved from {lane}"),
                row.playbook.clone(),
                row.deliverable.clone(),
            );
            if let Err(failure) = attached {
                runtime.fail_successor(&new, &coded_message(&failure));
                drop(reserved);
                return Err(runtime
                    .restart_here(&lane, brief, failure.code, failure.message)
                    .await);
            }
            drop(reserved);
            match runtime.await_started(&new).await {
                Ok(row) => Ok((row, warnings)),
                // An answered refusal: the machine holds no lane, and the mirror has settled the successor.
                Err(failure)
                    if failure.code.is_some() || refused_without_code(&failure.message) =>
                {
                    Err(runtime
                        .restart_here(&lane, brief, failure.code, failure.message)
                        .await)
                }
                // The start is unconfirmed, so the machine may run the lane: nothing restarts here.
                Err(mut failure) => {
                    failure.message = format!(
                        "{}; lane {lane} was not restarted here: check {machine} for {new}, and if it does not run there run `frank lane revive {lane}`",
                        failure.message
                    );
                    Err(failure)
                }
            }
        });
        handoff
            .await
            .map_err(|error| SpawnFailure::from(format!("the lane move failed: {error}")))?
    }

    /// Why `lane` cannot be moved to `machine`, as far as the daemon's own state tells.
    fn move_refusal(&self, lane: &str, machine: &str, session: Option<&str>) -> Option<String> {
        let orch = self.orch.borrow();
        let Some(row) = orch.lane(lane) else {
            return Some(if lane.contains('/') {
                format!("{lane} is a background job, not a lane; a job cannot be moved")
            } else {
                self.missing_lane(lane)
            });
        };
        if row.state != LaneState::Running {
            return Some(self.not_running(lane));
        }
        if let Some(refusal) = orch.owner_refusal(lane, session) {
            return Some(refusal);
        }
        if self.admitting.borrow().contains_key(lane) {
            return Some(format!(
                "lane {lane} is still being placed or moved; try again once it has started"
            ));
        }
        if self.resume_queue.borrow().contains_key(lane) {
            return Some(format!(
                "lane {lane} is queued to resume after a restart; move it once it is running"
            ));
        }
        if let Some(remote) = &row.remote {
            return Some(format!(
                "lane {lane} already runs on {}; only a lane on this machine can be moved",
                remote.row.machine
            ));
        }
        if frank_settings::remote::is_this_machine(self.settings(), machine) {
            return Some(format!(
                "{machine} is this machine; lane {lane} already runs here"
            ));
        }
        if row.shares_checkout {
            return Some(format!(
                "lane {lane} shares its parent's checkout, so it cannot be moved"
            ));
        }
        if !self.worktrees.borrow().contains_key(lane) {
            return Some(format!(
                "lane {lane} has no worktree of its own, so there is no commit to continue from"
            ));
        }
        let children = orch.running_children(lane);
        (children > 0).then(|| {
            format!("lane {lane} has {children} running lane(s) under it; wait for them or cancel them first")
        })
    }

    /// The row and worktree of a lane `move_refusal` passed.
    fn movable(&self, lane: &str) -> Result<(Lane, PathBuf), SpawnFailure> {
        let row = self.orch.borrow().lane(lane).cloned();
        let worktree = self.worktrees.borrow().get(lane).cloned();
        match (row, worktree) {
            (Some(row), Some(worktree)) => Ok((row, worktree)),
            _ => Err(self.not_running(lane).into()),
        }
    }

    /// Why the lane's checkout does not allow a move: the successor starts from a commit on its branch.
    async fn checkout_refusal(&self, row: &Lane, worktree: &Path) -> Option<String> {
        let lane = &row.id;
        let cwd = worktree.display();
        let unreadable =
            || format!("cannot read the git state of {cwd}; lane {lane} was not moved");
        let dir = worktree.to_path_buf();
        let Ok(Ok(head)) = tokio::task::spawn_blocking(move || git_peer::head(&dir)).await else {
            return Some(unreadable());
        };
        let Ok(tip) = git_peer::branch_tip(worktree, lane, row.branch.as_deref()) else {
            return Some(unreadable());
        };
        if head != tip {
            return Some(format!(
                "lane {lane} is on a detached HEAD; commit to its branch first"
            ));
        }
        match crate::lanes::settle::worktree_dirty(worktree.to_path_buf(), true).await {
            Some(false) => None,
            Some(true) => Some(format!(
                "lane {lane} has uncommitted work in {cwd}; have it commit first"
            )),
            None => Some(unreadable()),
        }
    }

    /// Settles a reserved successor that will not be attached, so no row is left running.
    fn fail_successor(&self, successor: &str, why: &str) {
        self.orch
            .borrow_mut()
            .settle(successor, LaneOutcome::Failed(why.to_owned()), None);
    }

    /// Continues the stopped `lane` here, answering the failure that tells the caller where the work is.
    async fn restart_here(
        self: &Rc<Self>,
        lane: &str,
        brief: String,
        code: Option<ErrorCode>,
        why: String,
    ) -> SpawnFailure {
        let row = self.orch.borrow().lane(lane).cloned();
        let mut continued = None;
        if let Some(row) = row
            && self
                .spawn_revive(
                    &row,
                    row.launch_model.clone(),
                    Some(row.chain.clone()),
                    Some(brief),
                    "could not be moved",
                    None,
                    true,
                    None,
                    None,
                )
                .await
                .is_ok()
        {
            continued = self.orch.borrow().successor_of(lane);
        }
        let message = match continued {
            Some(id) => format!("{why}; it continues here as {id}"),
            None => format!(
                "{why}; lane {lane} could not be restarted here: run `frank lane revive {lane}`"
            ),
        };
        SpawnFailure {
            code,
            message,
            refused: false,
        }
    }
}

/// What is left of the lane's caps after what it spent. The request count is not on the row, so that cap starts again.
fn left_of(row: &Lane, now_secs: u64) -> Budget {
    let caps = row.budget;
    let ran = Duration::from_secs(row.started_at.map_or(0, |at| now_secs.saturating_sub(at)));
    caps.clamped_to(BudgetRemainder {
        requests: None,
        input_tokens: caps
            .max_input_tokens
            .map(|max| max.saturating_sub(row.input_tokens.unwrap_or(0))),
        output_tokens: caps
            .max_output_tokens
            .map(|max| max.saturating_sub(row.output_tokens.unwrap_or(0))),
        usd_micros: caps
            .max_usd_micros
            .map(|max| max.saturating_sub(row.cost_micros.unwrap_or(0))),
        wall: caps.max_wall.map(|max| max.saturating_sub(ran)),
        account_usage: None,
    })
}
