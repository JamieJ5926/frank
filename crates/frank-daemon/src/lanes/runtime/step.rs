//! A lane runs on its seat's cheaper step-down model, steps up to the seat's own model when
//! the cheap one fails, and later tries the cheap one again. Signals only record a wanted move;
//! [`LaneRuntime::make_step`] performs it.

use frank_agent::stream::OutageWait;
use frank_tools_lanes::tools::task::STEP_DOWN_GRANT;
use frank_types::StopReason;

use super::*;

struct Move {
    to: Step,
    reason: String,
}

/// The limits a lane steps by, as its settings stood when it started.
#[derive(Clone, Copy)]
struct Limits {
    up_tool_errors: u32,
    down_clean_turns: u32,
    down_returns: u32,
}

/// One running lane's stepping state. It lives on the lane's `Live` entry, so it dies with the lane.
pub(super) struct Stepping {
    down: String,
    up: String,
    at: Step,
    wanted: Option<Move>,
    limits: Limits,
    returns: u32,
    tool_errors: u32,
    clean_turns: u32,
    /// A tool call failed in the turn now running on the stronger model.
    dirty: bool,
    /// The returns are spent, so no further step down is asked for.
    closed: bool,
    /// Held over a switch, so two callers never swap at once.
    lock: Rc<tokio::sync::Mutex<()>>,
}

impl Stepping {
    fn new(down: String, up: String, at: Step, limits: Limits) -> Self {
        Self {
            down,
            up,
            at,
            wanted: None,
            limits,
            returns: 0,
            tool_errors: 0,
            clean_turns: 0,
            dirty: false,
            closed: false,
            lock: Rc::default(),
        }
    }

    fn want(&mut self, to: Step, reason: String) {
        self.wanted = Some(Move { to, reason });
    }

    /// A top-level tool call ended. `limit` 0 turns the error signal off. True when a move waits.
    fn tool_ended(&mut self, failed: bool, limit: u32) -> bool {
        match self.at {
            Step::Down if failed => {
                self.tool_errors += 1;
                if limit > 0 && self.tool_errors >= limit {
                    self.want(
                        Step::Up,
                        format!("{} tool-call errors in a row", self.tool_errors),
                    );
                }
            }
            Step::Down => self.tool_errors = 0,
            Step::Up => self.dirty |= failed,
        }
        self.wanted.is_some()
    }

    /// A turn ended. `limit` 0 turns the clean-turn signal off. True when a move waits.
    fn turn_ended(&mut self, failed: bool, limit: u32) -> bool {
        if self.at == Step::Up {
            if failed || self.dirty {
                self.clean_turns = 0;
            } else {
                self.clean_turns += 1;
            }
            self.dirty = false;
            if limit > 0 && self.clean_turns >= limit && !self.closed {
                self.want(Step::Down, format!("{} clean turns", self.clean_turns));
                self.clean_turns = 0;
            }
        }
        self.wanted.is_some()
    }

    /// A reviewer child `by` of this lane settled with the verdict `word`.
    fn verdict(&mut self, word: &str, by: &str) {
        match (word, self.at) {
            ("FAIL" | "FINDINGS", Step::Down) => {
                self.want(Step::Up, format!("FAIL review by {by}"));
            }
            ("FAIL" | "FINDINGS", Step::Up) => {
                self.clean_turns = 0;
                self.wanted = None;
            }
            ("PASS", Step::Up) if !self.closed => {
                self.want(Step::Down, format!("PASS review by {by}"));
            }
            _ => {}
        }
    }
}

/// `text` as one log line of at most 200 characters.
fn one_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

fn log_swap(lane: &str, from: &str, to: &str, step: Step, reason: &str) {
    let way = match step {
        Step::Down => "down",
        Step::Up => "up",
    };
    eprintln!(
        "frank: lane {lane}: model swap {from} -> {to}: step {way}: {}",
        one_line(reason)
    );
}

fn log_kept(lane: &str, on: &str, step: Step, to: &str, why: &str) {
    let way = match step {
        Step::Down => "down",
        Step::Up => "up",
    };
    eprintln!(
        "frank: lane {lane}: model kept {on}: step {way} to {to} refused: {}",
        one_line(why)
    );
}

