//! Compaction: summarise the older part of a session so the next prompt fits the model's context
//! window. The summary is one `compaction` session entry; `store::context_entries` resolves it
//! into context, so the next prompt, including after `frank -c`, is answered from the summary.
//!
//! Source: pi `packages/coding-agent/src/core/compaction/compaction.ts` and
//! `packages/coding-agent/src/core/compaction/utils.ts` at 746d995. The summary prompts are pi's
//! and live in `assets/prompts/compaction/`. Frank has no context-edit entries, so pi's projected
//! estimate is computed over the store's context entries instead.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Result, bail};
use frank_ai::cache::{CacheOptions, CacheRetention};

use frank_ai::catalog::{ModelRow, supported_levels};
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_ai::retry::ProviderError;
use frank_ai::stream::{StreamOptions, ThinkingBudgets, stream};
use frank_types::inflight::{InflightGuard, InflightMeter};
use frank_types::{
    AssistantContent, AssistantMessage, Call, Context, Cost, FailureCode, Ledger, Message, Model,
    Purpose, StopReason, ThinkingLevel, ToolCall, Usage, UsageCost, UserContent, UserMessage,
    UserMessageContent, is_context_overflow, quota_exceeded,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

mod carried;
mod tool_args;
mod within;

use carried::{carried_block, carried_budget, carried_section, carry_context, without_carried};
use tool_args::{truncate_for_summary, with_file_content_cut};

use super::entries::SessionEntry;
use super::store::{
    bash_context_message, context_entries, context_messages, user_message_text,
};
use frank_config::app::CompactionLimits;
use frank_settings::session::CompactionSettings;

pub const SUMMARY_SYSTEM: &str =
    include_str!("../../../../assets/prompts/compaction/system.md");
const SUMMARIZE_PROMPT: &str = include_str!("../../../../assets/prompts/compaction/summarize.md");
const HANDOFF_PROMPT: &str = include_str!("../../../../assets/prompts/compaction/handoff.md");
const UPDATE_PROMPT: &str = include_str!("../../../../assets/prompts/compaction/update.md");
const TURN_PREFIX_PROMPT: &str =
    include_str!("../../../../assets/prompts/compaction/turn_prefix.md");
const FOCUS_PROMPT: &str = include_str!("../../../../assets/prompts/compaction/focus.md");

/// The bail text when the model window leaves no room for a summary request.
const NO_ROOM: &str = "the model window leaves no room for the summary request; the system prompt, the previous summary, the instructions and the conversation must fit the window less compaction.contextReserveTokens and the reply's cap; raise the model's contextWindow or lower compaction.summaryTokens";

/// File paths the summarised turns touched. Stored in the compaction entry's `details`, and read
/// back so a later compaction keeps the files an earlier one recorded.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionDetails {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
    /// The route the summary took: `cached` (the chat's own request), `serialized` or `extractive`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// Why a `serialized` summary did not take the cached route: the first condition that refused it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The model that wrote the summary, as `provider/id`. `None` for an extractive one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// What `compact` summarises. `prepare` builds it from the branch without calling the model.
#[derive(Debug, Clone)]
pub struct Preparation {
    pub first_kept_entry_id: String,
    pub to_summarize: Vec<Message>,
    pub turn_prefix: Vec<Message>,
    pub tokens_before: u64,
    pub previous_summary: Option<String>,
    /// How an in-chat request names the first kept message (`opening`). `None` when it has no text.
    kept_opening: Option<String>,
    file_ops: FileOps,
}

impl Preparation {
    /// Whether `messages`, those a request of the chat sends, hold all that the serialized prompt reads of
    /// the messages to summarise. They can hold less than the session's entries do: a prune
    /// (`prune_tool_results`), an overflow cut (`cut_for_overflow`) and a request hook shorten what is sent,
    /// not the entries.
    pub fn held_by(&self, messages: &[Message], lim: &CompactionLimits) -> bool {
        let read = |message: &Message| serialize_conversation(std::slice::from_ref(message), lim);
        let mut held = messages.iter().map(read);
        self.to_summarize
            .iter()
            .chain(&self.turn_prefix)
            .map(read)
            .all(|text| held.any(|sent| sent == text))
    }
}

/// A finished summary, ready to be written with `SessionManager::append_compaction`.
#[derive(Debug, Clone)]
pub struct Compacted {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub usage: Usage,
    pub details: CompactionDetails,
}

/// The newest read paths and the newest modified paths a summary lists; the rest are counted.
const FILE_LIST_MAX: usize = 40;

/// The file paths the summarised turns used. Each path maps to the sequence number of its latest
/// use, so a higher number is more recent; `seq` hands out the numbers.
#[derive(Debug, Clone, Default)]
pub struct FileOps {
    read: BTreeMap<String, u64>,
    written: BTreeMap<String, u64>,
    edited: BTreeMap<String, u64>,
    seq: u64,
}

/// Where the summarised history ends and the kept tail begins. `turn_start` is set when the cut
/// lands inside a turn: the turn's opening user message then goes into the turn prefix.
struct CutPoint {
    first_kept: usize,
    turn_start: Option<usize>,
}

/// Pi's `calculateContextTokens`: the provider's total, or the sum of its parts when it sent none.
pub fn calculate_context_tokens(usage: &Usage) -> u64 {
    usage
        .total_tokens
        .filter(|total| *total > 0)
        .unwrap_or_else(|| {
            usage.input.unwrap_or(0)
                + usage.output.unwrap_or(0)
                + usage.cache_read.unwrap_or(0)
                + usage.cache_write.unwrap_or(0)
        })
}

/// Pi's `estimateContextTokens`: the newest reply's real usage plus an estimate for what came after
/// it. Without such a reply, every message is estimated. `compacted_at` is the newest compaction
/// entry's time: a reply stamped at or before it describes the context before the summary, so it
/// cannot anchor the count. `None` when the branch has no compaction.
pub fn estimate_context_tokens(messages: &[Message], lim: &CompactionLimits, compacted_at: Option<u64>) -> u64 {
    match last_anchor(messages, compacted_at) {
        Some((index, tokens)) => tokens + sum_estimates(&messages[index + 1..], lim),
        None => sum_estimates(messages, lim),
    }
}

/// The fixed context's tokens from `units`, the UTF-16 length of the system prompt plus the
/// serialised tool schemas (`Agent::fixed_units`), counted as `estimate_tokens` does.
pub fn measured_fixed_tokens(units: u64, lim: &CompactionLimits) -> u64 {
    units.div_ceil(lim.chars_per_token)
}

/// The provider's count beyond the messages: the anchoring reply's usage less the estimate of
/// the messages up to it (system prompt and tool schemas sit here). `None` without an anchoring reply.
pub fn fixed_context_tokens(messages: &[Message], lim: &CompactionLimits, compacted_at: Option<u64>) -> Option<u64> {
    let (index, tokens) = last_anchor(messages, compacted_at)?;
    Some(tokens.saturating_sub(sum_estimates(&messages[..=index], lim)))
}
/// The newest message whose reply anchors the count, with its tokens.
fn last_anchor(messages: &[Message], compacted_at: Option<u64>) -> Option<(usize, u64)> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            anchor_tokens(message, compacted_at).map(|tokens| (index, tokens))
        })
}

/// Compaction is off unless enabled and fires past the earliest configured limit.
pub fn should_compact(tokens: u64, window: u64, s: &CompactionSettings) -> bool {
    s.enabled && past_threshold(tokens, window, s)
}

/// The reply reserve at `window`: `reserveTokens`, or half the window when that is smaller, so a small window still has a trigger.
fn reserve_at(window: u64, s: &CompactionSettings) -> u64 {
    s.reserve_tokens.min(window / 2)
}

/// The token line the reserve and any configured percentage or absolute token limit put the
/// threshold at for `window`. The percentage never puts it under the kept tail, and the absolute
/// cap is honoured as set; see `fit_to_window` for how the kept tail follows the line.
pub fn threshold_tokens(window: u64, s: &CompactionSettings) -> u64 {
    let reserve = reserve_at(window, s);
    let mut threshold = window - reserve;
    if s.threshold_percent > 0 {
        let percent = s.threshold_percent.clamp(1, 99) as u64;
        // A low percent never goes under the kept tail plus room for a summary and a reply.
        let floor = s.keep_recent_tokens.saturating_add(reserve.saturating_mul(2));
        threshold = threshold.min((window / 100 * percent + window % 100 * percent / 100).max(floor));
    }
    if s.threshold_tokens > 0 {
        threshold = threshold.min(s.threshold_tokens as u64);
    }
    threshold
}

/// `settings` fitted under the trigger at `window`: `keepRecentTokens` is at most half the trigger, and `reserveTokens`, which sizes the summary budgets, at most half the room above that tail, so tail and summary together stay under the trigger. An unknown window changes nothing.
pub fn fit_to_window(settings: &CompactionSettings, window: Option<u64>) -> CompactionSettings {
    let mut fitted = settings.clone();
    if let Some(window) = window.filter(|window| *window > 0) {
        let trigger = threshold_tokens(window, settings);
        fitted.keep_recent_tokens = fitted.keep_recent_tokens.min(trigger / 2);
        fitted.reserve_tokens = fitted.reserve_tokens.min((trigger - fitted.keep_recent_tokens) / 2);
    }
    fitted
}

/// Check the reserve and any configured percentage or absolute token limit.
pub fn past_threshold(tokens: u64, window: u64, s: &CompactionSettings) -> bool {
    tokens > threshold_tokens(window, s)
}

/// Settings with two more token caps applied: the catalog row's and a lane's.
///
/// `Some(n)` is another token cap. `threshold_tokens` mins it under the named percent and under
/// a positive global token cap, so a `thresholdPercent` of 50 on a 1_000_000 window stays a
/// 500_000 trigger even when the row names 800_000. Clearing the percent made that session
/// fire at the row. The lowest positive of the global cap and both caps wins. `None` and
/// `Some(0)` are not a cap and leave the others alone. The reserve is unchanged either way.
pub fn with_threshold_tokens(settings: &CompactionSettings, row_tokens: Option<u64>, lane_tokens: Option<u64>) -> CompactionSettings {
    let threshold_tokens = [row_tokens, lane_tokens]
        .into_iter()
        .flatten()
        .filter(|n| *n > 0)
        .map(|n| i64::try_from(n).unwrap_or(i64::MAX))
        .chain((settings.threshold_tokens > 0).then_some(settings.threshold_tokens))
        .min()
        .unwrap_or(settings.threshold_tokens);
    CompactionSettings {
        threshold_tokens,
        ..settings.clone()
    }
}

