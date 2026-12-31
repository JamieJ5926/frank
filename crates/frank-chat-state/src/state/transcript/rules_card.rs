//! The Rules card: every rule interrupt in the transcript folds into one card row per rule. The
//! same fire folds one line into the Decisions card, labelled `code`, so a check made by a regex or
//! by code is visible beside a decision the model made and is never taken for one. A
//! decision-model call's own row comes from the session archive (`fold_decision_call`).

use frank_archive::session_archive::decision_calls::{self, DecisionCallRow};
use frank_tui_chat::chat::model::{DecisionKind, DecisionRow, RuleCardRow};

use super::*;
use std::collections::HashMap;

/// The id of the Rules card, the one transcript row every rule fire folds into.
pub(super) const RULES_CARD_ID: &str = "rules-card";

/// The id of the Decisions card, the one transcript row every decision folds into: a
/// decision-model call and a regex or code check alike.
const DECISIONS_CARD_ID: &str = "decisions-card";

/// What a rule fire did, as the code decision's line reads it: the reply was cut and the rule's
/// reminder went to the model.
const RULE_EFFECT: &str = "the reply was cut and the rule's reminder sent";

/// The rule a rule-interrupt message names, from its `rule="…"` attribute.
pub(super) fn rule_of(custom: &CustomMessage) -> Option<String> {
    let text = user_text(&custom.content);
    let head = text.trim_start().lines().next().unwrap_or_default();
    head.split_once(" rule=\"")
        .and_then(|(_, rest)| rest.split('"').next())
        .map(str::to_owned)
}

/// One rule fire of a rule-interrupt custom message as a Rules card row: its rule from the `rule=`
/// attribute, its matched text decoded from the `Matched:` line, and its body. `None` for any other message.
fn rule_fire(custom: &CustomMessage) -> Option<RuleCardRow> {
    if custom.custom_type != frank_types::RULE_INTERRUPT_TYPE {
        return None;
    }
    let text = user_text(&custom.content);
    let interrupt = frank_tools_lanes::tools::task::card::rule_interrupt(&text)?;
    let last_matched = text
        .lines()
        .find_map(|line| line.strip_prefix("Matched: "))
        .and_then(|matched| serde_json::from_str::<String>(matched).ok())
        .unwrap_or_default();
    let at = custom.timestamp as i64;
    Some(RuleCardRow {
        rule: rule_of(custom).unwrap_or_default(),
        count: 1,
        last_matched,
        body: interrupt.body.to_owned(),
        first_ms: at,
        last_ms: at,
        stops: 1,
    })
}

/// The id of the note card a stop by `rule` draws as, after this prefix.
pub(super) const STOP_ID: &str = "rule-stop:";

/// Numbers the rule stop cards of `rows` in the order they stand: from a rule's second stop the title
/// leads with `×<count>`. The count is over the loaded rows, so it runs again when rows are added,
/// whether live at the end or as an older page in front.
pub(in crate::state) fn number_stops(rows: &mut Rows) {
    let mut counts: HashMap<String, u32> = HashMap::new();
    for at in 0..rows.len() {
        let Entry::Note(card) = &rows[at] else {
            continue;
        };
        if !card.id.starts_with(STOP_ID) {
            continue;
        }
        let count = counts.entry(card.id.clone()).or_default();
        *count += 1;
        let bare = match card.name.split_once(' ') {
            Some((head, rest)) if head.starts_with('×') => rest,
            _ => card.name.as_str(),
        };
        let name = match *count {
            1 => bare.to_owned(),
            count => format!("×{count} {bare}"),
        };
        if name != card.name
            && let Entry::Note(card) = &mut rows[at]
        {
            card.name = name;
            rows.touch(at);
        }
    }
}

/// The newest card in `rows` with `id`, made after the rows before it when there is none.
fn card(rows: &mut Rows, id: &str, name: &str, body: CardBody) -> usize {
    if let Some(at) = rows
        .iter()
        .rposition(|entry| matches!(entry, Entry::Tool(card) if card.id == id))
    {
        return at;
    }
    rows.push(Entry::Tool(ToolCard {
        id: id.to_owned(),
        name: name.to_owned(),
        args: String::new(),
        note: String::new(),
        status: ToolStatus::Ok,
        started: None,
        body,
    }));
    rows.len() - 1
}

/// Folds a rule fire into the Rules card of `rows`, which is made at the first fire and keeps its row.
/// A rule already on the card counts up and takes the fire's matched text and body; a new rule is added
/// after the rules before it. Returns the card's row index.
fn fold_rule_fire(rows: &mut Rows, fire: RuleCardRow) -> usize {
    let at = card(rows, RULES_CARD_ID, "rules", CardBody::Rules(Vec::new()));
    if let Entry::Tool(card) = &mut rows[at]
        && let CardBody::Rules(list) = &mut card.body
    {
        match list.iter_mut().find(|row| row.rule == fire.rule) {
            Some(row) => {
                row.count += 1;
                row.last_matched = fire.last_matched;
                row.body = fire.body;
                row.last_ms = fire.last_ms;
                row.stops += fire.stops;
            }
            None => list.push(fire),
        }
    }
    at
}

/// Appends one decision to the Decisions card of `rows`. Returns the card's row index.
fn fold_decision(rows: &mut Rows, decision: DecisionRow) -> usize {
    let at = card(
        rows,
        DECISIONS_CARD_ID,
        "decisions",
        CardBody::Decisions(Vec::new()),
    );
    if let Entry::Tool(card) = &mut rows[at]
        && let CardBody::Decisions(list) = &mut card.body
    {
        list.push(decision);
    }
    at
}