/// The catalog's `provider/id` for `id`.
pub(super) fn canonical(generation: &Generation, id: &str) -> anyhow::Result<String> {
    let row = match generation.settings().default_provider.as_deref() {
        Some(provider) if !id.contains('/') => generation.catalog.find(&format!("{provider}/{id}")),
        _ => generation.catalog.find(id),
    }?;
    Ok(format!("{}/{}", row.model.provider, row.model.id))
}

impl LaneRuntime {
    /// The step-down model for `seat`: the `stepDown:<seat>` grant on `lane`'s row, else its
    /// `task.stepDown` entry in `task`.
    pub(super) fn step_down_setting(
        &self,
        lane: &str,
        seat: &str,
        task: &TaskSettings,
    ) -> Option<String> {
        let granted = self.orch.borrow().lane(lane).and_then(|row| {
            row.model_grants
                .get(&format!("{STEP_DOWN_GRANT}{seat}"))
                .cloned()
        });
        granted.or_else(|| task.step_down.get(seat).cloned())
    }

    /// Whether `asked` only carries over the step-down model the settled lane `from` ended on:
    /// `from`'s spawn named no model, and both its last model and `asked` are its seat's step-down
    /// model.
    pub(super) fn carries_step_down(&self, from: &str, asked: &str) -> bool {
        let (seat, ended, cwd, profile, trust) = {
            let orch = self.orch.borrow();
            let Some(row) = orch.lane(from).filter(|row| row.launch_model.is_none()) else {
                return false;
            };
            let cwd = row.cwd.clone().filter(|dir| dir.is_dir());
            let (Some(ended), Some(cwd)) = (row.model.clone(), cwd.or_else(|| row.project.clone()))
            else {
                return false;
            };
            (row.seat.clone(), ended, cwd, row.profile.clone(), row.trust)
        };
        let Ok(shared) = self.host_shared(&cwd, profile.as_deref(), trust) else {
            return false;
        };
        let generation = shared.generation();
        let task = generation.settings().get::<TaskSettings>();
        let Some(setting) = self.step_down_setting(from, &seat, task) else {
            return false;
        };
        let Ok(down) = canonical(&generation, &setting) else {
            return false;
        };
        [ended.as_str(), asked]
            .into_iter()
            .all(|id| canonical(&generation, id).is_ok_and(|id| id == down))
    }

    /// The model another machine sent for `seat`, when `lane` steps down from it: `lane` is a helper in a
    /// placed tree, the tree grants the seat a step-down model, and `chain` is the seat's route as sent.
    fn sent_model(&self, lane: &str, seat: &str, chain: &[String]) -> Option<String> {
        let orch = self.orch.borrow();
        let row = orch.lane(lane)?;
        let steps = row.parent.is_some()
            && row
                .model_grants
                .contains_key(&format!("{STEP_DOWN_GRANT}{seat}"))
            && row
                .role_routes
                .get(seat)
                .is_some_and(|route| route.models == chain);
        chain.first().filter(|_| steps).cloned()
    }

    /// The seat's own first model, `sent` when another machine sent it, and the step-down model
    /// `setting` names, both as the catalog names them. The outer error is the seat's model, the inner
    /// one the step-down model.
    fn step_models(
        generation: &Generation,
        seat: &str,
        sent: Option<String>,
        setting: &str,
    ) -> anyhow::Result<(String, anyhow::Result<String>)> {
        let first = sent
            .or_else(|| {
                let row = generation.seats.seats.iter().find(|row| row.name == seat)?;
                frank_runtime::runtime::launch_models(row, None, generation)
                    .models
                    .into_iter()
                    .next()
            })
            .ok_or_else(|| anyhow::anyhow!("seat {seat} names no model"))?;
        Ok((
            canonical(generation, &first)?,
            canonical(generation, setting),
        ))
    }

