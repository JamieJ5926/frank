//! Session entries. JSONL wire shape, pi-compatible field names.
//!
//! Source: pi `packages/coding-agent/src/core/session-manager.ts@746d995`
//! (entry types 57-197, id/parentId tree, ISO-8601 timestamps).

use std::collections::HashMap;

use frank_ai::accounts::SkippedAccount;
use frank_types::{Call, Context, LaneTrigger, Message, SystemMessage, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ask::AskEntry;
pub use super::ask::{AskList, AskPhase, AskRecord};
pub use super::goal::{GoalHandoff, GoalPhase, GoalRecord};
use super::store::{FixedNoteStep, kind_of};
use frank_tool_api::ROOT_ROLE;

/// Current session file version. Pi's `CURRENT_SESSION_VERSION`.
pub const CURRENT_SESSION_VERSION: u32 = 3;

/// The resolved inputs used to construct a child session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildComposition {
    pub seat: Option<String>,
    pub provider: String,
    pub model: String,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_sha256: Option<String>,
    /// The `FRANK_BUILD_SHA` of the daemon that started the lane. Absent on a lane started before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
}

/// First line of a session file. Metadata only, never part of the tree. Pi writes a `cwd` key
/// here; Frank neither writes it nor reads it, so a session is not bound to a directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub id: String,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_event_count: Option<usize>,
    /// On a fork of a session whose damaged line may have hidden a rewind: that line's number. The fork
    /// does not hold the line, so this keeps its export and share refused (`session::rewind`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind_doubt_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_composition: Option<ChildComposition>,
    /// The lane a `task` child or a daemon lane runs as, `<parent session id>#<child id>`. A root
    /// session has none. The metrics index stamps it on the calls this session made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// When the spawner decided this lane should run, in epoch milliseconds, so a
    /// queue wait (`started_ms - queued_at_ms`) can be measured by the archive.
    /// Absent on a lane spawned with no queue and on every session written before
    /// this field existed; the archive then records `queued_at_ms = started_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at_ms: Option<i64>,
    /// What started a session that is not an interactive chat. `None` is interactive, except that a
    /// print run written before this field existed has none either: `listing.rs` tells some of those
    /// by their first message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOrigin>,
    /// What started the lane this session runs as. Absent on a session no lane runs, on a lane
    /// with no recorded trigger, and on every session written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<LaneTrigger>,
}

/// The run a session header records as not an interactive chat. The `/resume` picker drops these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionOrigin {
    /// A print-mode run (`frank -p`, a bare message, or piped stdin).
    Print,
}

impl SessionHeader {
    /// The seat this session runs as, or the root role when it runs outside a lane. `None` for a
    /// lane whose header names no seat, so its calls keep no role rather than a role it did not
    /// run as. A lane is a session with a `child_composition`, which only a lane writes.
    pub fn role(&self) -> Option<&str> {
        match &self.child_composition {
            None => Some(ROOT_ROLE),
            Some(composition) => composition.seat.as_deref(),
        }
    }

    /// Whether this is a lane's transcript: a `task` child or a daemon lane. Only a lane writes a
    /// childComposition, and a lane names itself with lane.
    pub fn is_lane(&self) -> bool {
        self.child_composition.is_some() || self.lane.is_some()
    }
}

/// One entry of a session tree. `id`/`parentId` link entries; `timestamp` is
/// ISO-8601 UTC. The `Unknown` variant keeps future entry types in the tree
/// without entering model context.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntry {
    Message(SessionMessageEntry),
    ModelChange(ModelChangeEntry),
    ThinkingLevelChange(ThinkingLevelChangeEntry),
    Compaction(CompactionEntry),
    BranchSummary(BranchSummaryEntry),
    SessionInfo(SessionInfoEntry),
    Label(LabelEntry),
    RequestEnvelope(RequestEnvelopeEntry),
    Call(CallEntry),
    BashExecution(BashExecutionEntry),
    Goal(GoalEntry),
    Asks(AskEntry),
    BriefAmend(BriefAmendEntry),
    FixedContextNote(FixedContextNoteEntry),
    SystemPrompt(SystemPromptEntry),
    #[serde(untagged)]
    Unknown(UnknownEntry),
}