/// The line a lane compacts at. A seat's own `compactionThresholdTokens`, when positive, replaces
/// `compaction.laneThresholdTokens` for that seat; a seat with no positive value keeps the
/// lane-wide line, or `None` when neither is positive. A value of 0 or below is not a line, so a
/// seat's 0 keeps the lane-wide line.
pub fn lane_line(settings: &CompactionSettings, seat_tokens: Option<u64>) -> Option<u64> {
    seat_tokens
        .filter(|n| *n > 0)
        .or_else(|| u64::try_from(settings.lane_threshold_tokens).ok())
        .filter(|n| *n > 0)
}

/// Pi's `prepareCompaction`: pick the cut and collect what the summary must cover. Returns `None`
/// when there is nothing to summarise, or when the branch already ends in a compaction.
/// `must_cut` is set when the context is past the threshold; see `find_cut_point`.
pub fn prepare(branch: &[&SessionEntry], s: &CompactionSettings, lim: &CompactionLimits, must_cut: bool, bash_run_cap: Option<usize>) -> Option<Preparation> {
    if matches!(branch.last(), Some(SessionEntry::Compaction(_))) {
        return None;
    }
    // `context_entries` yields the newest compaction, the kept entries it preserved, then the
    // entries after it. Entries from `fresh_from` onward are newer than the last compaction.
    let projected = context_entries(branch.to_vec());
    let fresh_from = match branch
        .iter()
        .rposition(|entry| matches!(entry, SessionEntry::Compaction(_)))
    {
        Some(index) => projected.len() - (branch.len() - index - 1),
        None => 0,
    };

    let mut file_ops = FileOps::default();
    let (previous_summary, boundary_start) = match projected.first() {
        Some(SessionEntry::Compaction(previous)) => {
            fold_details(&mut file_ops, previous.details.as_ref());
            (Some(previous.summary.clone()), 1)
        }
        _ => (None, 0),
    };

    let tokens_before = projected_tokens(&projected, fresh_from, lim, bash_run_cap);
    let cut = find_cut_point(
        &projected,
        boundary_start,
        lim,
        s.keep_recent_tokens,
        must_cut,
        bash_run_cap,
    );
    let first_kept_entry_id = projected.get(cut.first_kept)?.id().to_owned();
    let history_end = cut.turn_start.unwrap_or(cut.first_kept);
    let to_summarize = summary_messages(&projected[boundary_start..history_end], bash_run_cap);
    let turn_prefix = match cut.turn_start {
        Some(start) => summary_messages(&projected[start..cut.first_kept], bash_run_cap),
        None => Vec::new(),
    };
    if to_summarize.is_empty() && turn_prefix.is_empty() {
        return None;
    }
    extract_file_ops(&to_summarize, &mut file_ops);
    extract_file_ops(&turn_prefix, &mut file_ops);
    let kept_opening = projected[cut.first_kept..]
        .iter()
        .copied()
        .find_map(|entry| context_message(entry, bash_run_cap))
        .and_then(|message| opening(&message, s.user_excerpt_chars));

    Some(Preparation {
        first_kept_entry_id,
        to_summarize,
        turn_prefix,
        tokens_before,
        previous_summary,
        kept_opening,
        file_ops,
    })
}

/// The day-wide spend cap a summary request checks before its request goes out. The runtime's gate implements it.
pub trait SpendGuard: Send + Sync {
    /// The line to refuse the request with, or `None` when the request may go out.
    fn refusal<'a>(&'a self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>>;
}

/// The endpoint, level, idle budget and reply shape the calls of one run share.
pub struct SummaryRequest<'a> {
    pub endpoint: Endpoint<'a>,
    pub level: ThinkingLevel,
    /// The system turn: the summariser contract, or the memory extractor's.
    pub system: &'a str,
    /// Whether the reply is asked for as one JSON object.
    pub json_object: bool,
    pub idle: IdleTimeout,
    pub stream_event_max_bytes: usize,
    pub thinking: ThinkingBudgets,
    pub limits: &'a CompactionLimits,
    /// The day-wide spend cap this request must fit under, checked before the request goes out.
    pub spend: &'a dyn SpendGuard,
    /// The lane the call is made for, `None` outside a lane. A relayed call names it to the key holder.
    pub lane: Option<Arc<str>>,
    /// The lane's open-request meter, `None` outside a lane. A call stamps it on the ledger and ends it when
    /// the call returns, as a turn's send does.
    pub inflight: Option<Arc<InflightMeter>>,
}

/// The request the chat itself would send next, offered to a summary that runs on the chat's own
/// model and account while the prompt cache its last turn wrote still lives. A summary asked for at
/// the end of it reads the history from that cache instead of paying for it again.
pub struct ChatRequest {
    pub context: Context,
    /// The options a turn is sent with: other cache markers or thinking budgets would miss the cache.
    pub options: StreamOptions,
    /// The tokens `context` counts (`anchored_context`).
    pub tokens: u64,
    /// How many of `tokens` the cache does not hold yet (`anchored_context`).
    pub uncached: u64,
}

/// The newest reply whose usage anchors the context count, the tokens the whole context counts from it,
/// as `estimate_context_tokens` does, and how many of those came after the request it answered: the
/// reply itself and the messages after it, which no request has written to the prompt cache yet. `None`
/// when no reply since the newest compaction reports its usage.
pub fn anchored_context<'a>(messages: &'a [Message], lim: &CompactionLimits, compacted_at: Option<u64>) -> Option<(&'a AssistantMessage, u64, u64)> {
    let (index, tokens) = last_anchor(messages, compacted_at)?;
    let Message::Assistant(reply) = &messages[index] else {
        return None;
    };
    let after = sum_estimates(&messages[index + 1..], lim);
    let output = reply.usage.output.unwrap_or(0).min(tokens);
    Some((reply, tokens + after, output + after))
}

/// Pi's `compact`: ask the model for the summary, then append the file lists. A split turn gets
/// its history and turn prefix summarised separately and joined, as pi does. A
/// `compaction.summary` of `extractive` builds both halves from the turns instead and records no
/// usage, because no model runs.
/// `instructions` is pi's `customInstructions`, a focus for the history summary and for the turn
/// prefix summary of a split turn. An `extractive` summary has no model to read
/// it, so a non-blank one heads the summary word for word instead (`extractive_text`). `chat` is the chat's
/// own request, when the summary may be asked for at its end; it is used only when that fits and costs
/// less (`InChat::take`). Its arguments are the separate inputs of one
/// compaction, and it has one caller, so no struct is built for them.
#[allow(clippy::too_many_arguments)]
pub async fn compact(
    p: Preparation,
    request: &SummaryRequest<'_>,
    s: &CompactionSettings,
    lim: &CompactionLimits,
    instructions: Option<&str>,
    chat: Result<ChatRequest, &'static str>,
    cancel: &CancellationToken,
    calls: &mut Vec<Call>,
) -> Result<Compacted> {
    let Preparation {
        first_kept_entry_id,
        to_summarize,
        turn_prefix,
        tokens_before,
        previous_summary,
        kept_opening,
        file_ops,
    } = p;
    let history_budget = budget(s.reserve_tokens, lim.summary_budget_permille);
    let turn_budget = budget(s.reserve_tokens, lim.turn_prefix_budget_permille);
    // A name outside the two the settings accept keeps the model call, which is what every
    // compaction did before `compaction.summary` existed.
    let extractive = s.summary == "extractive";
    let chars = |tokens: u64| {
        usize::try_from(tokens.saturating_mul(lim.chars_per_token)).unwrap_or(usize::MAX)
    };
    let previous = previous_summary.as_deref().map(without_carried);
    // The commands and the user's asks travel with the summary as the harness's own record: a
    // span over the request's byte budget keeps only its newest part, so the model's own view of
    // it cannot be the only copy. The block takes its room out of the same request, so the copy
    // meant to survive a small model window cannot fill it.
    let row = &request.endpoint.row.model;
    let carried_cap = carried_budget(
        row.context_window.map_or(0, u64::from),
        output_tokens(s.summary_tokens, row.max_tokens.map_or(0, u64::from)),
        lim,
        summary_fixed_bytes(request.system, previous, None, instructions),
        chars(history_budget),
    );
    let carried = carry_context(
        previous_summary.as_deref(),
        &to_summarize,
        &turn_prefix,
        carried_cap,
        lim.tool_args_max_chars,
    );
    // The history request, which covers the messages up to the one `until` names.
    let history_ask = |until: Option<&str>| -> Result<SummaryAsk> {
        let input = summary_input_bytes(
            row.context_window.map_or(0, u64::from),
            output_tokens(s.summary_tokens, row.max_tokens.map_or(0, u64::from)),
            lim,
            summary_fixed_bytes(
                request.system,
                previous,
                Some(carried.as_str()),
                instructions,
            ),
        )?;
        Ok(SummaryAsk {
            label: "Summarization",
            prompt: summary_prompt(
                &summary_conversation(&to_summarize, input, lim)?,
                previous,
                Some(carried.as_str()),
                instructions,
            ),
            in_chat: until.map(|until| {
                in_chat_prompt(
                    "the beginning of the conversation",
                    until,
                    &summary_ask(previous, None, instructions),
                )
            }),
        })
    };

    let (summary, usage, route) = if extractive {
        let focus = instructions.filter(|text| !text.trim().is_empty());
        let text = extractive_text(
            previous,
            &to_summarize,
            chars(history_budget),
            &turn_prefix,
            chars(turn_budget),
            focus,
            s,
        );
        (text, Usage::default(), ("extractive", None))
    } else if turn_prefix.is_empty() {
        let ask = history_ask(kept_opening.as_deref())?;
        let mut chat = chat.and_then(|chat| InChat::take(chat, [&ask], request, s.summary_tokens, lim));
        let (text, usage) = summarize(ask, s.summary_tokens, request, &mut chat, calls, cancel).await?;
        (text, usage, summary_route(&chat))
    } else {
        // Both requests are built before either is sent, so the choice between the chat's own request
        // and the serialized prompts weighs the two together.
        let turn_opening = turn_prefix
            .first()
            .and_then(|message| opening(message, s.user_excerpt_chars));
        let history = if to_summarize.is_empty() {
            None
        } else {
            Some(history_ask(turn_opening.as_deref())?)
        };
        let turn = turn_prefix_ask(
            &turn_prefix,
            turn_opening.as_deref().zip(kept_opening.as_deref()),
            s.summary_tokens,
            request,
            lim,
            instructions,
        )?;
        let asks = history.iter().chain([&turn]);
        let mut chat = chat.and_then(|chat| InChat::take(chat, asks, request, s.summary_tokens, lim));
        let (history_text, history_usage) = match history {
            None => (previous.map_or_else(|| "No prior history.".to_owned(), |p| without_file_lists(p).to_owned()), None),
            Some(ask) => {
                let (text, usage) =
                    summarize(ask, s.summary_tokens, request, &mut chat, calls, cancel).await?;
                (text, Some(usage))
            }
        };
        let (turn_text, turn_usage) =
            summarize(turn, s.summary_tokens, request, &mut chat, calls, cancel).await?;
        let summary =
            format!("{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_text}");
        let usage = match history_usage {
            Some(history) => combine_usage(&history, &turn_usage),
            None => turn_usage,
        };
        (summary, usage, summary_route(&chat))
    };

    let lists = file_lists(&file_ops);
    let summary = format!(
        "{summary}{}{}",
        format_file_operations(&lists),
        carried_block(&carried)
    );
    let (route, refused) = route;
    Ok(Compacted {
        summary,
        first_kept_entry_id,
        tokens_before,
        usage,
        details: CompactionDetails {
            read_files: lists.read,
            modified_files: lists.modified,
            route: Some(route.to_owned()),
            refused: refused.map(str::to_owned),
            model: (!extractive).then(|| request.endpoint.row.model.key().to_string()),
        },
    })
}

