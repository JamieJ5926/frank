//! The word a lane's lifecycle travels as, shared by the panel wire and every lane report.

use crate::JsonObject;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The daemon-dir file holding the settled lanes the roster retired, one row per lane in the same
/// format as `lanes.tsv`. `frank lane show` reads a retired lane from it.
pub const LANES_ARCHIVE_FILE: &str = "lanes-archive.tsv";

/// A lane's state, the one type a lane's lifecycle is reported in: the daemon's roster, its durable
/// rows, a lane's report to the `task` call that spawned it, and the panel all speak it.
///
/// `unknown` is a lane whose source reported a word this build does not know, so a reader never
/// reads an unknown state as settled. `#[serde(other)]` and [`Self::from_word`] are what make that
/// word arrive at all instead of failing the row that carried it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneState {
    Running,
    Completed,
    Failed,
    Cancelled,
    /// Ended because the seat's budget ran out, not because the work failed.
    Budget,
    /// A word this build does not know.
    #[serde(other)]
    Unknown,
}

impl LaneState {
    /// The lowercase word this state travels as, in a wire row and in a durable row.
    pub fn as_str(self) -> &'static str {
        match self {
            LaneState::Running => "running",
            LaneState::Completed => "completed",
            LaneState::Failed => "failed",
            LaneState::Cancelled => "cancelled",
            LaneState::Budget => "budget",
            LaneState::Unknown => "unknown",
        }
    }

    /// The state a word names. A word this build does not know is [`LaneState::Unknown`], so no
    /// caller keeps a table of its own and a state added later is never read as settled.
    pub fn from_word(word: &str) -> Self {
        match word {
            "running" => LaneState::Running,
            "completed" => LaneState::Completed,
            "failed" => LaneState::Failed,
            "cancelled" => LaneState::Cancelled,
            "budget" => LaneState::Budget,
            _ => LaneState::Unknown,
        }
    }

    /// True for a lane that has ended, in a state this build understands. The only states a reader
    /// may take as finished.
    pub fn is_settled(self) -> bool {
        matches!(
            self,
            LaneState::Completed | LaneState::Failed | LaneState::Cancelled | LaneState::Budget
        )
    }
}

/// What started a lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneTrigger {
    /// `frank lane spawn` or a chat's `task` call.
    Person,
    /// A `frank schedule` fire.
    Schedule,
    /// A `lanes.refill` launch.
    Pool,
    /// A word this build does not know.
    #[serde(other)]
    Unknown,
}

impl LaneTrigger {
    /// The lowercase word this trigger travels as.
    pub fn as_str(self) -> &'static str {
        match self {
            LaneTrigger::Person => "person",
            LaneTrigger::Schedule => "schedule",
            LaneTrigger::Pool => "pool",
            LaneTrigger::Unknown => "unknown",
        }
    }

    /// The trigger a word names. A word this build does not know is [`LaneTrigger::Unknown`].
    pub fn from_word(word: &str) -> Self {
        match word {
            "person" => LaneTrigger::Person,
            "schedule" => LaneTrigger::Schedule,
            "pool" => LaneTrigger::Pool,
            _ => LaneTrigger::Unknown,
        }
    }
}

/// What the workflow check recorded for a settled lane: whether it ran the playbook its brief named.
/// Stored as JSON on the lane's durable row (field 29) and sent on the wire as `workflow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowVerdict {
    /// The brief's first user message names no playbook, so there is no workflow to check.
    NoPlaybook,
    /// The named playbook was never read.
    Unread,
    /// The playbook was read, but `gaps` required items are missing (a step not copied into a todo call, a principle not read), or `claims` principle leaves the report claims were never read.
    Gaps { gaps: usize, claims: usize },
    /// Every required item is present.
    Pass,
    /// The check could not run. `reason` is one line.
    Unchecked { reason: String },
}

impl fmt::Display for WorkflowVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkflowVerdict::NoPlaybook => f.write_str("no-playbook"),
            WorkflowVerdict::Unread => f.write_str("unread"),
            WorkflowVerdict::Gaps { gaps, claims } => write!(f, "gaps {gaps} claims {claims}"),
            WorkflowVerdict::Pass => f.write_str("pass"),
            WorkflowVerdict::Unchecked { .. } => f.write_str("unchecked"),
        }
    }
}