/// A conversation message. Stores a `frank_types::Message` as-is.
/// A pi `custom_message` line also reads as this, holding a `Message::Custom`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessageEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub message: Message,
}

/// Why a session is on the model a `model_change` records. A file written before the field
/// existed reads as `Restored`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelSource {
    /// `--model` on this launch.
    Launch,
    /// The user picked the model inside the session: `/model`, the panel or the RPC switch.
    User,
    /// The active profile's `root` row.
    Profile,
    /// Moved to a row's `contextPromotionTarget` by an overflow. Never the session's model id.
    Promotion,
    /// Carried over from what the session file already held, or the default model.
    #[default]
    Restored,
}

impl ModelSource {
    fn is_restored(&self) -> bool {
        *self == Self::Restored
    }
}

/// Emitted when the user switches models. The latest entry is selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChangeEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub provider: String,
    pub model_id: String,
    /// The account label the run was on, never its key. Absent when no account was named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The chain step index the run was on. Absent on the plain model-change appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop: Option<usize>,
    /// The accounts the route passed over on its way to this one, and why. Absent when none were.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedAccount>,
    /// Why the session is on this model.
    #[serde(default, skip_serializing_if = "ModelSource::is_restored")]
    pub source: ModelSource,
    /// For a route hop, the model the call left, `provider/id`. Absent on an ordinary model change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_model: Option<String>,
    /// For a route hop, the failure that moved the route, `Code: message`. Absent on an ordinary
    /// model change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// The session's thinking level. Written when a session starts, and when Frank resumes one that saved none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingLevelChangeEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub thinking_level: String,
}

/// Created when context is compacted. The store records the shape and resolves it in context;
/// generating the summary is compaction's job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    /// The context size once this compaction landed: the summary and the kept messages, each
    /// estimated from its text. A reply's real usage is not used, so the system prompt and tool
    /// definitions that `tokens_before` includes are not counted. Absent on files written before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
    /// Absent when Frank writes an ordinary compaction, and on every file written before this field
    /// existed. A value other than `handoff` is kept as the JSON it is and treated as an ordinary
    /// compaction; `null` reads as no method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<CompactionMethod>,
    /// The words that follow the summary in context. Absent on a handoff and on files written before
    /// the field existed; kept as written so the sent text never changes between turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_message: Option<SystemMessage>,
}

/// Written when `/tree` leaves messages behind and the user asks for a summary of them. The
/// summary sits at the new leaf and enters model context as a user message. Donor shape: pi
/// `BranchSummaryEntry` (packages/coding-agent/src/core/session-manager.ts:106-116@746d995).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    /// The leaf the branch was on before the navigation, which the summary describes.
    pub from_id: String,
    pub summary: String,
    /// The file lists the summary kept, which later summaries read back. Absent when no call was
    /// made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// The usage of the summary call. Absent when no call was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// How a compaction entry's summary was made. Any JSON value a file carries is kept as written, so
/// a method this port does not know still round-trips; `null` reads as no method, and a number too
/// large for 64 bits re-saves as a float. Only the string `handoff` marks a handoff document for a
/// fresh context. Reference shape: the session-entries module of the reference repositories, `packages/coding-agent/src/session/session-entries.ts:127-151`
/// and old Frank `crates/frank_session/src/event.rs:280-286`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CompactionMethod(Value);

impl CompactionMethod {
    pub const HANDOFF: &str = "handoff";

    /// The method a summary written for a fresh context carries. `new_context` writes one; no other
    /// path does.
    pub fn handoff() -> Self {
        Self(Value::String(Self::HANDOFF.to_owned()))
    }

    pub fn is_handoff(&self) -> bool {
        self.0.as_str() == Some(Self::HANDOFF)
    }

    /// The method's JSON as written on the file, for readers that count what the entry holds.
    pub fn as_value(&self) -> &Value {
        &self.0
    }
}

