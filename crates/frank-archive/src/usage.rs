//! Usage and detail aggregation over Frank's own session journals.
//!
//! Source: old Frank `proto/mux/frank_panel_data/src/session_usage.rs` and
//! `frank_session/src/event.rs` (`MeterRecord`), which read `Meter` lines from the journals into a
//! rolling 24h window. Frank reads its own `Call` entries instead, so the window is the
//! `panel.usageWindowDays` setting, whose default of 1 is that 24h, and a call's `cost` is already
//! nano-USD.
//!
//! A figure the journal does not know stays `None`: a missing token count never sums to zero, and a
//! missing price never prices a call at nothing.

use frank_types::{ErrorClass, Message, Outcome, Purpose, StopReason};

use frank_session::session::entries::{CallEntry, SessionEntry};

const MS_PER_DAY: u64 = 86_400_000;

/// One recorded HTTP attempt, as the Usage tab lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub at_ms: u64,
    pub provider: String,
    pub model: String,
    /// The account label the call drew its key from, never key material.
    pub account: Option<String>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cost_nano_usd: Option<i64>,
    /// False for a call that ended in an error or an abort.
    pub ok: bool,
    /// The failure reason, such as `rate-limit · 429`; None for a successful call.
    pub reason: Option<String>,
}

/// One spending line: a group of records under `key`, with its own sums.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tally {
    pub key: String,
    pub requests: u64,
    pub total_tokens: Option<u64>,
    pub cost_nano_usd: Option<i64>,
}

/// What the Usage tab draws: the records in the window and the three groupings old Frank showed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsageSnapshot {
    pub window_days: u32,
    /// Newest last, in journal order.
    pub records: Vec<UsageRecord>,
    pub by_provider: Vec<Tally>,
    pub by_model: Vec<Tally>,
    pub by_account: Vec<Tally>,
    pub totals: Tally,
}

/// One journal entry kind and how many of them the session holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecordKind {
    User,
    Assistant,
    ToolResult,
    Call,
    Bash,
    Compaction,
    ModelChange,
    SessionInfo,
    Other,
}

impl RecordKind {
    /// The name the panel document and the Detail tab print.
    pub const fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::ToolResult => "tool_result",
            Self::Call => "call",
            Self::Bash => "bash",
            Self::Compaction => "compaction",
            Self::ModelChange => "model_change",
            Self::SessionInfo => "session_info",
            Self::Other => "other",
        }
    }
}

/// One entry kind with its count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindCount {
    pub kind: RecordKind,
    pub count: u64,
}

/// One answered turn: the messages it took and what it cost. `tokens_in` is the prompt side, the
/// input count plus the cache reads and writes, the way old Frank's detail tab read a meter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnCount {
    pub turn: u64,
    pub messages: u64,
    pub tool_calls: u64,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub cost_nano_usd: Option<i64>,
    /// Whether the turn's call succeeded; a turn with no call record is `ok`.
    pub ok: bool,
}

/// The prompt side of one usage record: uncached input plus the cache reads and writes. A journal
/// line a hand edit pushed past `u64::MAX` saturates instead of panicking the panel refresh.
fn prompt_tokens(usage: &frank_types::Usage) -> Option<u64> {
    Some(
        usage
            .input?
            .saturating_add(usage.cache_read?)
            .saturating_add(usage.cache_write?),
    )
}

/// What the Detail tab draws from the journal: the record kinds and the per-turn table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DetailSnapshot {
    pub kinds: Vec<KindCount>,
    pub turns: Vec<TurnCount>,
}

/// Aggregates the call records `entries` holds, keeping those stamped within `window_days` of
/// `now_ms`. A window of zero keeps nothing, which is how a user turns the Usage tab off. A call
/// counts toward the groupings and totals when it succeeded or reported usage or cost, so a call the
/// rule cut still counts. A failed call that reported nothing is listed in `records` and counts as no
/// request.
pub fn snapshot(entries: &[SessionEntry], window_days: u32, now_ms: u64) -> UsageSnapshot {
    let records = records_in_window(entries, window_days, now_ms);
    let spent: Vec<&UsageRecord> = records
        .iter()
        .filter(|record| {
            record.ok
                || record.input.is_some()
                || record.output.is_some()
                || record.total_tokens.is_some()
                || record.cost_nano_usd.is_some()
        })
        .collect();
    let by_provider = group(&spent, |record| Some(record.provider.as_str()));
    let by_model = group(&spent, |record| Some(record.model.as_str()));
    let by_account = group(&spent, |record| record.account.as_deref());
    let totals = tally("", &spent);
    UsageSnapshot {
        window_days,
        records,
        by_provider,
        by_model,
        by_account,
        totals,
    }
}

