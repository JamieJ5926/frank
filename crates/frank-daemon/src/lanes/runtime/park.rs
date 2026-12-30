//! Admission parking: a reviewer spawn refused for a down provider parks in the outage's paused set.

use super::*;

impl LaneRuntime {
    /// The provider a refusal names when it was the provider outage's, else empty. Only
    /// `local_refusal` mints one, so an empty failure parks nothing.
    fn down_provider(failure: &SpawnFailure) -> Option<String> {
        failure
            .message
            .strip_prefix("provider ")?
            .strip_suffix(" is down: no lane is admitted on it until a probe answers")
            .map(str::to_owned)
    }

    /// The text a parked admission refusal revives from: the task the spawn carried, with its
    /// context joined as the placement brief joins them. A resume carries no task text of its
    /// own, so it revives by resuming its transcript instead.
    fn parked_task(task: &str, context: Option<&str>) -> Option<String> {
        if task.is_empty() {
            return None;
        }
        Some(match context {
            Some(context) if !context.is_empty() => format!("{task}\n{context}"),
            _ => task.to_owned(),
        })
    }

    /// Whether `seat` is the review seat, or a seat the review-roles setting also reads as a
    /// reviewer. The park is for reviewer children only; every other seat keeps the refused
    /// spawn's Failed settle.
    pub(super) fn is_review_seat(&self, seat: &str) -> bool {
        let lanes = self.settings.get::<LanesSettings>();
        seat == lanes.review_seat || seat == lanes.verifier_seat
    }

    /// The async half of an admission, and the one place its failure becomes lane state: a failure after the
    /// reservation settles the lane `Failed` with the message its caller reads. A reviewer spawn refused
    /// for a down provider parks: its row settles `Failed` under the pause text and its lane joins the
    /// outage's paused set, so the answering probe revives it rather than the caller.
    pub(super) async fn finish_admission(
        self: &Rc<Self>,
        admission: Admission,
    ) -> Result<String, SpawnFailure> {
        let lane = admission.lane.clone();
        let seat = admission.seat.clone();
        let task = admission.request.task.clone();
        let context = admission.request.context.clone();
        let pin = admission.pin.as_ref().map(|pin| pin.base.clone());
        let replay_key = admission.replay_key.clone();
        // The admission intent the refusal would otherwise lose: the thinking level the spawn
        // requested and the session file it would have resumed. Both ride the parked pause so
        // the revive spawns with them (see `park_admission_refusal`).
        let thinking = admission.request.thinking;
        let resume = admission.request.resume.clone();
        let verbatim = admission.request.verbatim;
        self.place_and_start(admission)
            .await
            .inspect_err(|failure| {
                // A handover that wrote its lane list already refused this lane's admission; its
                // row is left Running with the Waiting start saved before the first await, so the
                // next daemon runs the admission again instead of settling the lane as lost.
                if self.is_stopping()
                    && failure.message == Self::stopping_refusal().message
                    && self.daemon_dir.join(super::resume_handover::HANDOVER_LANES).exists()
                {
                    return;
                }
                let park = failure.refused && self.is_review_seat(&seat);
                // A parked lane revives only with task text or a saved transcript
                // (`spawn_revive`); parking either-less lane would drop the work. The saved
                // transcript is the row's own or the one the spawn captured in its `resume`,
                // either of which revives even an empty task text. It also revives only
                // locally: `revive_paused` skips a remote row as Unrevivable, so parking one
                // would strand it in the paused set holding its pool slot.
                let revivable = (!task.is_empty()
                    || resume.is_some()
                    || self.orch.borrow().lane(&lane).is_some_and(|r| r.transcript.is_some()))
                    && self.orch.borrow().lane(&lane).is_some_and(|r| r.remote.is_none());
                let provider = park
                    .then(|| Self::down_provider(failure))
                    .flatten()
                    .filter(|_| revivable);
                let parked = match &provider {
                    // Join the outage's paused set before the settle: `settle` overwrites the row's
                    // error, so the pause text `park_admission_refusal` writes is rewritten below.
                    // False when the outage ended first: the row then keeps the plain refusal.
                    Some(provider) => self.park_admission_refusal(
                        &lane,
                        provider,
                        Self::parked_task(&task, context.as_deref()),
                        pin.clone(),
                        thinking,
                        resume.clone(),
                        verbatim,
                    ),
                    None => false,
                };
                if parked && let Some(key) = &replay_key {
                    self.orch.borrow_mut().set_key(&lane, key.clone());
                }
                self.orch.borrow_mut().settle(
                    &lane,
                    LaneOutcome::Failed(coded_message(failure)),
                    None,
                );
                // A parked lane keeps its key so a same-key retry dedups onto it; a plain
                // failure keeps none, so its retry spawns again.
                if !parked {
                    self.orch.borrow_mut().clear_key(&lane);
                }
                if parked {
                    let provider = provider.as_deref().unwrap_or_default();
                    self.orch.borrow_mut().set_error(
                        &lane,
                        format!("provider {provider} is down: {}", crate::lanes::revive::LANE_PAUSED),
                    );
                }
                // The failed admission leaves no saved start behind for a later start to notice.
                self.forget_queued(&lane);
            })
    }

    /// Parks a lane its admission refused for a down provider in the outage's paused set, so the
    /// answering probe revives it (see the callers in the spawn path). `task` is the text the
    /// lane was spawned with and `verbatim` the spawn's own flag, preserved as requested: the
    /// refusal happened before `render_brief` in `place_and_start` (spawn.rs), so a normal goal
    /// (`verbatim: false`) renders through `render_brief` exactly once on revive, while a launch
    /// already verbatim stays unrendered. `thinking` and `transcript` are the spawn's
    /// requested level and captured resume, preserved so the revive runs with them. The caller
    /// settles the lane, and `settle` overwrites the row's error, so this only logs; the caller
    /// rewrites the pause text onto the settled row. Returns whether the lane is parked once this
    /// runs.
    pub(super) fn park_admission_refusal(
        &self,
        lane: &str,
        provider: &str,
        task: Option<String>,
        pin: Option<String>,
        thinking: Option<ThinkingLevel>,
        transcript: Option<PathBuf>,
        verbatim: bool,
    ) -> bool {
        if !self.outage.pause(provider, lane, task, pin, thinking, verbatim, transcript) {
            return false;
        }
        eprintln!(
            "frank-daemon: lane {lane} paused: provider {provider} is down: {}",
            revive::LANE_PAUSED
        );
        true
    }

    /// [`Self::spawn_lane`] pinned to the checkout base `pin` froze at the parked lane's admission, so
    /// its revive runs at the gated head its `review_head` advertises, not the mapped checkout's.
    pub(super) async fn spawn_lane_pinned(
        self: &Rc<Self>,
        request: LaneSpawn,
        budget: Budget,
        pin: Option<String>,
    ) -> Result<String, SpawnFailure> {
        match pin {
            Some(base) => self.admit(request, budget, Some(Pinned { base }), self.cpu_sample.get(), None, None, false, None, None).await.map_err(|failure| SpawnFailure {
                message: coded_message(&failure),
                code: failure.code,
                refused: failure.refused,
            }),
            None => self.spawn_lane(request, budget, None).await,
        }
    }
}