/// The session's display name. `/name` and `--name` append one, and the newest on the file names
/// the session. pi `SessionInfoEntry` (session-manager.ts:142-146).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    /// Absent when the writer recorded no name; a blank one reads as no name, as pi does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A note the chat is told and a redraw shows again: that the fixed context is past the compaction
/// threshold, or, with `fallback`, that a compaction summary was written extractively.
/// `fixed_note_in_force` reads the newest one back, until a compaction, a model change or a system
/// prompt resets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixedContextNoteEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub note: String,
    /// Set on the extractive-fallback notice, which does not count as the fixed-context note in
    /// force, so the fixed-context warning is still written after it. An older build ignores the
    /// field and reads an ordinary note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
}

/// The note to show at the end of `entries`: the newest note, fallback notices included, unless a
/// compaction, a model change or a system prompt comes after it. The reset rule is
/// `Kind::fixed_note_step`. `SessionManager::fixed_note_in_force` applies that rule too, but does not
/// count a fallback notice.
pub fn fixed_note_in_force(entries: &[SessionEntry]) -> Option<&str> {
    for entry in entries.iter().rev() {
        match (kind_of(entry).fixed_note_step(), entry) {
            (_, SessionEntry::FixedContextNote(note)) => return Some(&note.note),
            (Some(FixedNoteStep::Reset), _) => return None,
            _ => {}
        }
    }
    None
}

/// A label on an entry of the tree, or the removal of one. Labels are append-only: the newest
/// `label` entry naming a target wins, and one with no label clears it. The entry hangs off the
/// leaf, so a label for an older entry does not move the leaf. pi `LabelEntry`
/// (session-manager.ts:135-139@746d995).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    /// The entry the label is for, which need not be this entry's parent.
    pub target_id: String,
    /// Absent, or blank, clears the label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The exact typed request sent to a model. Credentials are intentionally absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestEnvelopeEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub model: String,
    pub api: String,
    pub provider: String,
    pub thinking_level: frank_types::ThinkingLevel,
    pub system_prompt_sha256: String,
    pub tools_sha256: String,
    pub message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Context>,
}

/// One HTTP attempt, journaled as a child of the leaf. The record is flattened into the entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub call: Call,
}

/// The facts of one bash command the user ran from the chat input, without the entry's place in
/// the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashRun {
    pub command: String,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub exclude_from_context: bool,
    pub truncated: bool,
}

impl BashRun {
    /// Model text for a run that is not excluded from context. pi `bashExecutionToText`
    /// (packages/coding-agent/src/core/messages.ts:82-96@746d995).
    pub fn model_text(&self) -> String {
        self.model_text_with(&self.output)
    }

    /// `model_text` with `output` framed in place of the run's own output, so a caller can cut the
    /// output before it is formatted.
    pub fn model_text_with(&self, output: &str) -> String {
        let mut text = format!("Ran `{}`\n", self.command);
        if output.is_empty() {
            text.push_str("(no output)");
        } else {
            text.push_str("```\n");
            text.push_str(output);
            text.push_str("\n```");
        }
        if self.cancelled {
            text.push_str("\n\n(command cancelled)");
        } else if let Some(code) = self.exit_code.filter(|code| *code != 0) {
            text.push_str(&format!("\n\nCommand exited with code {code}"));
        }
        if self.truncated {
            text.push_str("\n\n[Output truncated to the session's limits]");
        }
        text
    }
}

/// One `bash_execution` entry: a run the user started with `!` or `!!`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub run: BashRun,
}

/// One goal-mode record: the goal as it stood after a round or an end, so a resumed session reads
/// its objective, its round and its status back. `record` is the goal's durable shape; the
/// entry adds its place in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub record: GoalRecord,
}

/// One brief edit a parent made to a running child's first user message. `section` is the heading
/// replaced; `old` and `new` are that section's text before and after; `before` and `after` are the
/// whole first user message before and after the replace. `build_session_context` applies each one
/// in order, so a resumed child keeps the amendment. A brief amendment never enters model context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefAmendEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub section: String,
    pub old: String,
    pub new: String,
    pub before: String,
    pub after: String,
    /// The timestamp of the user message the run edited, which names it where the same text stands
    /// twice. A file written before this was recorded has none, and matches on `before` alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_timestamp: Option<u64>,
}