/// The Decisions card row of one recorded decision-model call: its question, answer, probability,
/// model, latency, cost and effect, as `decision_calls::line` renders them.
pub(super) fn fold_decision_call(rows: &mut Rows, call: &DecisionCallRow) -> usize {
    let line = decision_calls::line(call);
    let name = call
        .question
        .clone()
        .filter(|question| !question.is_empty())
        .unwrap_or_else(|| "?".to_owned());
    // `line` opens `decision <question>: `, so what stands after the first `: ` is the detail; a call
    // with no answer still gives one, because the line names the stage that failed.
    let detail = line
        .split_once(": ")
        .map(|(_, rest)| rest.to_owned())
        .unwrap_or(line);
    fold_decision(
        rows,
        DecisionRow {
            kind: DecisionKind::Model,
            name,
            detail,
            at_ms: call.timestamp_ms,
        },
    )
}

/// Folds a rule-interrupt message into the Rules card and its code decision into the Decisions
/// card. Returns the rows that changed: the Rules card first, then the Decisions card. Every fire
/// folds; `panel.rulesCard` and `chat.showDecisions` only decide whether the chat draws each card.
pub(super) fn fold(rows: &mut Rows, custom: &CustomMessage) -> Vec<usize> {
    let Some(fire) = rule_fire(custom) else {
        return Vec::new();
    };
    let at = fold_rule_fire(rows, fire);
    let decision = fold_decision(
        rows,
        DecisionRow {
            kind: DecisionKind::Code,
            name: rule_of(custom).unwrap_or_default(),
            detail: RULE_EFFECT.to_owned(),
            at_ms: custom.timestamp as i64,
        },
    );
    vec![at, decision]
}

/// One `RULE:` line of an advisor note as a Rules card row: the rule before ` | matched: `, the
/// matched text after it, and the body after a further ` | `. A line with no matched part names only
/// its rule.
fn advisor_fire(rest: &str, at: i64) -> RuleCardRow {
    let (rule, matched, body) = match rest.split_once(" | matched: ") {
        Some((rule, tail)) => {
            let (matched, body) = tail.split_once(" | ").unwrap_or((tail, ""));
            (rule, matched.trim(), body.trim())
        }
        None => (rest, "", ""),
    };
    RuleCardRow {
        rule: rule.to_owned(),
        count: 1,
        last_matched: matched.to_owned(),
        body: body.to_owned(),
        first_ms: at,
        last_ms: at,
        stops: 0,
    }
}

/// Folds the `RULE:` lines of an advisor note into the Rules card of `rows`, one fire per line. Returns
/// false, and changes nothing, unless `custom` is an advisor note with at least one such line.
pub(super) fn fold_advisor(rows: &mut Rows, custom: &CustomMessage) -> bool {
    if custom.custom_type != frank_types::ADVISOR_TYPE {
        return false;
    }
    let Some(body) = custom.advisor_body() else {
        return false;
    };
    let at = custom.timestamp as i64;
    let mut folded = false;
    for rest in body.trim().lines().filter_map(|line| line.trim().strip_prefix("RULE:")) {
        fold_rule_fire(rows, advisor_fire(rest.trim(), at));
        folded = true;
    }
    folded
}

impl ChatState {
    /// Folds a live rule-interrupt message into the Rules card and the Decisions card and marks each
    /// changed row.
    pub(super) fn fold_live(&mut self, custom: &CustomMessage) {
        for at in fold(&mut self.entries, custom) {
            self.touch_row(at);
        }
    }

    /// Draws the decisions the session archive recorded inside the active branch's span on the
    /// Decisions card, so a decision the model made is in the chat and not only in the database.
    /// `branch_from_ms` is the earliest message on the original active branch before any compaction
    /// cut, so a decision attributed to a message the compaction kept out of the model window still
    /// draws. The upper bound stays the newest message in `messages`: a decision made after the
    /// session's newest message is drawn once the next message lands. A chat with no archive, no
    /// timed message, or an archive that will not open draws nothing: the transcript still draws,
    /// and `frank decide list` still names every call.
    pub(super) fn fold_session_decisions(
        &self,
        rows: &mut Rows,
        messages: &[Message],
        branch_from_ms: Option<i64>,
    ) {
        let Some(archive) = self.decisions_archive.as_ref() else {
            return;
        };
        let mut span: Option<(i64, i64)> = None;
        for at in messages.iter().filter_map(message_at_ms) {
            span = Some(match span {
                Some((from, to)) => (from.min(at), to.max(at)),
                None => (at, at),
            });
        }
        let Some((from_ms, to_ms)) = span else {
            return;
        };
        let from_ms = branch_from_ms.map_or(from_ms, |floor| floor.min(from_ms));
        let Ok(conn) = frank_archive::session_archive::open_read_only_at(
            archive,
            u32::try_from(decision_calls::WRITE_BUSY_TIMEOUT_MS).unwrap_or(u32::MAX),
        ) else {
            return;
        };
        let Ok(calls) = decision_calls::in_window(&conn, from_ms, to_ms) else {
            return;
        };
        for call in &calls {
            fold_decision_call(rows, call);
        }
    }
}

/// The epoch milliseconds a message carries; `None` for a system message, which has none.
fn message_at_ms(message: &Message) -> Option<i64> {
    let at = match message {
        Message::System(_) => return None,
        Message::User(user) => user.timestamp,
        Message::Custom(custom) => custom.timestamp,
        Message::Assistant(reply) => reply.timestamp,
        Message::ToolResult(result) => result.timestamp,
    };
    Some(i64::try_from(at).unwrap_or(i64::MAX))
}
