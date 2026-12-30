use super::*;
use frank_archive::metrics::plan_value::CHATGPT_PROVIDER;
use frank_lanes::children::LengthCut;
use frank_types::AssistantContent;

/// Spend and the final text one lane's model calls produced, read off the turn's events.
#[derive(Default)]
pub(in crate::lanes) struct Accum {
    pub(super) output: Option<String>,
    /// The text of the run's last assistant message, empty when it carried none. `output` keeps an
    /// earlier message's text when a later stop is silent, so the verdict check reads this instead.
    pub(super) last_text: String,
    /// The grand total: input, output, cache reads and cache writes.
    pub(super) tokens: Option<u64>,
    /// The same spend broken down, when a reply carried any of the four counts.
    split: Option<TokenSplit>,
    /// Only cost from providers other than the shipped ChatGPT plan-login provider: the money
    /// the lane USD budget counts.
    cost_nano: Option<i64>,
    /// What has already gone onto the lane's row, so a running lane's row carries the tokens and
    /// the price it has spent so far rather than only the totals it settles with.
    reported_tokens: u64,
    reported_split: TokenSplit,
    reported_cost_micros: u64,
    /// The error the last assistant reply ended with, when the provider call failed.
    pub(super) stop_error: Option<String>,
    /// The length cut of the last assistant reply, when it stopped at its length limit. `None` for any other stop, so
    /// it describes the last reply, as `last_text` does.
    pub(super) length_cut: Option<LengthCut>,
    /// Text streamed for the reply in flight, from `TextDelta` events since the last start or
    /// end. A turn dropped before its `MessageEnd` loses `output`/`last_text`, so this is the
    /// only record of what was said; the settle persists it on a cancelled or failed outcome.
    streamed: String,
    /// The budget axes this run has already been warned about, by the name the warning gives them and
    /// the cap it was about, so each axis steers once per run and cap.
    warned: BTreeSet<(&'static str, Option<u64>)>,
}

impl Accum {
    /// Records a warning about `cap` on `axis`, returning whether this is the run's first for it.
    pub(super) fn first_warning(&mut self, axis: &'static str, cap: Option<u64>) -> bool {
        self.warned.insert((axis, cap))
    }

    pub(in crate::lanes) fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageUpdate {
                event: frank_types::AssistantMessageEvent::TextDelta { delta, .. },
            } => {
                self.streamed.push_str(delta);
                return;
            }
            AgentEvent::MessageStart { .. } => self.streamed.clear(),
            _ => {}
        }
        let AgentEvent::MessageEnd {
            message: Message::Assistant(message),
        } = event
        else {
            return;
        };
        // The ended reply's text is now in `output`/`last_text`; the streamed copy is spent.
        self.streamed.clear();
        self.stop_error = match message.stop_reason {
            frank_types::StopReason::Error => {
                Some(message.error_message.clone().unwrap_or_else(|| {
                    "The child stopped with an error and gave no message.".to_owned()
                }))
            }
            frank_types::StopReason::Refusal => Some(
                message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| frank_types::refusal_line(&message.model, "")),
            ),
            _ => None,
        };
        self.length_cut = (message.stop_reason == frank_types::StopReason::Length).then(|| LengthCut {
            output: message.usage.output,
            reasoning: message.usage.reasoning,
        });
        let text = reply_text(&message.content);
        if !text.trim().is_empty() {
            self.output = Some(text.clone());
        }
        self.last_text = text;
        if let Some(total) = message.usage.total_tokens {
            self.tokens = Some(self.tokens.unwrap_or(0) + total);
        }
        let usage = &message.usage;
        if usage.input.is_some()
            || usage.output.is_some()
            || usage.cache_read.is_some()
            || usage.cache_write.is_some()
        {
            let split = self.split.get_or_insert_default();
            split.input += usage.input.unwrap_or(0);
            split.output += usage.output.unwrap_or(0);
            split.cached += usage.cache_read.unwrap_or(0) + usage.cache_write.unwrap_or(0);
        }
        let costs = [
            message.usage.cost.input,
            message.usage.cost.output,
            message.usage.cost.cache_read,
            message.usage.cost.cache_write,
        ];
        if message.provider != CHATGPT_PROVIDER {
            for cost in costs.into_iter().flatten() {
                self.cost_nano = Some(self.cost_nano.unwrap_or(0) + cost.0);
            }
        }
    }

    /// The text streamed for a reply that never reached its `MessageEnd`, when it carries any:
    /// what a cancelled or failed turn said before it stopped. `None` once a reply has ended,
    /// since `output`/`last_text` then hold its text and the chat has saved it.
    pub(super) fn partial_text(&self) -> Option<String> {
        (!self.streamed.trim().is_empty()).then(|| self.streamed.clone())
    }

    /// Nano-USD to micro-USD, rounding down. `None` when the provider reported no cost.
    pub(super) fn cost_micros(&self) -> Option<u64> {
        self.cost_nano
            .map(|nano| u64::try_from(nano / 1000).unwrap_or(0))
    }

    /// The spend the lane's row does not carry yet. Each call consumes what it returns, so the sum of
    /// every call's answer is the total: a whole micro-dollar is only spent once, and a lane's row
    /// never double counts a reply.
    pub(super) fn unreported(&mut self) -> Spend {
        let tokens = self
            .tokens
            .unwrap_or(0)
            .saturating_sub(self.reported_tokens);
        self.reported_tokens = self.reported_tokens.saturating_add(tokens);
        let now = self.split.unwrap_or_default();
        let before = self.reported_split;
        self.reported_split = now;
        let delta = TokenSplit {
            input: now.input.saturating_sub(before.input),
            output: now.output.saturating_sub(before.output),
            cached: now.cached.saturating_sub(before.cached),
        };
        let split = (self.split.is_some() && !delta.is_zero()).then_some(delta);
        let micros = self.cost_micros().unwrap_or(0);
        let cost = micros.saturating_sub(self.reported_cost_micros);
        self.reported_cost_micros = self.reported_cost_micros.saturating_add(cost);
        Spend {
            tokens,
            split,
            cost_micros: (cost > 0).then_some(cost),
        }
    }
}

/// Whether a cancelled or failed settle must write `partial` into the session: it is text the
/// saved session does not already carry as its last assistant text. `session_last` is `None`
/// when the session could not be read; losing the text is worse than a duplicate, so it writes.
pub(super) fn partial_needs_append(partial: Option<&str>, session_last: Option<&str>) -> bool {
    let Some(partial) = partial.filter(|text| !text.trim().is_empty()) else {
        return false;
    };
    !session_last.is_some_and(|last| last.trim() == partial.trim())
}

/// A reply's text blocks, joined as the streamed deltas join them. Tool calls carry no text.
fn reply_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .filter_map(|content| match content {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

/// The text of the newest saved assistant message that has any, joined as `observe` joins it, so
/// `partial_needs_append` compares like with like. Not the lane's report: a `yield` call's
/// `report` argument is not what the lane said. `None` when there is no file, it does not open,
/// or no reply carries text.
pub(super) fn session_last_assistant_text(path: Option<&Path>) -> Option<String> {
    let session = SessionManager::open_read_only(path?).ok()?;
    session
        .branch_messages_newest_first()
        .map_while(Result::ok)
        .find_map(|message| {
            let Message::Assistant(reply) = message else {
                return None;
            };
            Some(reply_text(&reply.content)).filter(|text| !text.trim().is_empty())
        })
}