/// The call records stamped within the window, oldest first.
pub fn records_in_window(
    entries: &[SessionEntry],
    window_days: u32,
    now_ms: u64,
) -> Vec<UsageRecord> {
    if window_days == 0 {
        return Vec::new();
    }
    let window_ms = u64::from(window_days).saturating_mul(MS_PER_DAY);
    entries
        .iter()
        .filter_map(record_of)
        .filter(|record| record.at_ms.saturating_add(window_ms) >= now_ms)
        .collect()
}

fn record_of(entry: &SessionEntry) -> Option<UsageRecord> {
    let SessionEntry::Call(call) = entry else {
        return None;
    };
    Some(record_from(call))
}

/// One `Call` entry as a record. Its timestamp is the attempt's own stamp, which is what the window
/// filters on.
pub fn record_from(call: &CallEntry) -> UsageRecord {
    let usage = &call.call.usage;
    UsageRecord {
        at_ms: frank_session::session::store::millis_from_iso8601(&call.timestamp),
        provider: call.call.provider.clone(),
        model: call.call.model_requested.clone(),
        account: call.call.account.clone(),
        input: usage.input,
        output: usage.output,
        total_tokens: usage.total_tokens,
        cost_nano_usd: call.call.cost.map(|cost| cost.0),
        ok: call.call.outcome == Outcome::Ok,
        reason: failure_reason(&call.call),
    }
}

/// The failure reason of a call: its error class and HTTP status, such as `rate-limit · 429`.
/// `None` for a successful call and for one whose journal names neither.
fn failure_reason(call: &frank_types::Call) -> Option<String> {
    if call.outcome == Outcome::Ok {
        return None;
    }
    let class = call.error_class.map(|class| match class {
        ErrorClass::Transport => "transport",
        ErrorClass::Unauthorized => "unauthorized",
        ErrorClass::RateLimited => "rate-limit",
        ErrorClass::Client => "client",
        ErrorClass::Server => "server",
        ErrorClass::Limit => "limit",
        ErrorClass::Provider => "provider",
    });
    match (class, call.http_status) {
        (Some(class), Some(status)) => Some(format!("{class} · {status}")),
        (Some(class), None) => Some(class.to_owned()),
        (None, Some(status)) => Some(status.to_string()),
        (None, None) => None,
    }
}

fn group(records: &[&UsageRecord], of: impl Fn(&UsageRecord) -> Option<&str>) -> Vec<Tally> {
    let mut keys: Vec<&str> = Vec::new();
    for &record in records {
        if let Some(key) = of(record)
            && !keys.contains(&key)
        {
            keys.push(key);
        }
    }
    keys.into_iter()
        .map(|key| {
            let group: Vec<&UsageRecord> = records
                .iter()
                .copied()
                .filter(|record| of(record) == Some(key))
                .collect();
            tally(key, &group)
        })
        .collect()
}

/// Sums one group. A token total stays unknown as soon as one record's count is unknown, the rule
/// `MeterRecord::fold_totals` follows; a cost total does the same.
fn tally(key: &str, records: &[&UsageRecord]) -> Tally {
    Tally {
        key: key.to_owned(),
        requests: records.len() as u64,
        total_tokens: records
            .iter()
            .map(|record| record.total_tokens)
            .collect::<Option<Vec<u64>>>()
            .map(|counts| counts.into_iter().fold(0u64, u64::saturating_add)),
        cost_nano_usd: records
            .iter()
            .map(|record| record.cost_nano_usd)
            .collect::<Option<Vec<i64>>>()
            .map(|costs| costs.into_iter().fold(0i64, i64::saturating_add)),
    }
}