/// The settle judge's tally over a settled lane's brief acceptance bullets: `pass` bullets scored
/// at or above the threshold, out of `total`. Stored as JSON on the lane's durable row and sent on
/// the wire as `judge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeTally {
    pub pass: usize,
    pub total: usize,
}

/// The last tool call a lane started: its name and arguments. The `task` card turns it into the
/// `{last_tool}` text with the theme's `taskLastToolChars`, so the daemon carries it raw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneTool {
    pub name: String,
    pub args: JsonObject,
}

/// What a lane is producing now: the blocks of its message in progress and its running tool calls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneLive {
    /// The count of messages the run had finished when this one began, so two messages never read as one.
    #[serde(default)]
    pub message: u64,
    /// The message's blocks in stream order. Empty between messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<LiveBlock>,
    /// The tool calls executing now. Their message has ended, so the session file holds their rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<RunningCall>,
}

/// One block of a message in progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LiveBlock {
    Thinking { text: String },
    Text { text: String },
    /// `id` is empty when the stream named none; `args` is the raw JSON received so far.
    Tool { id: String, name: String, args: String },
}

/// A tool call executing now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningCall {
    pub id: String,
    /// When it started, in Unix milliseconds.
    pub since_ms: u64,
}

impl LaneLive {
    /// The live state of a source that carries only reply text (a feed row, an older daemon). Empty text gives no block.
    pub fn from_text(text: String) -> Self {
        let blocks = if text.is_empty() {
            Vec::new()
        } else {
            vec![LiveBlock::Text { text }]
        };
        Self {
            blocks,
            ..Self::default()
        }
    }

    /// No block and no running call.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.running.is_empty()
    }
}

/// The text of a yield payload that carries no `report`: its `summary`, `files`, `architecture` and
/// `explanation` fields in that order, a string field as it is and any other as pretty JSON. `None`
/// when the yield has a `report` or none of those fields.
pub fn yield_payload_text(data: &Option<serde_json::Value>) -> Option<String> {
    let data = data.as_ref()?;
    if data
        .get("report")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
    {
        return None;
    }
    let parts: Vec<String> = ["summary", "files", "architecture", "explanation"]
        .iter()
        .filter_map(|key| data.get(*key))
        .filter_map(|value| match value {
            serde_json::Value::Null => None,
            serde_json::Value::String(text) => Some(text.trim().to_owned()),
            other => serde_json::to_string_pretty(other).ok(),
        })
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// The object a yield envelope's `data` holds: an object, or the JSON text of one. Raw control
/// characters inside the text's strings (a line break a model wrote into a string) are escaped when the
/// text does not parse as it is.
fn envelope_object(level: &serde_json::Value) -> Option<serde_json::Value> {
    match level.get("data")? {
        inner @ serde_json::Value::Object(_) => Some(inner.clone()),
        serde_json::Value::String(text) => {
            let text = text.trim();
            serde_json::from_str::<serde_json::Value>(text)
                .or_else(|_| serde_json::from_str(&escape_raw_control_in_strings(text)))
                .ok()
                .filter(serde_json::Value::is_object)
        }
        _ => None,
    }
}

/// The JSON text with each control character inside a string literal written as its `\u00XX` escape.
fn escape_raw_control_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            } else if (ch as u32) < 0x20 {
                out.push_str(&format!("\\u{:04x}", ch as u32));
                continue;
            }
        } else if ch == '"' {
            in_string = true;
        }
        out.push(ch);
    }
    out
}

/// The innermost envelope of a yield: its `data` read down at most four levels, stopping at a level with a
/// non-blank `report` or a verdict field of its own. The verdict fields are the ones `yield_report` renders.
fn innermost_envelope(data: &serde_json::Value) -> Option<serde_json::Value> {
    let mut level = envelope_object(data)?;
    for _ in 1..4 {
        let own = level
            .get("report")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
            || ["details", "summary", "architecture", "files", "explanation"]
                .iter()
                .any(|key| level.get(*key).is_some());
        if own {
            break;
        }
        match envelope_object(&level) {
            Some(next) => level = next,
            None => break,
        }
    }
    Some(level)
}