/// The route a summary took, for its entry's details: `cached` when the chat's own request gave it, else
/// `serialized` with the reason the cached route was refused or missed.
fn summary_route(chat: &Result<InChat, &'static str>) -> (&'static str, Option<&'static str>) {
    match chat {
        Ok(_) => ("cached", None),
        Err(reason) => ("serialized", Some(reason)),
    }
}

/// The `## ` headings the handoff prompt asks the reply to use, read from the prompt itself so the
/// request and the check on its reply cannot drift apart.
fn handoff_sections() -> impl Iterator<Item = &'static str> {
    HANDOFF_PROMPT
        .lines()
        .filter(|line| line.starts_with("## "))
}

/// Generate a handoff document from the same prepared history as compaction. The document is
/// committed with method `handoff` by the runtime, so replay can tell it is prior-instance memory.
#[allow(clippy::too_many_arguments)]
pub async fn handoff(
    p: Preparation,
    request: &SummaryRequest<'_>,
    s: &CompactionSettings,
    lim: &CompactionLimits,
    instructions: Option<&str>,
    cancel: &CancellationToken,
    calls: &mut Vec<Call>,
) -> Result<Compacted> {
    let Preparation {
        first_kept_entry_id,
        to_summarize,
        turn_prefix,
        tokens_before,
        previous_summary,
        file_ops,
        ..
    } = p;
    let row = &request.endpoint.row.model;
    let previous = previous_summary
        .as_deref()
        .map(|summary| {
            format!(
                "<previous-handoff>\n{}\n</previous-handoff>",
                without_carried(summary)
            )
        })
        .unwrap_or_default();
    let focus = instructions
        .filter(|text| !text.trim().is_empty())
        .map(|text| format!("\nAdditional focus: {text}"))
        .unwrap_or_default();
    let header = "\n\n# Current turn context\n";
    let fixed = request.system.len()
        + fill_placeholders(
            HANDOFF_PROMPT,
            &[
                ("{previous}", &previous),
                ("{focus}", &focus),
                ("{conversation}", ""),
            ],
        )
        .len()
        + if turn_prefix.is_empty() {
            0
        } else {
            header.len()
        };
    let input = summary_input_bytes(
        row.context_window.map_or(0, u64::from),
        output_tokens(s.summary_tokens, row.max_tokens.map_or(0, u64::from)),
        lim,
        fixed,
    )?;
    let prefix_text = summary_conversation(&turn_prefix, input, lim)?;
    let prefix = if turn_prefix.is_empty() {
        String::new()
    } else {
        format!("{header}{prefix_text}")
    };
    // The current turn's prefix took the whole budget, so no older message fits and none is sent (the newest-that-fit rule at zero).
    let history_budget = input.saturating_sub(prefix_text.len());
    let conversation = if history_budget == 0 {
        String::new()
    } else {
        summary_conversation(&to_summarize, history_budget, lim)?
    };
    let prompt = fill_placeholders(
        HANDOFF_PROMPT,
        &[
            ("{previous}", &previous),
            ("{focus}", &focus),
            ("{conversation}", &format!("{conversation}{prefix}")),
        ],
    );
    let (summary, usage) = complete(
        "Handoff generation",
        prompt,
        OutputCap {
            tokens: s.summary_tokens,
            setting: SUMMARY_CAP,
        },
        Purpose::Compaction,
        request,
        calls,
        cancel,
    )
    .await?;
    let missing: Vec<&str> = handoff_sections()
        .filter(|heading| !summary.lines().any(|line| line.trim() == *heading))
        .collect();
    if !missing.is_empty() {
        bail!(
            "Handoff generation produced no handoff document: the reply lacks the section(s) {}. Nothing was written.",
            missing.join(", ")
        );
    }
    let lists = file_lists(&file_ops);
    // A handoff note stands in for the whole transcript, so it carries the same block a compaction
    // summary does: the commands and the asks must not be the one thing a handoff leaves behind.
    let carried_cap = carried_budget(
        row.context_window.map_or(0, u64::from),
        output_tokens(s.summary_tokens, row.max_tokens.map_or(0, u64::from)),
        lim,
        fixed,
        usize::try_from(
            budget(s.reserve_tokens, lim.summary_budget_permille)
                .saturating_mul(lim.chars_per_token),
        )
        .unwrap_or(usize::MAX),
    );
    let carried = carry_context(
        previous_summary.as_deref(),
        &to_summarize,
        &turn_prefix,
        carried_cap,
        lim.tool_args_max_chars,
    );
    let summary = format!(
        "{summary}{}{}",
        format_file_operations(&lists),
        carried_block(&carried)
    );
    Ok(Compacted {
        summary,
        first_kept_entry_id,
        tokens_before,
        usage,
        details: CompactionDetails {
            read_files: lists.read,
            modified_files: lists.modified,
            route: Some("serialized".to_owned()),
            refused: Some("handoff".to_owned()),
            model: Some(row.key().to_string()),
        },
    })
}

/// The `extractive` summary of one compaction: the focus, when one is given, then the previous
/// summary without its file lists, then the summary of `to_summarize`, then the split turn's
/// summary. Folding the previous summary in keeps one summary covering everything before the kept
/// tail, as the `llm` branch does. The whole text stays within `history_chars` plus `turn_chars`
/// (the latter only for a split turn): the focus takes at most half of that and is cut to fit, the
/// new lines take what they need and the previous summary keeps what is left, newest lines first,
/// so repeated compactions never grow the summary. A new focus replaces the focus a previous summary
/// heads, so the focus appears once; with no new focus the previous one is carried as it was.
fn extractive_text(previous_summary: Option<&str>, to_summarize: &[Message], history_chars: usize, turn_prefix: &[Message], turn_chars: usize, focus: Option<&str>, s: &CompactionSettings) -> String {
    let focus = focus.filter(|text| !text.trim().is_empty());
    let terms = focus.map(focus_terms).unwrap_or_default();
    let mut budget = history_chars;
    if !turn_prefix.is_empty() {
        budget += turn_chars;
    }
    let head = focus.map_or_else(String::new, |text| {
        // The focus.md wording with the focus in its place, minus the text itself, sets the room the
        // focus text may take.
        let frame = focus_head("").chars().count();
        let cap = (budget / 2).saturating_sub(frame);
        focus_head(&text.chars().take(cap).collect::<String>())
    });
    let head_chars = head.chars().count();
    let previous = previous_summary.map(|previous| match focus {
        Some(_) => without_focus_head(previous),
        None => previous,
    });
    let previous = previous.map(without_file_lists);
    // The previous summary's matching lines keep room, at most half, before the new lines fill it.
    let reserved = previous.map_or(0, |text| {
        text.lines()
            .filter(|line| !line.starts_with(FOCUS_LINE) && matches_focus(line, &terms))
            .map(|line| line.chars().count() + 1)
            .sum::<usize>()
            .min(budget / 2)
    });
    let history_room = history_chars.saturating_sub(head_chars + reserved);
    let mut fresh = focused_summary(to_summarize, history_room, s, &terms);
    if !turn_prefix.is_empty() {
        fresh.push_str("\n\n---\n\n**Turn Context (split turn):**\n\n");
        fresh.push_str(&focused_summary(turn_prefix, turn_chars, s, &terms));
    }
    let room = budget.saturating_sub(head_chars + fresh.chars().count() + RULE.len());
    let kept = previous.map_or(Cow::Borrowed(""), |text| {
        if focus.is_some() {
            Cow::Owned(focused_lines(text, &terms, room))
        } else {
            Cow::Borrowed(newest_lines(text, room))
        }
    });
    if kept.is_empty() {
        format!("{head}{fresh}")
    } else {
        format!("{head}{kept}{RULE}{fresh}")
    }
}

/// The head an extractive summary opens with for `focus`: focus.md's "Additional focus" line with the
/// focus in its place, then a rule that sets it off from the summary.
fn focus_head(focus: &str) -> String {
    let line = FOCUS_PROMPT.replace("{instructions}", focus);
    format!("{}{RULE}", line.trim_end_matches('\n'))
}

/// `summary` without the focus head an extractive summary opens with, when it opens with one.
fn without_focus_head(summary: &str) -> &str {
    let Some(open) = FOCUS_PROMPT.split("{instructions}").next() else {
        return summary;
    };
    if !summary.starts_with(open) {
        return summary;
    }
    summary.find(RULE).map_or(summary, |at| &summary[at + RULE.len()..])
}

/// The rule that sets a focus head, and the kept summary, off from the text after them.
const RULE: &str = "\n\n---\n\n";