/// Counts the journal's entry kinds and builds the per-turn table: a turn starts at a user or a
/// custom message and collects the messages, tool calls and call records that follow it.
pub fn detail(entries: &[SessionEntry]) -> DetailSnapshot {
    let mut kinds: Vec<KindCount> = Vec::new();
    let mut turns: Vec<TurnCount> = Vec::new();
    // Whether a turn's token counts came from its call entries, which carry the attempt's own
    // usage, rather than from its assistant messages.
    let mut from_call: Vec<bool> = Vec::new();
    for entry in entries {
        let kind = kind_of(entry);
        match kinds.iter_mut().find(|count| count.kind == kind) {
            Some(count) => count.count += 1,
            None => kinds.push(KindCount { kind, count: 1 }),
        }
        match entry {
            SessionEntry::Message(message) => {
                let is_user = matches!(message.message, Message::User(_) | Message::Custom(_));
                if is_user || turns.is_empty() {
                    turns.push(TurnCount {
                        turn: turns.len() as u64 + 1,
                        messages: 0,
                        tool_calls: 0,
                        tokens_in: None,
                        tokens_out: None,
                        cost_nano_usd: None,
                        ok: true,
                    });
                    from_call.push(false);
                }
                let at = turns.len() - 1;
                let counted = from_call[at];
                let turn = turns.last_mut().expect("a turn was just pushed");
                turn.messages += 1;
                if matches!(message.message, Message::ToolResult(_)) {
                    turn.tool_calls += 1;
                }
                if let Message::Assistant(assistant) = &message.message
                    && !counted
                {
                    turn.tokens_in = sum_known_u64(turn.tokens_in, prompt_tokens(&assistant.usage));
                    turn.tokens_out = sum_known_u64(turn.tokens_out, assistant.usage.output);
                }
            }
            SessionEntry::Call(call) => {
                let at = turns.len().saturating_sub(1);
                let ok = call
                    .call
                    .stop_reason
                    .is_some_and(|reason| !matches!(reason, StopReason::Aborted | StopReason::Error));
                if let Some(turn) = turns.last_mut() {
                    turn.tokens_in = sum_known_u64(turn.tokens_in, prompt_tokens(&call.call.usage));
                    turn.tokens_out = sum_known_u64(turn.tokens_out, call.call.usage.output);
                    turn.cost_nano_usd =
                        sum_known_i64(turn.cost_nano_usd, call.call.cost.map(|c| c.0));
                    // A failed advisor review does not fail the turn it reviewed.
                    if call.call.purpose != Purpose::Advisor {
                        turn.ok = ok;
                    }
                }
                if let Some(from_call) = from_call.get_mut(at) {
                    *from_call = true;
                }
            }
            _ => {}
        }
    }
    kinds.sort_by_key(|count| count.kind);
    DetailSnapshot { kinds, turns }
}

fn sum_known_u64(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    match (total, value) {
        (Some(total), Some(value)) => Some(total.saturating_add(value)),
        (None, value) => value,
        (total, None) => total,
    }
}

fn sum_known_i64(total: Option<i64>, value: Option<i64>) -> Option<i64> {
    match (total, value) {
        (Some(total), Some(value)) => Some(total.saturating_add(value)),
        (None, value) => value,
        (total, None) => total,
    }
}

fn kind_of(entry: &SessionEntry) -> RecordKind {
    match entry {
        SessionEntry::Message(message) => match message.message {
            Message::User(_) | Message::Custom(_) => RecordKind::User,
            Message::Assistant(_) => RecordKind::Assistant,
            Message::ToolResult(_) => RecordKind::ToolResult,
            Message::System(_) => RecordKind::Other,
        },
        SessionEntry::Call(_) => RecordKind::Call,
        SessionEntry::BashExecution(_) => RecordKind::Bash,
        SessionEntry::Compaction(_) => RecordKind::Compaction,
        SessionEntry::ModelChange(_) => RecordKind::ModelChange,
        SessionEntry::SessionInfo(_) => RecordKind::SessionInfo,
        SessionEntry::RequestEnvelope(_)
        | SessionEntry::ThinkingLevelChange(_)
        | SessionEntry::BranchSummary(_)
        | SessionEntry::Goal(_)
        | SessionEntry::Asks(_)
        | SessionEntry::BriefAmend(_)
        | SessionEntry::FixedContextNote(_)
        | SessionEntry::Label(_)
        | SessionEntry::SystemPrompt(_)
        | SessionEntry::Unknown(_) => RecordKind::Other,
    }
}

/// Masks the local part of an account email, keeping its first and last character and its domain.
/// Old Frank `frank_tui/src/panel_model.rs:65` `mask_account_email`, except that a local part with
/// no middle to hide is masked whole: Frank promises a drawn row never carries the raw address.
pub fn mask_account(account: &str) -> String {
    let Some((local, domain)) = account.split_once('@') else {
        return account.to_owned();
    };
    let mut chars = local.chars();
    let Some(first) = chars.next() else {
        return account.to_owned();
    };
    let len = local.chars().count();
    if len <= 2 {
        return format!("{}@{domain}", "*".repeat(len));
    }
    let last = chars
        .next_back()
        .expect("the local part has at least three characters");
    let hidden = chars.count();
    let mut masked = String::with_capacity(account.len());
    masked.push(first);
    masked.extend(std::iter::repeat_n('*', hidden));
    masked.push(last);
    masked.push('@');
    masked.push_str(domain);
    masked
}

