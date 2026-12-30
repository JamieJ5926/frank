//! The repeat reminder: advice to a model that keeps making the same tool call, or keeps going
//! round the same short cycle of calls with the same results. Nothing here blocks a call.

use std::collections::VecDeque;

use frank_tool_trait::types::{AgentTool, ToolPolicy};
use frank_types::{JsonObject, ToolCall, ToolResultMessage};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::agent_loop::find_tool;
use crate::offered_definitions::strip_intent;

/// One call as the chain compares it.
struct Seen {
    name: String,
    /// The canonical arguments, without the injected `intent`.
    arguments: String,
    /// The digest of the call's result. `None` when the call has no result.
    result: Option<[u8; 32]>,
}

/// The last calls of one run and how far each period has repeated.
#[derive(Default)]
pub(crate) struct RepeatChain {
    /// At most the longest period's number of calls, newest last.
    recent: VecDeque<Seen>,
    /// `matched[p - 1]` counts the calls in a row, ending at the newest, that equal the call `p`
    /// before them.
    matched: Vec<usize>,
}

impl RepeatChain {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Counts one call. Every period compares name, arguments and result. When either call has no
    /// result, period 1 compares name and arguments and longer periods do not match.
    fn advance(&mut self, call: Seen, longest: usize) {
        let longest = longest.max(1);
        // Only periods the history can hold yet, so a huge setting costs nothing up front.
        self.matched
            .resize(longest.min(self.recent.len().max(1)), 0);
        for (index, matched) in self.matched.iter_mut().enumerate() {
            let period = index + 1;
            let same = self
                .recent
                .len()
                .checked_sub(period)
                .and_then(|at| self.recent.get(at))
                .is_some_and(|earlier| {
                    earlier.name == call.name
                        && earlier.arguments == call.arguments
                        && match (earlier.result, call.result) {
                            (Some(a), Some(b)) => a == b,
                            _ => period == 1,
                        }
                });
            *matched = if same { *matched + 1 } else { 0 };
        }
        while self.recent.len() >= longest {
            self.recent.pop_front();
        }
        self.recent.push_back(call);
    }

    /// The rounds of `period` calls the newest call completes. For a period of 2 or more it is
    /// `None` when no round was just completed or a shorter period already covers the repetition.
    fn rounds(&self, period: usize) -> Option<usize> {
        let matched = *self.matched.get(period - 1)?;
        if period == 1 {
            return Some(matched + 1);
        }
        let completed = matched > 0 && matched % period == 0;
        let covered = self.matched[..period - 1].iter().any(|&m| m >= period);
        (completed && !covered).then(|| matched / period + 1)
    }
}

/// The object with its keys sorted at every depth, so two calls that differ only in key order
/// produce the same text. Arrays keep their order. Without this, `serde_json`'s `preserve_order`
/// feature would make the text depend on the order the model wrote the keys.
fn sorted_object(object: &JsonObject) -> JsonObject {
    let mut entries: Vec<(&String, &Value)> = object.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    entries
        .into_iter()
        .map(|(key, value)| (key.clone(), sorted_value(value)))
        .collect()
}

fn sorted_value(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(sorted_object(object)),
        Value::Array(items) => Value::Array(items.iter().map(sorted_value).collect()),
        scalar => scalar.clone(),
    }
}

/// The scheme of the handle a cut result names its full output by.
const SPILL_SCHEME: &str = "artifact://";

/// What makes two results equal: the content and the error flag. The other fields change on every
/// call, and so does the random handle name after `artifact://`, which is left out.
fn digest(result: &ToolResultMessage) -> serde_json::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let content = serde_json::to_string(&result.content)?;
    for (index, part) in content.split_inclusive(SPILL_SCHEME).enumerate() {
        // Every part after the first starts with a handle name.
        let part = if index == 0 {
            part
        } else {
            part.trim_start_matches(|c: char| {
                c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
            })
        };
        hasher.update(part);
    }
    hasher.update([u8::from(result.is_error)]);
    Ok(hasher.finalize().into())
}