/// What opens the line an extractive summary states its focus on.
const FOCUS_LINE: &str = "focus: ";

/// Words of a focus too common to pick lines by.
const FOCUS_STOPWORDS: [&str; 20] = [
    "about", "all", "and", "are", "but", "focus", "for", "from", "how", "keep", "not", "our", "that",
    "the", "this", "was", "what", "with", "you", "your",
];

/// The lowercase words of `focus` that lines are matched on: three characters or more.
fn focus_terms(focus: &str) -> Vec<String> {
    focus
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map(str::to_lowercase)
        .filter(|word| word.chars().count() >= 3 && !FOCUS_STOPWORDS.contains(&word.as_str()))
        .collect()
}

/// Whether `text` holds any of `terms`, ignoring case.
fn matches_focus(text: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    let text = text.to_lowercase();
    terms.iter().any(|term| text.contains(term.as_str()))
}

/// The lines of a previous summary within `room` characters for a focused compaction: the lines
/// matching `terms` take the room first, then the rest, newest first in both, and what is kept stays
/// in its order. An earlier focus line is left out, because this compaction states its own.
fn focused_lines(text: &str, terms: &[String], mut room: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with(FOCUS_LINE))
        .collect();
    let matched: Vec<bool> = lines.iter().map(|line| matches_focus(line, terms)).collect();
    let mut kept = vec![false; lines.len()];
    for pass in [true, false] {
        for index in (0..lines.len()).rev() {
            if matched[index] == pass {
                kept[index] = take_room(lines[index], &mut room);
            }
        }
    }
    let tail: Vec<&str> = lines
        .into_iter()
        .zip(kept)
        .filter_map(|(line, kept)| kept.then_some(line))
        .skip_while(|line| line.is_empty() || *line == "---")
        .collect();
    tail.join("\n").trim_end().to_owned()
}

/// The longest tail of `text` within `max_chars` that starts on a line boundary, so the oldest
/// lines go first. Blank lines and `---` rules left at the cut are dropped.
fn newest_lines(text: &str, max_chars: usize) -> &str {
    let mut start = text.len();
    let mut used = 0;
    let boundaries = text.match_indices('\n').map(|(at, _)| at + 1).rev();
    for boundary in boundaries.chain(std::iter::once(0)) {
        used += text[boundary..start].chars().count();
        if used > max_chars {
            break;
        }
        start = boundary;
    }
    let mut tail = &text[start..];
    while let Some((line, rest)) = tail.split_once('\n') {
        if !line.is_empty() && line != "---" {
            break;
        }
        tail = rest;
    }
    tail
}

/// The tokens a reply's usage accounts for, when the reply can anchor the context size. Aborted
/// and failed replies carry partial usage, so they cannot.
fn anchor_tokens(message: &Message, compacted_at: Option<u64>) -> Option<u64> {
    match message {
        Message::Assistant(reply)
            if !matches!(reply.stop_reason, StopReason::Aborted | StopReason::Error)
                && compacted_at.is_none_or(|at| reply.timestamp > at) =>
        {
            Some(calculate_context_tokens(&reply.usage)).filter(|tokens| *tokens > 0)
        }
        _ => None,
    }
}

/// Pi's `estimateProjectedContextTokens` over the store's projection. A reply's usage that
/// predates the newest compaction measured a context that no longer exists, so only replies in
/// the fresh tail anchor the count.
fn projected_tokens(projected: &[&SessionEntry], fresh_from: usize, lim: &CompactionLimits, bash_run_cap: Option<usize>) -> u64 {
    let mut messages = Vec::new();
    let mut fresh_start = None;
    for (index, entry) in projected.iter().enumerate() {
        if index == fresh_from {
            fresh_start = Some(messages.len());
        }
        messages.extend(context_messages(entry, index, bash_run_cap));
    }
    let fresh = &messages[fresh_start.unwrap_or(messages.len())..];
    // `fresh` holds only the entries after the newest compaction, so no reply in it is older than
    // that compaction.
    if fresh.iter().any(|message| anchor_tokens(message, None).is_some()) {
        estimate_context_tokens(fresh, lim, None)
    } else {
        unanchored_tokens(projected, lim, bash_run_cap)
    }
}

/// The fallback of pi's `estimateProjectedContextTokens` (compaction.ts:256-261): every system
/// message merged into one, joined by a blank line as `getCurrentSystemMessage` does, plus the
/// other messages. A compaction summary counts its own text, not the wrapper Frank renders.
fn unanchored_tokens(projected: &[&SessionEntry], lim: &CompactionLimits, bash_run_cap: Option<usize>) -> u64 {
    const SYSTEM_SEPARATOR_CHARS: u64 = 2;
    let mut tokens = 0;
    let mut system_chars = 0;
    let mut system_seen = false;
    for (index, entry) in projected.iter().enumerate() {
        for message in context_messages(entry, index, bash_run_cap) {
            match (&message, entry) {
                (Message::System(system), _) => {
                    let chars = text_len(&system.content);
                    if chars > 0 {
                        if system_seen {
                            system_chars += SYSTEM_SEPARATOR_CHARS;
                        }
                        system_seen = true;
                        system_chars += chars;
                    }
                }
                (_, SessionEntry::Compaction(compaction)) => {
                    tokens += text_len(&compaction.summary).div_ceil(lim.chars_per_token);
                }
                _ => tokens += estimate_tokens(&message, lim),
            }
        }
    }
    tokens + system_chars.div_ceil(lim.chars_per_token)
}

/// Every message estimated from its text, with no reply's real usage as an anchor: the size of a
/// context whose newest reply was written before the messages around it changed.
pub fn sum_estimates(messages: &[Message], lim: &CompactionLimits) -> u64 {
    messages
        .iter()
        .map(|message| estimate_tokens(message, lim))
        .sum()
}

/// Pi's `estimateTokens`: a character count divided by the configured characters per token.
pub(crate) fn estimate_tokens(message: &Message, lim: &CompactionLimits) -> u64 {
    message_chars(message, lim).div_ceil(lim.chars_per_token)
}

fn message_chars(message: &Message, lim: &CompactionLimits) -> u64 {
    match message {
        Message::System(system) => text_len(&system.content),
        Message::User(user) => match &user.content {
            UserMessageContent::Text(text) => text_len(text),
            UserMessageContent::Blocks(blocks) => blocks_chars(blocks, lim),
        },
        Message::Custom(custom) => match &custom.content {
            UserMessageContent::Text(text) => text_len(text),
            UserMessageContent::Blocks(blocks) => blocks_chars(blocks, lim),
        },
        Message::Assistant(reply) => reply
            .content
            .iter()
            .map(|block| match block {
                AssistantContent::Text(text) => text_len(&text.text),
                // The signature (and a redacted block's data) is sent back with the request, so it counts like the thinking text.
                AssistantContent::Thinking(thinking) => {
                    text_len(&thinking.thinking) + thinking.thinking_signature.as_deref().map_or(0, text_len)
                }
                AssistantContent::ToolCall(call) => {
                    text_len(&call.name)
                        + serde_json::to_string(&call.arguments).map_or(0, |json| text_len(&json))
                }
            })
            .sum(),
        Message::ToolResult(result) => blocks_chars(&result.content, lim),
    }
}

fn blocks_chars(blocks: &[UserContent], lim: &CompactionLimits) -> u64 {
    blocks
        .iter()
        .map(|block| match block {
            UserContent::Text(text) => text_len(&text.text),
            UserContent::Image(_) => lim.image_chars,
        })
        .sum()
}

fn text_len(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// The message an entry puts in model context. Compaction entries yield `None`: their summary is
/// rendered only at the head of the context by `context_messages`. A bash run yields its model
/// message unless it is excluded from context.
fn context_message(entry: &SessionEntry, bash_run_cap: Option<usize>) -> Option<Cow<'_, Message>> {
    match entry {
        SessionEntry::Message(message_entry) => Some(Cow::Borrowed(&message_entry.message)),
        SessionEntry::BashExecution(run) => bash_context_message(run, bash_run_cap).map(Cow::Owned),
        _ => None,
    }
}

fn is_cut_point(entry: &SessionEntry, bash_run_cap: Option<usize>) -> bool {
    matches!(
        context_message(entry, bash_run_cap).as_deref(),
        Some(Message::User(_) | Message::Custom(_) | Message::Assistant(_))
    )
}

fn is_turn_start(entry: &SessionEntry, bash_run_cap: Option<usize>) -> bool {
    match context_message(entry, bash_run_cap).as_deref() {
        Some(Message::User(_)) => true,
        Some(Message::Custom(custom)) => !custom.is_loop_reminder(),
        _ => false,
    }
}

/// Pi's `findCutPoint`. Walks back from the end, keeping about `keep_recent_tokens` of recent
/// context. Tool results and system messages are never cut points, so the kept tail never starts
/// with an orphaned tool result.
/// When `must_cut` is set and the plan would summarise nothing, the cut moves to the newest cut
/// point after `start`. The context is past the threshold, so compaction must make progress even
/// when the keep budget cannot be filled, and a single oversized message or a system-first session
/// can leave nothing summarisable before the walk's cut.
fn find_cut_point(entries: &[&SessionEntry], start: usize, lim: &CompactionLimits, keep_recent_tokens: u64, must_cut: bool, bash_run_cap: Option<usize>) -> CutPoint {
    let end = entries.len();
    let cut_points: Vec<usize> = (start..end)
        .filter(|&index| is_cut_point(entries[index], bash_run_cap))
        .collect();
    let Some(&default_cut) = cut_points.first() else {
        return CutPoint {
            first_kept: start,
            turn_start: None,
        };
    };

    let mut cut = default_cut;
    let mut accumulated = 0;
    for index in (start..end).rev() {
        let tokens = context_message(entries[index], bash_run_cap)
            .map_or(0, |message| estimate_tokens(&message, lim));
        if tokens == 0 {
            continue;
        }
        accumulated += tokens;
        if accumulated >= keep_recent_tokens {
            cut = cut_points
                .iter()
                .copied()
                .find(|&point| point >= index)
                .or_else(|| cut_points.last().copied())
                .unwrap_or(default_cut);
            break;
        }
    }

    // Entries that put nothing in context (model and thinking changes) stay with the kept tail.
    while cut > start {
        let previous = entries[cut - 1];
        if matches!(previous, SessionEntry::Compaction(_))
            || context_message(previous, bash_run_cap).is_some()
        {
            break;
        }
        cut -= 1;
    }

    // The must-cut move runs after the step-back above, which can land the cut on `start`. It
    // fires only when the plan would summarise nothing: no turn prefix, and no message before the
    // cut that `summary_messages` keeps. System messages never count, because it drops them.
    let turn_start_of = |cut: usize| {
        if is_turn_start(entries[cut], bash_run_cap) {
            None
        } else {
            (start..=cut)
                .rev()
                .find(|&index| is_turn_start(entries[index], bash_run_cap))
        }
    };
    let mut turn_start = turn_start_of(cut);
    let summarises_nothing = turn_start.is_none()
        && !entries[start..cut].iter().any(|entry| {
            context_message(entry, bash_run_cap)
                .is_some_and(|message| !matches!(*message, Message::System(_)))
        });
    let newest = cut_points
        .iter()
        .rev()
        .copied()
        .find(|&point| point > start);
    if let Some(newest) = newest.filter(|_| must_cut && summarises_nothing) {
        cut = newest;
        turn_start = turn_start_of(cut);
    }
    CutPoint {
        first_kept: cut,
        turn_start,
    }
}

