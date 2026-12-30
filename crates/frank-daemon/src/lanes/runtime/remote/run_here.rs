//! The one fallback for a lane `auto_place` sent to a machine that holds no lane for it: it runs here,
//! under the id its caller holds, whoever started it. `LaneRuntime::run_here` keeps the reserved
//! spawn only while the machine cannot hold the lane: `place_and_start` puts it there for a machine
//! it picked itself, and a spawn the machine accepted or may have accepted takes it out.
//! A restart builds the kept spawn again from the lane's saved start (`keep_home`) when nothing was sent;
//! without one the lane is ended (`end_unsent`).

use super::*;
use super::super::queued::Home;

/// What the saved start holds of a kept spawn beside the request its machine is sent.
pub(super) fn home_of(kept: &Admission) -> Home {
    Home {
        task: Some(kept.request.task.clone()),
        context: kept.request.context.clone(),
        agent: kept.request.agent.clone(),
        board: kept.request.board.clone(),
        isolated: kept.request.isolated,
        shared: kept.request.shared,
        report_to: kept.request.report_to.clone(),
        approval_mode: kept.request.approval_mode,
        replay_key: kept.replay_key.clone(),
        disk_floor_exempt: kept.disk_floor_exempt,
    }
}

impl LaneRuntime {
    /// Keep the spawn of a restored lane that was never sent, as `place_and_start` kept it, so that
    /// `run_here` still covers it. A lane `auto_place` did not pick saved no `home` and is kept nothing.
    pub(super) fn keep_home(
        &self,
        lane: &str,
        remote: &Remote,
        saved: &PlacedStart,
        group: Option<(String, usize)>,
    ) {
        let Some(home) = &saved.home else {
            return;
        };
        let Some((seat, parent, chain, role_routes, budget, hub_cwd, approval_target)) = self
            .orch
            .borrow()
            .lane(lane)
            .map(|row| {
                (
                    row.seat.clone(),
                    row.parent.clone(),
                    row.chain.clone(),
                    row.role_routes.clone(),
                    row.budget,
                    row.hub_cwd.clone(),
                    row.approval_target.clone(),
                )
            })
        else {
            return;
        };
        let wire = saved.request.clone();
        let cwd = remote.source.clone();
        let request = LaneSpawn {
            delegation: wire.delegation,
            gate_handoff: wire.gate_handoff,
            result_check: wire.result_check,
            // Only the local row carries the chat's journal, never the peer request.
            approval_target,
            verbatim: wire.goal.is_none(),
            task: home.task.clone().unwrap_or(wire.task),
            role: Some(seat.clone()),
            parent,
            label: wire.label.unwrap_or_default(),
            queued_at_ms: wire.queued_at_ms,
            model: wire.model,
            model_grants: BTreeMap::new(),
            // The row's, not the wire's: a lane brought home runs this machine's settings again.
            role_routes,
            chain,
            thinking: wire.thinking,
            approval_mode: home.approval_mode,
            priority: wire.priority,
            write: wire.write,
            cwd: Some(cwd.clone()),
            agent: home.agent.clone(),
            concurrency: group,
            transcripts: Some(remote.transcripts.clone()),
            resume: None,
            board: home.board.clone(),
            profile: wire.profile,
            trust: wire.trust,
            machine: None,
            context: home.context.clone().or(wire.context),
            delegable: wire.delegable,
            width: wire.width,
            width_cap: wire.width_cap,
            reviewers: wire.reviewers,
            isolated: home.isolated,
            shared: home.shared,
            tools: wire.tools,
            budget: SpawnBudget::default(),
            review_head: wire.review_head,
            revive: None,
            report_to: home.report_to.clone(),
            hub_cwd,
        };
        let kept = Admission {
            lane: lane.to_owned(),
            request,
            budget,
            pin: Some(Pinned { base: remote.row.base.clone() }),
            replay_key: home.replay_key.clone(),
            named: None,
            not_auto: None,
            for_load: false,
            parent_machine: None,
            worktree_from: None,
            seat,
            cwd,
            local_checked: false,
            disk_floor_exempt: home.disk_floor_exempt,
            written: Box::pin(async { Ok(()) }),
            fell_back: None,
            waits: None,
            may_wait: true,
        };
        self.run_here.borrow_mut().insert(lane.to_owned(), kept);
    }