/// At most one reminder per call of the batch, for the shortest period whose round count is a
/// threshold. `results` holds one result per call, in call order. A call whose arguments did not
/// parse never ran, so it neither extends nor breaks a run. The injected `intent` is left out of the
/// comparison: the same call worded with a different intent each time is still the same call.
pub(crate) fn repeat_reminders<'a>(
    calls: &[&ToolCall],
    results: impl IntoIterator<Item = &'a ToolResultMessage>,
    chain: &mut RepeatChain,
    policy: &ToolPolicy,
    tools: &[Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
) -> Vec<String> {
    let Some(&first) = policy.repeat_thresholds.iter().min() else {
        return Vec::new();
    };
    let longest = policy.repeat_cycle_longest.max(1);
    let mut results = results.into_iter();
    let mut reminders = Vec::new();
    for call in calls {
        let result = results.next();
        if call.arguments_error.is_some() {
            continue;
        }
        let mut arguments = call.arguments.clone();
        if let Some(tool) = find_tool(tools, alias, &call.name) {
            strip_intent(&tool.definition().parameters, &mut arguments);
        }
        let (Ok(arguments), Ok(result)) = (
            serde_json::to_string(&sorted_object(&arguments)),
            result.map(digest).transpose(),
        ) else {
            // An uncomparable call cannot prove a repetition on either side of it.
            chain.reset();
            continue;
        };
        let seen = Seen {
            name: call.name.clone(),
            arguments,
            result,
        };
        chain.advance(seen, longest);
        let due = (1..=chain.matched.len()).find_map(|period| {
            chain
                .rounds(period)
                .filter(|rounds| policy.repeat_thresholds.contains(rounds))
                .map(|rounds| (period, rounds))
        });
        let Some((period, rounds)) = due else {
            continue;
        };
        let cycle = chain.recent.range(chain.recent.len() - period..);
        reminders.push(if period > 1 {
            cycle_reminder(cycle, rounds, policy.repeat_preview_chars)
        } else if rounds == first {
            GENTLE_REMINDER.to_owned()
        } else {
            let last = &chain.recent[chain.recent.len() - 1];
            detailed_reminder(
                &call.name,
                rounds,
                &preview(&last.arguments, policy.repeat_preview_chars),
            )
        });
    }
    reminders
}

const GENTLE_REMINDER: &str = "You are repeating the exact same tool call with identical arguments. Carefully analyze the previous result before calling again: if the task is not complete, try a different approach or different arguments instead of repeating the call.";

fn detailed_reminder(tool: &str, count: usize, arguments: &str) -> String {
    format!(
        "Repeated tool call detected:\n- tool: {tool}\n- consecutive_calls: {count}\n- arguments: {arguments}\nThe repeated calls are not making progress. Do not call this tool with these exact arguments again. Inspect the latest result and choose a different action, different arguments, or finish the task if enough evidence has been gathered."
    )
}

/// The reminder for a cycle: its calls in order and the rounds made.
fn cycle_reminder<'a>(
    cycle: impl ExactSizeIterator<Item = &'a Seen>,
    rounds: usize,
    preview_chars: usize,
) -> String {
    let mut text = format!(
        "Repeated tool call detected:\n- cycle: {} calls\n- rounds: {rounds}\n- calls:\n",
        cycle.len()
    );
    for (index, call) in cycle.enumerate() {
        text.push_str(&format!(
            "  {}. {} {}\n",
            index + 1,
            call.name,
            preview(&call.arguments, preview_chars)
        ));
    }
    text.push_str("Every round made the same calls and got the same results, so the cycle is not making progress. Do not start it again. Use the results you already have and choose a different action, different arguments, or finish the task if enough evidence has been gathered.");
    text
}

/// The canonical arguments, head-truncated to `cap` characters with the omitted count marked. The
/// chain compares the whole string; only the reminder is cut.
fn preview(canonical: &str, cap: usize) -> String {
    let total = canonical.chars().count();
    if total <= cap {
        return canonical.to_owned();
    }
    let head: String = canonical.chars().take(cap).collect();
    format!("{head}… (+{} more chars)", total - cap)
}