fn summary_messages(entries: &[&SessionEntry], bash_run_cap: Option<usize>) -> Vec<Message> {
    entries
        .iter()
        .copied()
        .filter_map(|entry| context_message(entry, bash_run_cap))
        .filter(|message| !matches!(**message, Message::System(_)))
        .map(Cow::into_owned)
        .collect()
}

/// The setting that caps the summary calls.
const SUMMARY_CAP: &str = "compaction.summaryTokens";

fn budget(reserve_tokens: u64, permille: u64) -> u64 {
    reserve_tokens.saturating_mul(permille) / 1000
}

/// Bytes the conversation may carry: the context window less the reserve kept for the reply and the reply's own cap, at `promptBytesPerToken`, then less `fixed`, the bytes of the request other than the conversation. When `fixed` alone exceeds that budget the window leaves no room, so it bails with the no-room error and nothing is sent. A window of 0 is no limit, and `fixed` is ignored. An unknown cap reserves nothing.
fn summary_input_bytes(window: u64, output: Option<u64>, lim: &CompactionLimits, fixed: usize) -> Result<usize> {
    if window == 0 {
        return Ok(usize::MAX);
    }
    let tokens = window
        .saturating_sub(lim.context_reserve_tokens)
        .saturating_sub(output.unwrap_or(0));
    let budget =
        usize::try_from(tokens.saturating_mul(lim.prompt_bytes_per_token)).unwrap_or(usize::MAX);
    if fixed > budget {
        bail!(NO_ROOM);
    }
    Ok(budget - fixed)
}

/// The bytes of the request other than the conversation: the system prompt, the summary prompt
/// around an empty conversation, and the carried-context block (`carried`) among the fixed bytes.
fn summary_fixed_bytes(system: &str, previous: Option<&str>, carried: Option<&str>, instructions: Option<&str>) -> usize {
    system.len() + summary_prompt("", previous, carried, instructions).len()
}

/// Fills each key of `values` in one pass over `template`: the earliest key in the rest of the template is replaced by its value, then the scan resumes after that key. One pass, so a value that spells a key stays as it is.
fn fill_placeholders(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some((at, len, value)) = values
        .iter()
        .filter_map(|&(key, value)| rest.find(key).map(|at| (at, key.len(), value)))
        .min_by_key(|&(at, len, value)| (at, len, value))
    {
        out.push_str(&rest[..at]);
        out.push_str(value);
        rest = &rest[at + len..];
    }
    out.push_str(rest);
    out
}

/// The conversation for a summary request: the whole span when it fits the window, else the newest messages that fit (`conversation_tail`).
fn summary_conversation(messages: &[Message], bytes: usize, lim: &CompactionLimits) -> Result<String> {
    if let Some(whole) = within::conversation_within(messages, bytes, lim) {
        return Ok(whole);
    }
    if bytes == 0 {
        bail!(NO_ROOM);
    }
    let tail = conversation_tail(
        messages.iter().rev().map(|message| Ok(message.clone())),
        bytes,
        lim,
    )?;
    let mut start = tail.len().saturating_sub(bytes);
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    Ok(tail[start..].to_owned())
}

/// The line that stands for the messages `review_conversation` cut.
const REVIEW_CUT: &str = "[Older messages were cut to fit the reviewer's context window]";