/// One section of a rendered system prompt: its stable name, the 8-hex FNV-1a of its text, and its
/// byte length. Two prompts that differ in one section differ in that section's record only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptBlockRecord {
    pub name: String,
    pub sha: String,
    pub bytes: u64,
}

/// The system prompt and the offered tools a session was built with. A resume reuses the stored
/// text and tools instead of rebuilding them from disk, so the provider's prompt cache still hits.
/// `text` holds `{cwd}`, `{agent_dir}` and `{home}` tokens in place of the machine's paths.
/// `context_key` names the cwd, agent dir and run overrides the prompt was built under; a resume
/// under another key builds fresh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemPromptEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub text: String,
    pub tools: Vec<Value>,
    pub blocks: Vec<PromptBlockRecord>,
    pub fingerprint: String,
    pub context_key: String,
}

/// What a `profile_applied` entry records: the profile a session started or switched to, the
/// fingerprint of its resolved content, and the build that wrote the entry. An older binary keeps
/// the entry as an [`UnknownEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRecord {
    pub name: String,
    pub fingerprint: String,
    pub binary: String,
    /// The profile was picked for the session: `/profile`, `--profile`, `FRANK_PROFILE` or a daemon
    /// open request. A resume pins a chosen profile even when it is the one the setup already selects.
    /// Older entries carry no flag and read as not chosen.
    #[serde(default)]
    pub chosen: bool,
}

/// An entry type this port does not model. It stays in the tree and never enters model context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnknownEntry {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub timestamp: String,
    #[serde(flatten)]
    pub rest: HashMap<String, Value>,
}

/// The `custom` entry type that records a prompt typed in the chat to a print-origin session, which
/// the `/resume` picker then lists.
pub const CHAT_PROMPT_CUSTOM_TYPE: &str = "chat_prompt";

/// What a session is: `Root` has no parent session, `Fork` names one in its header, and `Empty`
/// holds no conversation yet, so its file may not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionKind {
    Root,
    Fork,
    Empty,
}

/// One row of a session listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub path: String,
    pub id: String,
    pub created: String,
    pub modified: String,
    pub message_count: usize,
    pub first_message: String,
    pub kind: SessionKind,
}

impl SessionKind {
    /// The lowercase name shown in session listings.
    pub fn name(self) -> &'static str {
        match self {
            SessionKind::Root => "root",
            SessionKind::Fork => "fork",
            SessionKind::Empty => "empty",
        }
    }

    /// The kind a listing's lowercase `name` words, `None` for any other word.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "root" => Some(SessionKind::Root),
            "fork" => Some(SessionKind::Fork),
            "empty" => Some(SessionKind::Empty),
            _ => None,
        }
    }
}

mod labels;
pub use labels::labels;

mod wire;
pub(crate) use wire::parse_entry;

impl SessionEntry {
    /// Whether this is a [`CHAT_PROMPT_CUSTOM_TYPE`] entry.
    pub fn is_chat_prompt_marker(&self) -> bool {
        matches!(self, SessionEntry::Unknown(e) if e.kind == "custom"
            && e.rest.get("customType").and_then(Value::as_str) == Some(CHAT_PROMPT_CUSTOM_TYPE))
    }

    pub fn id(&self) -> &str {
        match self {
            SessionEntry::Message(e) => &e.id,
            SessionEntry::ModelChange(e) => &e.id,
            SessionEntry::ThinkingLevelChange(e) => &e.id,
            SessionEntry::Compaction(e) => &e.id,
            SessionEntry::BranchSummary(e) => &e.id,
            SessionEntry::RequestEnvelope(e) => &e.id,
            SessionEntry::Call(e) => &e.id,
            SessionEntry::SessionInfo(e) => &e.id,
            SessionEntry::Label(e) => &e.id,
            SessionEntry::BashExecution(e) => &e.id,
            SessionEntry::Goal(e) => &e.id,
            SessionEntry::Asks(e) => &e.id,
            SessionEntry::BriefAmend(e) => &e.id,
            SessionEntry::FixedContextNote(e) => &e.id,
            SessionEntry::SystemPrompt(e) => &e.id,
            SessionEntry::Unknown(e) => &e.id,
        }
    }