/// The string `report` from a yield payload, or the payload when a bare yield stored the last
/// reply as a string. Absent when the yield carried no report text.
pub fn yield_report(data: &Option<serde_json::Value>) -> Option<String> {
    let data = data.as_ref()?;
    if let Some(text) = data.as_str() {
        let text = text.trim();
        return (!text.is_empty()).then(|| text.to_owned());
    }
    // A top-level `report` wins: daemon marks are written there over a verifier's envelope.
    let has_report = data
        .get("report")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    // A verifier's yield arrives in a `data` envelope: the payload object, or its JSON text.
    // The trimmed text of a `data` string that is no JSON object: the report itself, returned only after
    // the outer object's report, details and summary shapes all miss.
    let mut bare_fallback = None;
    let envelope = if has_report {
        None
    } else {
        match data.get("data") {
            Some(serde_json::Value::String(text)) if envelope_object(data).is_none() => {
                let trimmed = text.trim();
                bare_fallback = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                None
            }
            _ => innermost_envelope(data),
        }
    };
    let data = envelope.as_ref().unwrap_or(data);
    if let Some(report) = data
        .get("report")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(report.to_owned());
    }
    // A verifier seat yields `{"status": ..., "details": ...}`: the verdict and its details.
    if let Some(details) = data
        .get("details")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return match data
            .get("status")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(status) => Some(format!("VERDICT {status}\n{details}")),
            None => Some(details.to_owned()),
        };
    }
    // An explorer seat yields `summary`, `architecture` and `files`: its text, then one line per file.
    if ["summary", "architecture", "files"].iter().any(|key| data.get(*key).is_some()) {
        let mut parts = Vec::new();
        for key in ["summary", "architecture"] {
            if let Some(text) = data.get(key).and_then(serde_json::Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
                parts.push(text.to_owned());
            }
        }
        if let Some(files) = data.get("files").and_then(serde_json::Value::as_array) {
            let lines: Vec<String> = files
                .iter()
                .filter_map(|file| {
                    let path = file.get("path").and_then(serde_json::Value::as_str)?;
                    let description = file.get("description").and_then(serde_json::Value::as_str).unwrap_or("");
                    Some(format!("{path}: {description}"))
                })
                .collect();
            if !lines.is_empty() {
                parts.push(lines.join("\n"));
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    // A bare `data` string that is no JSON object is the report text, ahead of the rendered-whole fallback.
    // Any structured key beside it (a non-blank `status`, or a field the renders above show) keeps the
    // rendered object, so no field is hidden behind the bare text.
    let has_structured = data
        .get("status")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
        || ["details", "summary", "architecture", "files", "explanation"]
            .iter()
            .any(|key| data.get(*key).is_some());
    if let Some(text) = bare_fallback
        && !has_structured
    {
        return Some(text);
    }
    // A reviewer's `explanation` is its report text: its line breaks stay, so a `Reviewed head:` line is a line
    // the archive and the settle guard can read. Its `findings` follow it, then any other field as JSON, so no
    // finding the owner needs is dropped.
    if let Some(text) = data
        .get("explanation")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let mut parts = vec![text.to_owned()];
        if let Some(findings) = data.get("findings").and_then(serde_json::Value::as_array) {
            parts.extend(findings.iter().map(finding_text));
        }
        let rest: serde_json::Map<String, serde_json::Value> = data
            .as_object()?
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "explanation" | "findings"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !rest.is_empty() {
            parts.push(serde_json::Value::Object(rest).to_string());
        }
        return Some(parts.join("\n\n"));
    }
    // Any other object is rendered whole rather than dropped, so no shape is lost silently.
    let object = data.as_object()?;
    (!object.is_empty()).then(|| serde_json::to_string(object).ok()).flatten()
}

/// One reviewer finding as text: its `P<priority> <file>:<start>-<end> <title>` line, then its body. Each field that
/// line does not show (`confidence`, or a `file_path`, `title` or `body` that is no string) follows as one JSON object
/// line. A finding that is no object is its JSON text.
fn finding_text(finding: &serde_json::Value) -> String {
    let Some(object) = finding.as_object() else {
        return finding.to_string();
    };
    let field = |key: &str| object.get(key).and_then(serde_json::Value::as_str).unwrap_or("");
    let number = |key: &str| object.get(key).map(serde_json::Value::to_string).unwrap_or_default();
    let mut text = format!(
        "P{} {}:{}-{} {}\n{}",
        number("priority"),
        field("file_path"),
        number("line_start"),
        number("line_end"),
        field("title"),
        field("body"),
    );
    // The line above shows every priority and line number, and a path, title or body only when it is a string.
    let shown = |key: &str| match key {
        "priority" | "line_start" | "line_end" => true,
        "file_path" | "title" | "body" => object.get(key).is_some_and(serde_json::Value::is_string),
        _ => false,
    };
    let rest: serde_json::Map<String, serde_json::Value> = object
        .iter()
        .filter(|(key, _)| !shown(key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if !rest.is_empty() {
        text.push('\n');
        text.push_str(&serde_json::Value::Object(rest).to_string());
    }
    text
}

/// The trimmed text of a string field, or `None` when the field is absent, not a string or blank.
fn field_text<'a>(object: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> Option<&'a str> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The keys of a yield's object that `yield_report` renders, from the branch it takes: a `report`; a verdict's
/// `details` and `status`; or an explorer's `summary`, `architecture` and `files`. An `explanation` renders every key
/// except a `findings` that is no array, and the whole-object rendering renders every key.
fn rendered_fields(object: &serde_json::Map<String, serde_json::Value>) -> Vec<&str> {
    if field_text(object, "report").is_some() {
        return vec!["report"];
    }
    if field_text(object, "details").is_some() {
        return if field_text(object, "status").is_some() {
            vec!["details", "status"]
        } else {
            vec!["details"]
        };
    }
    let mut shown = Vec::new();
    if field_text(object, "summary").is_some() {
        shown.push("summary");
    }
    if field_text(object, "architecture").is_some() {
        shown.push("architecture");
    }
    let file_lines = object
        .get("files")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|files| {
            files
                .iter()
                .any(|file| file.get("path").and_then(serde_json::Value::as_str).is_some())
        });
    if file_lines {
        shown.push("files");
    }
    if !shown.is_empty() {
        return shown;
    }
    if field_text(object, "explanation").is_some() {
        return object
            .iter()
            .filter(|(key, value)| key.as_str() != "findings" || value.is_array())
            .map(|(key, _)| key.as_str())
            .collect();
    }
    object.keys().map(String::as_str).collect()
}

/// The fields of `object` that `shown` does not name, skipping a null or blank one, which has no text to show.
fn unshown_fields<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    shown: &[&str],
) -> Vec<(&'a str, &'a serde_json::Value)> {
    object
        .iter()
        .filter(|(key, value)| {
            !shown.contains(&key.as_str())
                && match value {
                    serde_json::Value::Null => false,
                    serde_json::Value::String(text) => !text.trim().is_empty(),
                    _ => true,
                }
        })
        .map(|(key, value)| (key.as_str(), value))
        .collect()
}

/// The text of a yield's accepted payload for `frank lane show --report`: the text `yield_report` renders (or, when it
/// renders none, the payload's `summary`, `files`, `architecture` and `explanation`), then every field that rendering
/// left out, under its field name: a string whole, any other value as pretty JSON. A payload that is one report is
/// that report alone.
pub fn yield_hand_in_text(data: &Option<serde_json::Value>) -> Option<String> {
    let report = yield_report(data);
    let fallback = report.is_none();
    let rendered = report.or_else(|| yield_payload_text(data));
    let payload = data.as_ref()?;
    let Some(top) = payload.as_object() else {
        return rendered;
    };
    let has_report = field_text(top, "report").is_some();
    // The `data` envelope `yield_report` reads: none when the payload's own report wins.
    let envelope = if has_report {
        None
    } else {
        innermost_envelope(payload)
    };
    // The envelope levels between the payload and the one read, outermost first. Each is a strict part of the level
    // inside it, so the first one equal to the level read is that level.
    let mut outer_levels = Vec::new();
    if let Some(last) = &envelope {
        let mut next = envelope_object(payload);
        while let Some(current) = next {
            if &current == last {
                break;
            }
            next = envelope_object(&current);
            outer_levels.push(current);
        }
    }
    let level = envelope
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .unwrap_or(top);
    // `yield_report`'s bare fallback: a payload with no report whose `data` string is no JSON object is that report
    // text, unless a structured key sits beside it.
    let has_structured = field_text(top, "status").is_some()
        || ["details", "summary", "architecture", "files", "explanation"]
            .iter()
            .any(|key| top.get(*key).is_some());
    let bare = !has_report && envelope.is_none() && field_text(top, "data").is_some() && !has_structured;
    let shown = if bare { vec!["data"] } else { rendered_fields(level) };
    let mut extra = unshown_fields(level, &shown);
    if envelope.is_some() {
        for outer in outer_levels.iter().rev() {
            if let Some(object) = outer.as_object() {
                extra.extend(unshown_fields(object, &["data"]));
            }
        }
        // The payload's own `data` is the link down to the level read; its other fields are not rendered. Its text
        // fields are rendered only when `yield_payload_text` gave the text.
        let top_shown = if fallback {
            vec!["data", "summary", "architecture", "files", "explanation"]
        } else {
            vec!["data"]
        };
        extra.extend(unshown_fields(top, &top_shown));
    }
    // Keep a nested `data` envelope even when its report duplicates the top-level report. The
    // envelope can carry sibling fields (artifacts, routing, details) that the top-level rendering
    // does not contain; dropping the whole envelope would lose those fields.
    let mut parts: Vec<String> = rendered.into_iter().collect();
    parts.extend(extra.into_iter().filter_map(|(key, value)| {
        let text = match value {
            serde_json::Value::String(text) => text.trim().to_owned(),
            other => serde_json::to_string_pretty(other).ok()?,
        };
        Some(format!("{key}:\n{text}"))
    }));
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// How far a seat may delegate, from `prompt.delegation` and a role file's `delegation`
/// frontmatter. The levels are cumulative: each one keeps everything below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Delegation {
    /// The seat works alone: no `task` children.
    #[default]
    Off,
    /// Read-only workers: `explorer`, `researcher`, `watcher` and every seat the
    /// `tools.readerRoles` list makes a reader.
    Swarm,
    /// `Swarm` plus the writer and check seats: `implementer`, `mechanical`, `planner`,
    /// `reviewer`, `diagnose`, `verifier`.
    Delegate,
    /// `Delegate` plus the Frank unit seat `frank`.
    Orchestrate,
}

impl Delegation {
    const LADDER: [Self; 4] = [Self::Off, Self::Swarm, Self::Delegate, Self::Orchestrate];

    /// The wire name: the setting value and the `delegation` a role file stores.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Swarm => "swarm",
            Self::Delegate => "delegate",
            Self::Orchestrate => "orchestrate",
        }
    }

    /// The level a name stands for, or `None` for a name off the ladder.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::LADDER.into_iter().find(|level| level.name() == name)
    }

    /// Where the level sits on the ladder, from 0 for `off` to 3 for `orchestrate`, so two levels
    /// compare and a child's level takes the smaller of its own and its parent's.
    pub fn rank(self) -> usize {
        Self::LADDER
            .iter()
            .position(|level| *level == self)
            .unwrap_or(0)
    }

    /// Whether a child this agent spawns hands off at the gate: at `delegate` and above.
    pub fn gates_children(self) -> bool {
        self.rank() >= Self::Delegate.rank()
    }

    /// Whether `{{#if delegation}}` blocks are kept: at every level above `off`.
    pub fn keeps_template(self) -> bool {
        self != Self::Off
    }
}