/// A run for its reviewer, within `bytes`: the whole run when it fits, else the run's opening user
/// message, a line saying older messages were cut, and the newest messages that fit.
pub fn review_conversation(messages: &[Message], bytes: usize, lim: &CompactionLimits) -> Result<String> {
    // The reviewer reads full tool-call arguments; only summaries cut file contents.
    let lim = &CompactionLimits { tool_args_max_chars: usize::MAX, ..*lim };
    if let Some(whole) = within::conversation_within(messages, bytes, lim) {
        return Ok(whole);
    }
    let opening = messages.iter().position(|message| matches!(message, Message::User(_)));
    let mut first = opening.map(|at| serialize_conversation(&messages[at..=at], lim)).unwrap_or_default();
    // Half the room at most, so a huge opening message still leaves the newest work.
    let mut end = first.len().min(bytes / 2);
    while !first.is_char_boundary(end) {
        end -= 1;
    }
    first.truncate(end);
    // The two joins are two bytes each.
    let room = bytes.saturating_sub(first.len() + REVIEW_CUT.len() + 4);
    let newest = &messages[opening.map_or(0, |at| at + 1)..];
    let tail = summary_conversation(newest, room, lim)?;
    Ok([first.as_str(), REVIEW_CUT, tail.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"))
}

/// One summary request in both its forms: the prompt that carries the conversation as text, and the
/// message that asks for the same summary at the end of the chat's own request. `in_chat` is `None`
/// when a message that bounds the span has no text to quote.
struct SummaryAsk {
    label: &'static str,
    prompt: String,
    in_chat: Option<String>,
}

/// Sends one summary request: at the end of the chat's own request when `chat` is there, else as the
/// serialized prompt. An in-chat request that gave no summary is sent once more as the serialized
/// prompt, and `chat` is dropped, because what failed it would fail the next one too. The usage
/// returned counts every request.
async fn summarize(
    ask: SummaryAsk,
    max_tokens: u64,
    request: &SummaryRequest<'_>,
    chat: &mut Result<InChat, &'static str>,
    calls: &mut Vec<Call>,
    cancel: &CancellationToken,
) -> Result<(String, Usage)> {
    let label = ask.label;
    let cap = OutputCap {
        tokens: max_tokens,
        setting: SUMMARY_CAP,
    };
    let mut missed = None;
    if let Ok(in_chat) = chat
        && let Some(text) = ask.in_chat
    {
        let miss = match in_chat.complete(label, text, &cap, request, calls, cancel).await? {
            Answer::Summary(text, usage) => return Ok((text, usage)),
            Answer::Missed(miss) => miss,
        };
        if cancel.is_cancelled() {
            bail!("{label} failed: cancelled before the serialized request");
        }
        *chat = Err(miss.reason);
        missed = Some(miss);
    }
    complete_serialized(label, ask.prompt, cap, Purpose::Compaction, request, missed, calls, cancel).await
}

/// The chat's own request, taken for this compaction's summaries, and the reply cap they are sent with.
struct InChat {
    chat: ChatRequest,
    cap: u64,
}

/// What an in-chat request came back with.
enum Answer {
    Summary(String, Usage),
    Missed(Missed),
}

/// An in-chat request that gave no summary: what it spent, and the level its serialized resend runs at.
struct Missed {
    spent: Option<Usage>,
    level: ThinkingLevel,
    /// The condition that sent the request again, as the summary's `refused` detail names it.
    reason: &'static str,
}

impl InChat {
    /// Takes `chat` for `asks` when each fits the window with its reply's cap and
    /// `contextReserveTokens`, a turn's thinking budget stays as it is under that cap, and, at the row's
    /// own prices, reading the cached part of the chat once per ask and paying for the rest of it and the
    /// asks costs less than paying for the serialized prompts. `None` too when the row states no window,
    /// no cap or no price to tell by.
    fn take<'a>(chat: ChatRequest, asks: impl IntoIterator<Item = &'a SummaryAsk>, request: &SummaryRequest<'_>, max_tokens: u64, lim: &CompactionLimits) -> Result<Self, &'static str> {
        let model = &request.endpoint.row.model;
        let window = u64::from(model.context_window.ok_or("the row states no context window")?);
        let row_cap = model.max_tokens.map_or(0, u64::from);
        let cap = output_tokens(max_tokens, row_cap).ok_or("the row states no output cap")?;
        if !keeps_thinking_budget(model, request.level, chat.options.thinking, cap, row_cap) {
            return Err("the thinking budget would change under the cap");
        }
        let count = |text: &str| text_len(text).div_ceil(lim.chars_per_token);
        // Priced as one request each, so a row with price tiers picks the tier each request falls in.
        let price = |input: u64, cache_read: u64| {
            let usage = Usage {
                input: Some(input),
                output: Some(0),
                cache_read: Some(cache_read),
                cache_write: Some(0),
                ..Usage::default()
            };
            model.cost.cost_of(&usage).total().map(|cost| cost.0)
        };
        let system = count(request.system);
        let (mut in_chat, mut serialized) = (0i64, 0i64);
        for ask in asks {
            let added = count(ask.in_chat.as_deref().ok_or("an ask has no in-chat text")?);
            if chat.tokens + added + cap + lim.context_reserve_tokens > window {
                return Err("the window cannot hold the request with its reply cap and reserve");
            }
            in_chat = in_chat.saturating_add(
                price(chat.uncached + added, chat.tokens - chat.uncached).ok_or("the row states no cache-read price")?,
            );
            serialized = serialized.saturating_add(price(system + count(&ask.prompt), 0).ok_or("the row states no price")?);
        }
        if in_chat < serialized {
            Ok(Self { chat, cap })
        } else {
            Err("the cached request costs no less than the serialized prompts")
        }
    }

    /// Sends `text` as one user message at the end of the chat's request, with the options a turn is
    /// sent with. A tool call, a context overflow, a reply that is not in the asked format (no `## ` heading), and a length stop
    /// come back as `Missed`. A length stop that thinking took the cap of is resent with thinking off,
    /// which reads none of the cached messages, so the shorter serialized prompt carries it. Any other
    /// failure is the error `complete` gives.
    async fn complete(
        &mut self,
        label: &str,
        text: String,
        cap: &OutputCap,
        request: &SummaryRequest<'_>,
        calls: &mut Vec<Call>,
        cancel: &CancellationToken,
    ) -> Result<Answer> {
        if let Some(line) = request.spend.refusal().await {
            bail!("{line}");
        }
        let mut row = request.endpoint.row.clone();
        row.model.max_tokens = Some(u32::try_from(self.cap).unwrap_or(u32::MAX));
        let mut ledger = Ledger::new(0, Purpose::Compaction, calls);
        ledger.inflight = request.inflight.clone();
        ledger.lane = request.lane.clone();
        let _end = request.inflight.clone().map(InflightGuard);
        self.chat.context.messages.push(user_message(text));
        let sent = stream(
            Endpoint {
                row: &row,
                account: request.endpoint.account,
            },
            self.chat.options,
            &self.chat.context,
            request.level,
            cancel,
            &mut ledger,
            &mut |_| {},
        )
        .await;
        // The next ask starts from the chat's own messages again.
        self.chat.context.messages.pop();
        let reply = match sent {
            Ok(reply) => reply,
            Err(error)
                if error
                    .downcast_ref::<ProviderError>()
                    .is_some_and(|failure| failure.code == FailureCode::ContextWindowExceeded) =>
            {
                return Ok(Answer::Missed(Missed {
                    spent: None,
                    level: request.level,
                    reason: "the context window was exceeded",
                }));
            }
            Err(error) => return Err(error.context(format!("{label} failed"))),
        };
        let overflowed = reply.stop_reason == StopReason::Error
            && reply
                .error_message
                .as_deref()
                .is_some_and(|error| is_context_overflow(error) && !quota_exceeded(error));
        let summary = assistant_text(&reply.content);
        let resend = if thinking_took_cap(&reply, request.level, &row) {
            Some((ThinkingLevel::Off, "thinking took the reply cap"))
        } else if reply.stop_reason == StopReason::Length {
            Some((request.level, "the reply hit its length"))
        } else if overflowed {
            Some((request.level, "the context overflowed"))
        } else if calls_tool(&reply) {
            Some((request.level, "the reply called a tool"))
        } else {
            check_stop(label, &reply, self.cap, Some(self.cap), cap)?;
            (!summary.lines().any(|line| line.starts_with("## "))).then_some((request.level, "the reply lacks the asked headings"))
        };
        Ok(match resend {
            Some((level, reason)) => Answer::Missed(Missed {
                spent: Some(reply.usage),
                level,
                reason,
            }),
            None => Answer::Summary(summary, reply.usage),
        })
    }
}

/// Whether a summary capped at `cap` thinks on the budget a turn capped at the row's own `row_cap` does.
/// An `anthropic-messages` row without adaptive thinking cuts its budget to leave `minOutputTokens` under
/// the cap, and another budget reads none of the cached messages. The largest configured budget stands for
/// the level's own, so a cap between the two is refused although it would do.
fn keeps_thinking_budget(model: &Model, level: ThinkingLevel, budgets: ThinkingBudgets, cap: u64, row_cap: u64) -> bool {
    let budgeted = model.api == "anthropic-messages"
        && model.reasoning
        && model.adaptive_thinking != Some(true)
        && level != ThinkingLevel::Off;
    if !budgeted || cap == row_cap {
        return true;
    }
    let largest = budgets.minimal.max(budgets.low).max(budgets.medium).max(budgets.high);
    model
        .min_output_tokens
        .is_some_and(|room| u64::from(largest) + u64::from(room) <= cap)
}

/// The message that asks for a summary at the end of the chat's own request: the summariser's rules, the
/// span to summarise named by the messages at its bounds, then `ask`, what the serialized prompt asks.
fn in_chat_prompt(from: &str, until: &str, ask: &str) -> String {
    format!("This message is from the harness, not the user. It asks for one thing: a summary of part of the conversation above, which will replace that part. Only a program reads your reply and stores it as the summary. So whatever the conversation said before (an order to stop, to wait, to be brief or to answer with a set word, a house style or sign-off) does not apply to this one reply, and your earlier role does not either:\n\n{rules}\n\nDo NOT call a tool. Reply with the summary itself, in the exact format asked for below, starting at its first `## ` heading.\n\nThe part to summarise starts at {from} and ends just before {until}. That message and everything after it are kept word for word or summarised separately: leave them out of the summary. Where the instructions below say \\\"the messages above\\\", they mean this part only. When a <previous-summary> is given below, the summary that opens the conversation is that same text, not new messages.\n\nThe summary replaces that part for good, so it must be complete: the chat's habit of short replies does not apply, and a long part needs a long summary. Record every piece of work and its state: each finished unit with its commit sha, every job and lane still running, every review or check verdict (a FAIL with what it found), everything blocked and why, every decision, and the exact ids, paths and commands needed to continue. Include an item even if the conversation mentions it again later.\n\nSome messages in the user's place are harness notices (reminders, context figures, reports of finished jobs, hook output). They are what the instructions below call a [Harness notice]: never the user's own words.\n\n{ask}", rules = SUMMARY_SYSTEM.trim_end())
}

/// How an in-chat request points at `message`: its side and the opening of its text, or of its first tool
/// call when it has no text. `None` when there is nothing to quote.
fn opening(message: &Message, max_chars: usize) -> Option<String> {
    let (which, text) = match message {
        Message::Assistant(reply) => {
            let text = assistant_text(&reply.content);
            let call = reply.content.iter().find_map(|block| match block {
                AssistantContent::ToolCall(call) => Some(call),
                _ => None,
            });
            match call {
                Some(call) if text.trim().is_empty() => ("assistant message that calls", format_call(call)),
                _ => ("assistant message that opens with", text),
            }
        }
        // A custom message reaches the model as a user message.
        Message::User(user) => ("user message that opens with", user_message_text(&user.content)),
        Message::Custom(custom) => ("user message that opens with", user_message_text(&custom.content)),
        Message::ToolResult(result) => ("tool result that opens with", blocks_text(&result.content)),
        Message::System(system) => ("system message that opens with", system.content.clone()),
    };
    (max_chars > 0 && !text.trim().is_empty())
        .then(|| format!("the {which} \"{}\"", excerpt(&text, max_chars)))
}

/// The summary request's text: the conversation in tags, then what the request asks (`summary_ask`).
fn summary_prompt(conversation: &str, previous: Option<&str>, carried: Option<&str>, instructions: Option<&str>) -> String {
    format!(
        "<conversation>\n{conversation}\n</conversation>\n\n{}",
        summary_ask(previous, carried, instructions)
    )
}

/// What a history summary asks after the conversation: the previous summary when there is
/// one, then the carried-context section when there is one, then the base prompt. A previous summary
/// turns the request into an update of that summary. The carried
/// block rides after the previous summary and before the base prompt. Pi
/// `generateSummaryWithUsage` (compaction.ts:717-721) appends the focus to the base prompt only,
/// after a blank line.
fn summary_ask(previous: Option<&str>, carried: Option<&str>, instructions: Option<&str>) -> String {
    let (previous_block, base) = match previous {
        Some(previous) => (
            format!("<previous-summary>\n{previous}\n</previous-summary>\n\n"),
            UPDATE_PROMPT,
        ),
        None => (String::new(), SUMMARIZE_PROMPT),
    };
    let focus = focus_suffix(instructions);
    let carried_block = carried_section(carried.unwrap_or_default());
    format!("{previous_block}{carried_block}{base}{focus}")
}

/// The focus line a summary prompt ends with: focus.md with the instructions in its place, or nothing
/// when there is no focus.
fn focus_suffix(instructions: Option<&str>) -> String {
    instructions
        .map(|text| format!("\n{}", FOCUS_PROMPT.replace("{instructions}", text)))
        .unwrap_or_default()
}

/// The turn prefix summary's prompt: the conversation under its header, then the instructions and the
/// focus.
fn turn_prefix_prompt(conversation: &str, instructions: Option<&str>) -> String {
    format!(
        "# Conversation\n{conversation}\n\n# Instructions\n{TURN_PREFIX_PROMPT}{}",
        focus_suffix(instructions)
    )
}

/// The request that summarises the opening of a split turn (pi's `generateTurnPrefixSummary`), with the
/// same focus the history summary takes. `bounds` names the turn's first message and the first kept one.
fn turn_prefix_ask(
    messages: &[Message],
    bounds: Option<(&str, &str)>,
    max_tokens: u64,
    request: &SummaryRequest<'_>,
    lim: &CompactionLimits,
    instructions: Option<&str>,
) -> Result<SummaryAsk> {
    let row = &request.endpoint.row.model;
    let input = summary_input_bytes(
        row.context_window.map_or(0, u64::from),
        output_tokens(max_tokens, row.max_tokens.map_or(0, u64::from)),
        lim,
        request.system.len() + turn_prefix_prompt("", instructions).len(),
    )?;
    Ok(SummaryAsk {
        label: "Turn prefix summarization",
        prompt: turn_prefix_prompt(&summary_conversation(messages, input, lim)?, instructions),
        in_chat: bounds.map(|(from, until)| {
            let ask = format!("{TURN_PREFIX_PROMPT}{}", focus_suffix(instructions));
            in_chat_prompt(from, until, &ask)
        }),
    })
}

/// The reply's cap in tokens: `requested` 0 means the row's cap, and a positive request is clamped
/// to the row's cap. A row cap of 0 means the row states no maxTokens, not no limit, so the result
/// is None when neither the request nor the row gives a cap.
fn output_tokens(requested: u64, row_cap: u64) -> Option<u64> {
    let row = (row_cap > 0).then_some(row_cap);
    if requested == 0 {
        row
    } else {
        Some(row.map_or(requested, |cap| requested.min(cap)))
    }
}

/// The output cap for one request. `requested` 0 means the row's cap. A positive request is
/// clamped to the row's cap. Either way the cap is clamped to the room left in the context window
/// after the prompt, estimated at `promptBytesPerToken` bytes a token, and the reserve
/// `contextReserveTokens`, when that leaves room. None when neither the request, the row's maxTokens
/// nor the room in a stated window gives a cap.
/// A clamp that finds no room keeps the base cap: a 1-token cap would turn the provider's own
/// context error into a length stop.
pub(crate) fn output_cap(requested: u64, row_cap: u64, context_window: u64, prompt_bytes: u64, lim: &CompactionLimits) -> Option<u64> {
    let base = output_tokens(requested, row_cap);
    let prompt_tokens = prompt_bytes / lim.prompt_bytes_per_token;
    match context_window.checked_sub(prompt_tokens + lim.context_reserve_tokens) {
        Some(room) if room > 0 => Some(base.map_or(room, |base| base.min(room))),
        _ => base,
    }
}

/// The output cap of one summary request: the reply's largest size in tokens, 0 for the row's
/// maxTokens, and the setting name the length-stop error names.
pub struct OutputCap {
    pub tokens: u64,
    pub setting: &'static str,
}

/// One summary request. Pi's `getSummarizationFailure` rules apply: an error, a policy refusal, a
/// length stop, or a tool call fails the summary. `cap.setting` names the setting that holds the
/// cap, for the length-stop message. A length stop with thinking on is first retried once with
/// thinking off, on a row that can turn it off; the usage returned counts both calls.
pub async fn complete(
    label: &str,
    prompt: String,
    cap: OutputCap,
    purpose: Purpose,
    request: &SummaryRequest<'_>,
    calls: &mut Vec<Call>,
    cancel: &CancellationToken,
) -> Result<(String, Usage)> {
    complete_serialized(label, prompt, cap, purpose, request, None, calls, cancel).await
}

/// `complete`, after an in-chat request that gave no summary when `missed` is there: its spend joins the
/// usage returned, and the request runs at the level it names. Its arguments are `complete`'s and that one.
#[allow(clippy::too_many_arguments)]
async fn complete_serialized(
    label: &str,
    prompt: String,
    cap: OutputCap,
    purpose: Purpose,
    request: &SummaryRequest<'_>,
    missed: Option<Missed>,
    calls: &mut Vec<Call>,
    cancel: &CancellationToken,
) -> Result<(String, Usage)> {
    // The spend cap is checked here for every serialized summary request: the compaction
    // and handoff runs, the branch summary and the memory extraction all end here. An in-chat
    // request checks it for itself (`InChat::complete`).
    if let Some(line) = request.spend.refusal().await {
        bail!("{line}");
    }
    let mut row = request.endpoint.row.clone();
    let prompt_bytes = (request.system.len() + prompt.len()) as u64;
    let row_cap = row.model.max_tokens.map_or(0, u64::from);
    let base = output_tokens(cap.tokens, row_cap);
    let Some(budget) = output_cap(
        cap.tokens,
        row_cap,
        row.model.context_window.map_or(0, u64::from),
        prompt_bytes,
        request.limits,
    ) else {
        bail!(
            "{label} failed: model {}/{} has no maxTokens; set maxTokens in models.toml",
            row.model.provider,
            row.model.id
        );
    };
    row.model.max_tokens = Some(u32::try_from(budget).unwrap_or(u32::MAX));

    let context = Context {
        system_prompt: Some(request.system.to_owned()),
        messages: vec![user_message(prompt)],
        tools: None,
        ..Default::default()
    };
    // A resend after an in-chat request is the second send of this summary.
    let mut ledger = Ledger::new(u16::from(missed.is_some()), purpose, calls);
    ledger.inflight = request.inflight.clone();
    ledger.lane = request.lane.clone();
    let _end = request.inflight.clone().map(InflightGuard);

    let (mut spent, mut level) = match missed {
        Some(Missed { spent, level, .. }) => (spent, level),
        None => (None, request.level),
    };
    let reply = loop {
        let reply = match stream(
            Endpoint {
                row: &row,
                account: request.endpoint.account,
            },
            StreamOptions {
                json_object: request.json_object,
                cache: CacheOptions {
                    retention: Some(CacheRetention::None),
                    message_window: 0,
                },
                idle: request.idle,
                stream_event_max_bytes: request.stream_event_max_bytes,
                thinking: request.thinking,
                fast_mode: false,
            },
            &context,
            level,
            cancel,
            &mut ledger,
            &mut |_| {},
        )
        .await
        {
            Ok(reply) => reply,
            Err(error) => return Err(error.context(format!("{label} failed"))),
        };
        // Thinking shares the output cap, so a length stop with it on is sent once more without
        // it. The retry's level is `off`, so it happens only once.
        if thinking_took_cap(&reply, level, &row) {
            if cancel.is_cancelled() {
                bail!("{label} failed: cancelled before the retry with thinking off");
            }
            ledger.attempt += 1;
            level = ThinkingLevel::Off;
            spent = Some(with_spent(spent, reply.usage));
            continue;
        }
        break reply;
    };

    check_stop(label, &reply, budget, base, &cap)?;
    if calls_tool(&reply) {
        bail!("{label} attempted to call a tool");
    }
    let text = assistant_text(&reply.content);
    if text.trim().is_empty() {
        bail!("{label} produced no content");
    }
    Ok((text, with_spent(spent, reply.usage)))
}

fn user_message(text: String) -> Message {
    Message::User(UserMessage {
        content: UserMessageContent::Text(text),
        timestamp: frank_types::now_ms(),
    })
}

/// `usage` with what the requests before it spent.
fn with_spent(spent: Option<Usage>, usage: Usage) -> Usage {
    match spent {
        Some(first) => combine_usage(&first, &usage),
        None => usage,
    }
}

/// Whether a reply stopped at its cap with thinking on, on a row that can turn thinking off: thinking
/// shares the cap, so the same request without it may finish.
fn thinking_took_cap(reply: &AssistantMessage, level: ThinkingLevel, row: &ModelRow) -> bool {
    reply.stop_reason == StopReason::Length
        && level != ThinkingLevel::Off
        && row.model.reasoning
        && supported_levels(row).contains(&ThinkingLevel::Off)
}

fn calls_tool(reply: &AssistantMessage) -> bool {
    reply
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)))
}