    /// The model the lane launches on: its step-down model when stepping starts `Down`, else
    /// `model` as it came. A lane that carries a chain steps only from a [`Self::sent_model`]. A launch on
    /// the step-down model empties `chain`, since a chat walks the chain it is given and not the model.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_step(
        &self,
        lane: &str,
        seat: &str,
        model: Option<String>,
        chain: &mut Vec<String>,
        resumed: bool,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
    ) -> Option<String> {
        if model.is_some() {
            return model;
        }
        let sent = self.sent_model(lane, seat, chain);
        if !chain.is_empty() && sent.is_none() {
            return model;
        }
        // A held lane that runs again keeps the state it has.
        if self
            .live
            .borrow()
            .get(lane)
            .is_none_or(|live| live.step.is_some())
        {
            return model;
        }
        // The launch reports a generation that does not load.
        let Ok((_, shared)) = self.host_shared_off_thread(cwd, profile, trust).await else {
            return model;
        };
        let generation = shared.generation();
        let task = generation.settings().get::<TaskSettings>();
        let Some(setting) = self.step_down_setting(lane, seat, task) else {
            return model;
        };
        let (up, down) = match Self::step_models(&generation, seat, sent, &setting) {
            Ok((up, Ok(down))) => (up, down),
            Ok((up, Err(error))) => {
                log_kept(lane, &up, Step::Down, &setting, &format!("{error:#}"));
                return model;
            }
            Err(error) => {
                log_kept(
                    lane,
                    "the seat's model",
                    Step::Down,
                    &setting,
                    &format!("{error:#}"),
                );
                return model;
            }
        };
        if down == up {
            return model;
        }
        // A resumed lane goes back to whichever side its row last ran on.
        let at = if !resumed
            || self
                .orch
                .borrow()
                .lane(lane)
                .is_some_and(|row| row.model.as_deref() == Some(down.as_str()))
        {
            Step::Down
        } else {
            Step::Up
        };
        if !resumed {
            log_swap(lane, &up, &down, Step::Down, "lane start");
        } else if at == Step::Up {
            // A revived lane's first start: its row has no session file yet, so this logs once.
            let revived_after_down = {
                let orch = self.orch.borrow();
                let prior = orch
                    .lane(lane)
                    .filter(|row| row.transcript.is_none())
                    .and_then(|row| row.revived_from.as_deref())
                    .and_then(|from| orch.lane_or_archived(from));
                prior.is_some_and(|prior| prior.model.as_deref() == Some(down.as_str()))
            };
            if revived_after_down {
                log_swap(lane, &down, &up, Step::Up, "revived after the cheaper model");
            }
        }
        let launch = (at == Step::Down).then(|| down.clone());
        if let Some(live) = self.live.borrow_mut().get_mut(lane) {
            let limits = Limits {
                up_tool_errors: task.step_up_tool_errors,
                down_clean_turns: task.step_down_clean_turns,
                down_returns: task.step_down_returns,
            };
            live.step = Some(Stepping::new(down, up, at, limits));
        }
        if launch.is_some() {
            chain.clear();
        }
        launch
    }

    /// The step the lane stands on, `None` when it is not stepping.
    pub(super) fn step_at(&self, lane: &str) -> Option<Step> {
        self.live
            .borrow()
            .get(lane)
            .and_then(|live| live.step.as_ref())
            .map(|step| step.at)
    }

    /// Whether the lane is stepping and stands at `at`.
    pub(super) fn step_is(&self, lane: &str, at: Step) -> bool {
        self.step_at(lane) == Some(at)
    }

    /// The two models the lane steps between, the seat's own and then the cheaper one, `None` when it is not
    /// stepping. Its chat takes them, so each model call names its step.
    pub(super) fn step_pair(&self, lane: &str) -> Option<(String, String)> {
        self.live
            .borrow()
            .get(lane)
            .and_then(|live| live.step.as_ref())
            .map(|step| (step.up.clone(), step.down.clone()))
    }

    /// Records that the lane should move to the seat's own model.
    pub(super) fn want_step_up(&self, lane: &str, reason: String) {
        if let Some(step) = self
            .live
            .borrow_mut()
            .get_mut(lane)
            .and_then(|live| live.step.as_mut())
        {
            step.want(Step::Up, reason);
        }
    }

    /// The outage wait the lane's chat takes. A lane stepped down takes none: a provider failure
    /// there ends the run, which steps it up.
    pub(super) fn step_outage_wait(&self, lane: &str) -> Option<Rc<dyn OutageWait>> {
        if self.step_is(lane, Step::Down) {
            return None;
        }
        Some(Rc::new(outage::LaneWait::new(
            Rc::clone(&self.outage),
            Duration::from_millis(self.settings().get::<RetrySettings>().outage_probe_ms),
        )))
    }

    /// Feeds one turn event to the lane's stepping. True when a move waits to be made.
    pub(super) fn step_signal(&self, lane: &str, event: &AgentEvent) -> bool {
        let mut live = self.live.borrow_mut();
        let Some(step) = live.get_mut(lane).and_then(|live| live.step.as_mut()) else {
            return false;
        };
        let limits = step.limits;
        match event {
            AgentEvent::ToolExecutionEnd {
                nested: false,
                result,
                ..
            } => step.tool_ended(result.is_error, limits.up_tool_errors),
            AgentEvent::TurnEnd { message, .. } => step.turn_ended(
                matches!(
                    message.stop_reason,
                    StopReason::Error | StopReason::Aborted | StopReason::Refusal
                ),
                limits.down_clean_turns,
            ),
            _ => false,
        }
    }

    /// Hands a settling reviewer's verdict to the lane that spawned it.
    pub(super) async fn step_on_review(&self, lane: &str, seat: &str, session: Option<PathBuf>) {
        if seat != self.settings().get::<LanesSettings>().review_seat {
            return;
        }
        let parent = self.orch.borrow().lane(lane).and_then(|row| row.parent.clone());
        let Some(parent) = parent else {
            return;
        };
        if self
            .live
            .borrow()
            .get(&parent)
            .is_none_or(|live| live.step.is_none())
        {
            return;
        }
        let Some(session) = session else {
            return;
        };
        let word = tokio::task::spawn_blocking(move || {
            frank_session::session::lane_report::transcript_verdict_word(&session)
        })
        .await;
        if let Ok(Some(word)) = word
            && let Some(step) = self
                .live
                .borrow_mut()
                .get_mut(&parent)
                .and_then(|live| live.step.as_mut())
        {
            step.verdict(&word, lane);
        }
    }

    /// Makes the move the lane wants, if any. True when the lane changed sides.
    pub(super) async fn make_step(self: &Rc<Self>, lane: &str) -> bool {
        let lock = self
            .live
            .borrow()
            .get(lane)
            .and_then(|live| live.step.as_ref())
            .map(|step| Rc::clone(&step.lock));
        let Some(lock) = lock else {
            return false;
        };
        let _guard = lock.lock().await;
        let (chat, to, reason, on, model) = {
            let mut live = self.live.borrow_mut();
            let Some(live) = live.get_mut(lane) else {
                return false;
            };
            let (Some(chat), Some(step)) = (live.chat.clone(), live.step.as_mut()) else {
                return false;
            };
            let Some(Move { to, reason }) = step.wanted.take() else {
                return false;
            };
            if to == step.at {
                return false;
            }
            let (on, model) = match to {
                Step::Down => (step.up.clone(), step.down.clone()),
                Step::Up => (step.down.clone(), step.up.clone()),
            };
            if to == Step::Down && step.returns >= step.limits.down_returns {
                step.closed = true;
                log_kept(
                    lane,
                    &on,
                    to,
                    &model,
                    &format!("{} returns spent", step.returns),
                );
                return false;
            }
            (chat, to, reason, on, model)
        };
        if to == Step::Down {
            let provider = outage::provider_of_model(&model);
            if self.outage.is_down(provider) {
                log_kept(
                    lane,
                    &on,
                    to,
                    &model,
                    &format!("provider {provider} is down"),
                );
                return false;
            }
        }
        // A step stays with the provider of the lane's replies; only a chosen move leaves it.
        if let Some(provider) = chat.kept_provider()
            && provider != outage::provider_of_model(&model)
        {
            log_kept(
                lane,
                &on,
                to,
                &model,
                &format!("the lane has replies from {provider}"),
            );
            return false;
        }
        let (from, switched) = match self.switch_model(lane, &chat, &model, None, false).await {
            Ok(swap) => swap,
            Err(error) => {
                log_kept(lane, &on, to, &model, &error);
                return false;
            }
        };
        if let Some(step) = self
            .live
            .borrow_mut()
            .get_mut(lane)
            .and_then(|live| live.step.as_mut())
        {
            step.at = to;
            step.tool_errors = 0;
            step.clean_turns = 0;
            step.dirty = false;
            if to == Step::Down {
                step.returns += 1;
            }
        }
        chat.set_outage_wait(self.step_outage_wait(lane));
        log_swap(lane, &from, &switched, to, &reason);
        true
    }
}