    /// End a mirror a restart left with nothing sent to its machine, and tell its parent: a spawned
    /// lane's parent by mail, a `task` child's parent through the wait that follows the row. The mail
    /// is only owed on the row here; `post_owed_mail`, which runs later in the same start, sends it off
    /// the daemon loop, and a daemon that dies before then posts it at its next start.
    pub(super) fn end_unsent(self: &Rc<Self>, lane: &str, remote: &Remote) {
        let failure = format!(
            "interrupted: the daemon restarted before {} accepted the spawn; spawn again with the same key",
            remote.row.machine
        );
        let mail = self.row_mail(lane, &remote.source);
        let post = mail.as_ref().filter(|mail| mail.post_report).map(|mail| {
            (
                mail,
                self.report_recipient(lane, mail),
                format!("{lane} failed: {failure}"),
            )
        });
        if let Some((mail, to, text)) = &post {
            let owed = MailOwed {
                to: to.clone(),
                dir: mail.hub.dir().to_path_buf(),
                text: text.clone(),
                since_ms: now_ms(),
            };
            self.orch.borrow_mut().owe_mail(lane, owed);
        }
        self.orch
            .borrow_mut()
            .settle(lane, LaneOutcome::Failed(failure), None);
        self.forget_queued(lane);
        if let Some(mail) = &mail {
            mail.hub.close_agent(&mail.agent);
        }
    }

    /// Start `lane` on this machine after its machine did not take it, `why` naming what stopped it.
    /// False when the lane stays where it is: its caller named the machine, the machine may hold it,
    /// or the lane already ended. The caller then settles it.
    pub(in crate::lanes::runtime) fn run_here(self: &Rc<Self>, lane: &str, why: &str) -> bool {
        if !self.is_running(lane) {
            return false;
        }
        let Some(remote) = self.remote_of(lane) else {
            return false;
        };
        let Some(mut admission) = self.run_here.borrow_mut().remove(lane) else {
            return false;
        };
        let machine = remote.row.machine;
        eprintln!(
            "frank-daemon: {machine} did not take the auto-placed lane ({why}); it runs here"
        );
        admission.fell_back = Some(format!(
            "placed=local why=auto-placed on {machine}, which refused: {why}"
        ));
        {
            let mut orch = self.orch.borrow_mut();
            orch.bring_home(lane, admission.cwd.clone(), admission.request.approval_mode);
            // The mirror took the spawn's key for the machine; a local lane carries only its own.
            match &admission.replay_key {
                Some(key) => orch.set_key(lane, key.clone()),
                None => orch.clear_key(lane),
            }
        }
        // `follow` and `wait_settled` wait on this before they read the lane's live entry.
        self.admitting
            .borrow_mut()
            .insert(lane.to_owned(), watch::channel(false).0);
        let runtime = Rc::clone(self);
        let lane = lane.to_owned();
        crate::slow_step::spawn_named("remote_run_here", async move {
            let Err(failure) = runtime.settle_admission(admission).await else {
                return;
            };
            // The admission settled the row; this tells whoever already waits on the mirror.
            let mail = runtime.row_mail(&lane, &remote.source);
            let outcome = LaneOutcome::Failed(coded_message(&failure));
            // Kept before the next await, so `await_started`, which the admission's end woke, reads it
            // and answers the spawn with the failure.
            runtime
                .refusals
                .borrow_mut()
                .home
                .insert(lane.clone(), failure);
            runtime
                .finish(&lane, outcome, None, mail.as_ref(), true)
                .await;
        });
        true
    }
}