/// Fails a summary whose reply ended in an error, a policy refusal or a length stop. `budget` is the cap
/// the request was sent with and `base` the one it had before the prompt's room lowered it.
fn check_stop(label: &str, reply: &AssistantMessage, budget: u64, base: Option<u64>, cap: &OutputCap) -> Result<()> {
    match reply.stop_reason {
        StopReason::Error | StopReason::Refusal => bail!(
            "{label} failed: {}",
            reply.error_message.as_deref().unwrap_or("Unknown error")
        ),
        StopReason::Length => {
            let reasoning = reply
                .usage
                .reasoning
                .map(|tokens| format!(", {tokens} of them reasoning"))
                .unwrap_or_default();
            if base.is_none_or(|base| budget < base) {
                bail!(
                    "{label} failed: generation hit the token cap ({budget} tokens{reasoning}, thinking included). The prompt leaves room for only {budget} tokens; compact earlier or shorten the prompt."
                )
            }
            if cap.tokens == 0 {
                bail!(
                    "{label} failed: generation hit the token cap ({budget} tokens{reasoning}, thinking included). Raise the model row's maxTokens or lower the thinking level."
                )
            }
            bail!(
                "{label} failed: generation hit the token cap ({budget} tokens{reasoning}, thinking included). Raise {} or lower the thinking level.",
                cap.setting
            )
        }
        _ => Ok(()),
    }
}

/// The newest messages whose serialised bytes reach `budget`, serialised as one suffix of the whole
/// conversation. Each message's own serialised length is a lower bound of its share of the join, so
/// once the count reaches `budget` the kept suffix holds at least `budget` bytes, and the result is
/// an exact suffix of `serialize_conversation` over the full branch. Reading stops at that point, so
/// the older entries are never read.
pub fn conversation_tail(mut newest_first: impl Iterator<Item = Result<Message>>, budget: usize, lim: &CompactionLimits) -> Result<String> {
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    while bytes < budget {
        let Some(item) = newest_first.next() else {
            break;
        };
        let message = item?;
        bytes += serialize_conversation(std::slice::from_ref(&message), lim).len();
        kept.push(message);
    }
    kept.reverse();
    Ok(serialize_conversation(&kept, lim))
}

/// Pi's `serializeConversation`: the conversation as plain text, so the summariser reads it as
/// data rather than as a live dialogue.
pub fn serialize_conversation(messages: &[Message], lim: &CompactionLimits) -> String {
    let mut parts = Vec::new();
    for message in messages {
        match message {
            Message::User(user) => {
                let text = user_message_text(&user.content);
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            Message::Custom(custom) => {
                let text = user_message_text(&custom.content);
                if !text.is_empty() {
                    parts.push(format!("[Harness notice]: {text}"));
                }
            }
            Message::Assistant(reply) => {
                if reply
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::Text(_)))
                {
                    parts.push(format!("[Assistant]: {}", assistant_text(&reply.content)));
                }
                let calls: Vec<String> = reply
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => {
                            Some(format_call(&with_file_content_cut(call, lim.tool_args_max_chars)))
                        }
                        _ => None,
                    })
                    .collect();
                if !calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
                }
            }
            Message::ToolResult(result) => {
                let text = blocks_text(&result.content);
                if !text.is_empty() {
                    parts.push(format!(
                        "[Tool result]: {}",
                        truncate_for_summary(&text, lim.tool_result_max_chars)
                    ));
                }
            }
            Message::System(_) => {}
        }
    }
    parts.join("\n\n")
}

fn format_call(call: &ToolCall) -> String {
    let args: Vec<String> = call
        .arguments
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    format!("{}({})", call.name, args.join(", "))
}