    pub fn parent_id(&self) -> Option<&str> {
        match self {
            SessionEntry::Message(e) => e.parent_id.as_deref(),
            SessionEntry::ModelChange(e) => e.parent_id.as_deref(),
            SessionEntry::ThinkingLevelChange(e) => e.parent_id.as_deref(),
            SessionEntry::Compaction(e) => e.parent_id.as_deref(),
            SessionEntry::BranchSummary(e) => e.parent_id.as_deref(),
            SessionEntry::RequestEnvelope(e) => e.parent_id.as_deref(),
            SessionEntry::Call(e) => e.parent_id.as_deref(),
            SessionEntry::SessionInfo(e) => e.parent_id.as_deref(),
            SessionEntry::Label(e) => e.parent_id.as_deref(),
            SessionEntry::BashExecution(e) => e.parent_id.as_deref(),
            SessionEntry::Goal(e) => e.parent_id.as_deref(),
            SessionEntry::Asks(e) => e.parent_id.as_deref(),
            SessionEntry::BriefAmend(e) => e.parent_id.as_deref(),
            SessionEntry::FixedContextNote(e) => e.parent_id.as_deref(),
            SessionEntry::SystemPrompt(e) => e.parent_id.as_deref(),
            SessionEntry::Unknown(e) => e.parent_id.as_deref(),
        }
    }

    /// Sets the parent a joining run gives its first entry.
    pub fn set_parent_id(&mut self, parent: Option<String>) {
        match self {
            SessionEntry::Message(e) => e.parent_id = parent.clone(),
            SessionEntry::ModelChange(e) => e.parent_id = parent.clone(),
            SessionEntry::ThinkingLevelChange(e) => e.parent_id = parent.clone(),
            SessionEntry::Compaction(e) => e.parent_id = parent.clone(),
            SessionEntry::BranchSummary(e) => e.parent_id = parent.clone(),
            SessionEntry::RequestEnvelope(e) => e.parent_id = parent.clone(),
            SessionEntry::Call(e) => e.parent_id = parent.clone(),
            SessionEntry::SessionInfo(e) => e.parent_id = parent.clone(),
            SessionEntry::Label(e) => e.parent_id = parent.clone(),
            SessionEntry::BashExecution(e) => e.parent_id = parent.clone(),
            SessionEntry::Goal(e) => e.parent_id = parent.clone(),
            SessionEntry::Asks(e) => e.parent_id = parent.clone(),
            SessionEntry::BriefAmend(e) => e.parent_id = parent.clone(),
            SessionEntry::FixedContextNote(e) => e.parent_id = parent.clone(),
            SessionEntry::SystemPrompt(e) => e.parent_id = parent.clone(),
            SessionEntry::Unknown(e) => e.parent_id = parent,
        }
    }

    pub fn timestamp(&self) -> &str {
        match self {
            SessionEntry::Message(e) => &e.timestamp,
            SessionEntry::ModelChange(e) => &e.timestamp,
            SessionEntry::ThinkingLevelChange(e) => &e.timestamp,
            SessionEntry::Compaction(e) => &e.timestamp,
            SessionEntry::BranchSummary(e) => &e.timestamp,
            SessionEntry::RequestEnvelope(e) => &e.timestamp,
            SessionEntry::Call(e) => &e.timestamp,
            SessionEntry::SessionInfo(e) => &e.timestamp,
            SessionEntry::Label(e) => &e.timestamp,
            SessionEntry::BashExecution(e) => &e.timestamp,
            SessionEntry::Goal(e) => &e.timestamp,
            SessionEntry::Asks(e) => &e.timestamp,
            SessionEntry::BriefAmend(e) => &e.timestamp,
            SessionEntry::FixedContextNote(e) => &e.timestamp,
            SessionEntry::SystemPrompt(e) => &e.timestamp,
            SessionEntry::Unknown(e) => &e.timestamp,
        }
    }
}
