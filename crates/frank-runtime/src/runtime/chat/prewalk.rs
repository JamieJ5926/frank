//! The `--prewalk` pass: a run's replies come from `prewalk.model` until the first successful call
//! of a `prewalk.switchOn` tool or the `prewalk.maxCalls`-th reply, and from then on from the seat
//! the chat moved away from. The pass is a session record, so a resume knows the seat.

use frank_session::session::prewalk::{HandOver, PrewalkPass};
use frank_settings::prewalk::PrewalkSettings;

use super::*;

/// The model a pass runs on, and the level `prewalk.effort` names.
pub(crate) struct PrewalkModel {
    row: ModelRow,
    effort: Option<ThinkingLevel>,
}

/// What this process moved away from, held only while the chat is on the prewalk model.
pub(crate) struct Seat {
    row: ModelRow,
    route: ChatRoute,
    thinking: ThinkingLevel,
}

/// The model and effort the `prewalk.*` settings name, or why `--prewalk` cannot use them.
pub(crate) fn prewalk_model(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
) -> Result<PrewalkModel> {
    let prewalk = settings.get::<PrewalkSettings>();
    ensure!(
        !prewalk.model.is_empty(),
        "`--prewalk` needs a model: the setting `prewalk.model` is empty"
    );
    let row = catalog::find(&prewalk.model, agent_dir).context("the setting `prewalk.model`")?;
    let effort = Some(prewalk.effort.as_str())
        .filter(|name| !name.is_empty())
        .map(|name| {
            ThinkingLevel::from_name(name).with_context(|| {
                format!("the setting `prewalk.effort` is not a thinking level: {name}")
            })
        })
        .transpose()?;
    Ok(PrewalkModel { row, effort })
}

/// The seat model and level name a walking pass hands over to. A resume restores these, not the
/// prewalk model and level the session last recorded.
pub(crate) fn walking_seat(pass: &PrewalkPass) -> Option<(&str, &str)> {
    match pass {
        PrewalkPass::Walking {
            seat,
            seat_thinking,
            ..
        } => Some((seat, seat_thinking)),
        _ => None,
    }
}

/// Records where the pass stands once a resume has chosen `row` and `asked`: a run with `--prewalk`
/// keeps walking towards them and one without ends the pass. Returns the warning for a run that asks
/// for a pass the session has finished.
pub(crate) fn resume_pass(
    session: &mut SessionManager,
    pass: &PrewalkPass,
    prewalk: bool,
    row: &ModelRow,
    asked: ThinkingLevel,
) -> Result<Option<String>> {
    let next = match *pass {
        PrewalkPass::Walking { calls, .. } if prewalk => walking_pass(row, asked, calls),
        PrewalkPass::Walking { .. } => PrewalkPass::HandedOver {
            reason: HandOver::Resumed,
        },
        PrewalkPass::HandedOver { reason } if prewalk => {
            return Ok(Some(format!(
                "prewalk: this session's pass already handed over ({}); the run stays on {}/{}",
                reason.name(),
                row.model.provider,
                row.model.id
            )));
        }
        PrewalkPass::HandedOver { .. } | PrewalkPass::Off => return Ok(None),
    };
    session.append_prewalk_pass(&next)?;
    Ok(None)
}

/// The record of a pass that hands over to `seat` at `thinking`, `calls` replies in.
fn walking_pass(seat: &ModelRow, thinking: ThinkingLevel, calls: u64) -> PrewalkPass {
    PrewalkPass::Walking {
        seat: format!("{}/{}", seat.model.provider, seat.model.id),
        seat_thinking: thinking.name().to_owned(),
        calls,
    }
}

impl Chat {
    /// Moves a `--prewalk` run to the prewalk model before its first request, keeping the seat to
    /// hand back. The pass is recorded first, so a run killed in between still resumes on the seat.
    pub(super) async fn start_prewalk(&self) -> Result<()> {
        if !self.overrides.prewalk || self.lane.is_some() || self.prewalk.borrow().is_some() {
            return Ok(());
        }
        let pass = self.session.borrow().prewalk_pass()?;
        let thinking = self.asked.get();
        match pass {
            PrewalkPass::HandedOver { .. } => return Ok(()),
            PrewalkPass::Off => {
                let next = walking_pass(&self.row.borrow(), thinking, 0);
                self.session.borrow_mut().append_prewalk_pass(&next)?;
            }
            PrewalkPass::Walking { .. } => {}
        }
        let model = prewalk_model(self.shared.generation().settings(), &self.agent_dir)?;
        let row = self.row.borrow().clone();
        if let Some(effort) = model.effort {
            self.asked.set(effort);
        }
        let (notice, replaced) = self.switch_to_row(model.row, ModelSource::Restored).await?;
        self.warnings.borrow_mut().extend(notice);
        let route = replaced.context("a prewalk pass starts only on an idle chat")?;
        *self.prewalk.borrow_mut() = Some(Seat {
            row,
            route,
            thinking,
        });
        Ok(())
    }

    /// Forwards every event to `on_event`, first counting it against a walking pass.
    pub(super) fn watch_prewalk<'a>(
        &'a self,
        on_event: &'a mut dyn FnMut(AgentEvent),
    ) -> impl FnMut(AgentEvent) + 'a {
        move |event: AgentEvent| {
            if let Err(error) = self.walk(&event) {
                self.warnings
                    .borrow_mut()
                    .push(format!("prewalk: {error:#}"));
            }
            on_event(event);
        }
    }

    /// Hands a walking pass over on the event that ends it, and counts its other replies. A pass the
    /// session no longer records as walking, after a `/model` pick, is dropped and the pick stays.
    fn walk(&self, event: &AgentEvent) -> Result<()> {
        if self.prewalk.borrow().is_none() {
            return Ok(());
        }
        let tool = match event {
            AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } if !result.is_error => Some(tool_name),
            AgentEvent::TurnEnd { .. } => None,
            _ => return Ok(()),
        };
        let generation = self.shared.generation();
        let settings = generation.settings().get::<PrewalkSettings>();
        if tool.is_some_and(|name| !settings.switch_on.contains(name)) {
            return Ok(());
        }
        let PrewalkPass::Walking {
            seat,
            seat_thinking,
            calls,
        } = self.session.borrow().prewalk_pass()?
        else {
            self.prewalk.borrow_mut().take();
            return Ok(());
        };
        if tool.is_some() {
            return self.hand_over(HandOver::Edit);
        }
        let calls = calls + 1;
        if calls >= settings.max_calls {
            return self.hand_over(HandOver::Cap);
        }
        self.session
            .borrow_mut()
            .append_prewalk_pass(&PrewalkPass::Walking {
                seat,
                seat_thinking,
                calls,
            })?;
        Ok(())
    }

    /// Puts the chat back on the seat it moved away from and records why. In a turn the switch takes
    /// effect at the next request.
    fn hand_over(&self, reason: HandOver) -> Result<()> {
        let Some(Seat {
            row,
            route,
            thinking,
        }) = self.prewalk.borrow_mut().take()
        else {
            return Ok(());
        };
        self.asked.set(thinking);
        let (notice, _) =
            self.switch_row(row, route, ModelSource::Restored, !self.in_turn.get())?;
        self.warnings.borrow_mut().extend(notice);
        self.session
            .borrow_mut()
            .append_prewalk_pass(&PrewalkPass::HandedOver { reason })?;
        Ok(())
    }
}