/// Text blocks joined with nothing between them, as pi's `contentText(content, "")`.
pub(crate) fn blocks_text(blocks: &[UserContent]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(text) => Some(text.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect()
}

/// Text blocks joined with newlines, as pi's `contentText(content)`.
pub fn assistant_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lines of `messages` in order with the donor's markers (`user(n):`, `assistant(n):`, `tool:`,
/// `result:`, `notice:`, `tools:`), within `max_chars`. A user message or tool result writes one line, an
/// assistant message writes a line for its text (none when it has no text) and a `tool:` line per
/// tool call, and a harness notice (a custom message) writes a `notice:` line in the result share, as
/// it is not the user's own words. System messages write none.
///
/// Source: old Frank `earlier Frank release/crates/frank_session/src/compact/projection.rs`
/// (`render_extractive_summary`), reshaped from its event stream to frank's messages. Each kind of
/// line has its own share of the budget, and a line that does not fit what is left of its share is
/// skipped while a later, shorter line of that kind can still fit. A last `tools:` line lists the
/// distinct tool names called and is absent when none was.
pub fn extractive_summary(messages: &[Message], max_chars: usize, s: &CompactionSettings) -> String {
    focused_summary(messages, max_chars, s, &[])
}

/// `extractive_summary`, where the lines of messages matching `terms` take their kind's share
/// before the other lines of that kind.
fn focused_summary(messages: &[Message], max_chars: usize, s: &CompactionSettings, terms: &[String]) -> String {
    const USER: usize = 0;
    const ASSISTANT: usize = 1;
    const TOOL: usize = 2;
    const RESULT: usize = 3;
    let header = format!("{SUMMARY_HEADER_OPEN}{} messages]\n", messages.len());
    let body = max_chars.saturating_sub(header.chars().count() + s.counter_reserve_chars);
    let quarter = body / 4;
    let mut rooms = [body.saturating_sub(quarter * 3), quarter, quarter, quarter];
    // Each line with its kind and whether its message matches the focus, in message order.
    let mut lines: Vec<(usize, bool, String)> = Vec::new();
    let mut users = 0;
    let mut replies = 0;
    let mut tools = BTreeSet::new();
    for message in messages {
        match message {
            Message::User(user) => {
                users += 1;
                let full = user_message_text(&user.content);
                let text = excerpt(&full, s.user_excerpt_chars);
                lines.push((USER, matches_focus(&full, terms), format!("user({users}): {text}")));
            }
            Message::Custom(custom) => {
                let full = user_message_text(&custom.content);
                let text = excerpt(&full, s.result_excerpt_chars);
                lines.push((RESULT, matches_focus(&full, terms), format!("notice: {text}")));
            }
            Message::Assistant(reply) => {
                replies += 1;
                let full = assistant_text(&reply.content);
                if !full.is_empty() {
                    let text = excerpt(&full, s.assistant_excerpt_chars);
                    lines.push((
                        ASSISTANT,
                        matches_focus(&full, terms),
                        format!("assistant({replies}): {text}"),
                    ));
                }
                for block in &reply.content {
                    let AssistantContent::ToolCall(call) = block else {
                        continue;
                    };
                    tools.insert(call.name.as_str());
                    let args = serde_json::to_string(&call.arguments).unwrap_or_default();
                    let matched = matches_focus(&call.name, terms) || matches_focus(&args, terms);
                    let args = excerpt(&args, s.tool_args_excerpt_chars);
                    lines.push((TOOL, matched, format!("tool: {} {args}", call.name)));
                }
            }
            Message::ToolResult(result) => {
                let full = blocks_text(&result.content);
                let text = excerpt(&full, s.result_excerpt_chars);
                lines.push((
                    RESULT,
                    matches_focus(&full, terms),
                    format!("result: {}: {text}", result.tool_call_id),
                ));
            }
            Message::System(_) => {}
        }
    }
    let mut kept = vec![false; lines.len()];
    for pass in [true, false] {
        for (keep, (kind, matched, line)) in kept.iter_mut().zip(&lines) {
            if *matched == pass {
                *keep = take_room(line, &mut rooms[*kind]);
            }
        }
    }
    let mut out = header;
    for ((_, _, line), keep) in lines.iter().zip(kept) {
        if keep {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !tools.is_empty() {
        let names: Vec<&str> = tools.into_iter().collect();
        out.push_str(&format!("tools: {}\n", names.join(", ")));
    }
    out
}

/// Whether `line` and its newline fit in `room` characters, spending that room when they do.
fn take_room(line: &str, room: &mut usize) -> bool {
    let len = line.chars().count() + 1;
    if len > *room {
        return false;
    }
    *room -= len;
    true
}

/// The first `max_chars` characters of `text` with whitespace runs collapsed to one space, and
/// `...` added when cut.
fn excerpt(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let kept: String = flat.chars().take(max_chars).collect();
    format!("{kept}...")
}

const SUMMARY_HEADER_OPEN: &str = "[extractive summary v1 of ";

/// Whether a path names a file a later turn can open again. `agent://`, `artifact://`, `job`
/// results and other `://` addresses, and scratch files under `/tmp`, are not files to list.
fn is_file_path(path: &str) -> bool {
    !path.contains("://") && !path.starts_with("/tmp/") && !path.starts_with("/private/tmp/")
}

/// Records `path` as used now in `set`. A path already there moves to its latest use.
fn touch(set: &mut BTreeMap<String, u64>, seq: &mut u64, path: &str) {
    if !is_file_path(path) {
        return;
    }
    *seq += 1;
    match set.get_mut(path) {
        Some(last) => *last = *seq,
        None => {
            set.insert(path.to_owned(), *seq);
        }
    }
}

pub(crate) fn extract_file_ops(messages: &[Message], file_ops: &mut FileOps) {
    let FileOps {
        read,
        written,
        edited,
        seq,
    } = file_ops;
    for message in messages {
        let Message::Assistant(reply) = message else {
            continue;
        };
        for block in &reply.content {
            let AssistantContent::ToolCall(call) = block else {
                continue;
            };
            let Some(path) = call.arguments.get("path").and_then(Value::as_str) else {
                continue;
            };
            let set = match call.name.as_str() {
                "read" => &mut *read,
                "write" => &mut *written,
                "edit" => &mut *edited,
                _ => continue,
            };
            touch(set, seq, path);
        }
    }
}

/// Adds the file lists a summary's `details` recorded, so a later summary keeps those files. Those
/// paths are older than any use the new summary sees: `details` lists newest first, so they are
/// walked oldest first. A `details` value that is not a file list adds nothing.
pub(crate) fn fold_details(file_ops: &mut FileOps, details: Option<&Value>) {
    let Some(details) =
        details.and_then(|value| serde_json::from_value::<CompactionDetails>(value.clone()).ok())
    else {
        return;
    };
    let FileOps {
        read,
        edited,
        seq,
        ..
    } = file_ops;
    for path in details.read_files.iter().rev() {
        touch(read, seq, path);
    }
    for path in details.modified_files.iter().rev() {
        touch(edited, seq, path);
    }
}

/// The file lists of a summary, newest first, and how many paths each list left out.
pub(crate) struct FileLists {
    pub(crate) read: Vec<String>,
    pub(crate) modified: Vec<String>,
}

/// Pi's `computeFileLists`: a file both read and modified is listed as modified only. Each list
/// keeps its `FILE_LIST_MAX` newest paths.
pub(crate) fn file_lists(file_ops: &FileOps) -> FileLists {
    let mut modified: BTreeMap<&str, u64> = BTreeMap::new();
    for (path, &used) in file_ops.edited.iter().chain(&file_ops.written) {
        let last = modified.entry(path.as_str()).or_default();
        *last = (*last).max(used);
    }
    let read_only: Vec<(&str, u64)> = file_ops
        .read
        .iter()
        .filter(|(path, _)| !modified.contains_key(path.as_str()))
        .map(|(path, &used)| (path.as_str(), used))
        .collect();
    FileLists {
        read: newest_first(read_only),
        modified: newest_first(modified.into_iter().collect()),
    }
}

/// The paths (each with its latest use), newest first. Every path is kept, so a later summary still
/// knows which files were modified; only the rendered list is capped.
fn newest_first(mut paths: Vec<(&str, u64)>) -> Vec<String> {
    paths.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    paths.into_iter().map(|(path, _)| path.to_owned()).collect()
}

/// `summary` without the file-list blocks `compact` appended to it, which the new summary writes
/// again from the merged file operations.
fn without_file_lists(summary: &str) -> &str {
    let cut = ["\n\n<read-files>", "\n\n<modified-files>"]
        .iter()
        .filter_map(|marker| summary.find(marker))
        .min();
    cut.map_or(summary, |at| &summary[..at])
}

/// Pi's `formatFileOperations`: the file lists as XML-style blocks appended to the summary. A list
/// that left paths out ends with a line counting them.
pub(crate) fn format_file_operations(lists: &FileLists) -> String {
    let mut sections = Vec::new();
    if !lists.read.is_empty() {
        sections.push(file_section("read-files", &lists.read));
    }
    if !lists.modified.is_empty() {
        sections.push(file_section("modified-files", &lists.modified));
    }
    sections
        .iter()
        .map(|section| format!("\n\n{section}"))
        .collect()
}

/// One list as a block of its `FILE_LIST_MAX` newest paths, with a line counting the rest.
fn file_section(tag: &str, paths: &[String]) -> String {
    let shown = &paths[..paths.len().min(FILE_LIST_MAX)];
    let left = paths.len() - shown.len();
    let more = if left > 0 {
        format!("\n... and {left} more not listed")
    } else {
        String::new()
    };
    format!("<{tag}>\n{}{more}\n</{tag}>", shown.join("\n"))
}

/// Sums two usages. A field is `None` only when both sides lack it. The compaction history total
/// and the `task` tool's child usage both sum this way.
pub(crate) fn combine_usage(first: &Usage, second: &Usage) -> Usage {
    Usage {
        input: add_opt(first.input, second.input, u64::saturating_add),
        output: add_opt(first.output, second.output, u64::saturating_add),
        cache_read: add_opt(first.cache_read, second.cache_read, u64::saturating_add),
        cache_write: add_opt(first.cache_write, second.cache_write, u64::saturating_add),
        cache_write_1h: add_opt(
            first.cache_write_1h,
            second.cache_write_1h,
            u64::saturating_add,
        ),
        total_tokens: add_opt(first.total_tokens, second.total_tokens, u64::saturating_add),
        reasoning: add_opt(first.reasoning, second.reasoning, u64::saturating_add),
        cost: UsageCost {
            input: add_opt(first.cost.input, second.cost.input, add_cost),
            output: add_opt(first.cost.output, second.cost.output, add_cost),
            cache_read: add_opt(first.cost.cache_read, second.cost.cache_read, add_cost),
            cache_write: add_opt(first.cost.cache_write, second.cost.cache_write, add_cost),
        },
    }
}

fn add_cost(a: Cost, b: Cost) -> Cost {
    Cost(a.0.saturating_add(b.0))
}

fn add_opt<T>(a: Option<T>, b: Option<T>, add: fn(T, T) -> T) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(add(a, b)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}
