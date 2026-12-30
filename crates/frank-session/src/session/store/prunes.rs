//! What a prune of the live context changed, kept in the session so that a context rebuilt from
//! the file equals the pruned one.
//!
//! It is a `tool_result_prune` entry, held as an [`UnknownEntry`] like the other entry kinds Frank
//! adds to pi's: an older binary keeps it in the tree, puts nothing of it in model context and
//! rebuilds the full results. The pruned results keep their full text in their own entries. An
//! entry applies to the branch it is on.

use frank_types::{Message, TextContent, UserContent};
use serde::{Deserialize, Serialize};

use super::*;
use crate::session::compaction::blocks_text;
use crate::session::entries::UnknownEntry;

/// The `type` of the entry.
pub(super) const KIND: &str = "tool_result_prune";

/// The fixed start and end of the redaction marker in files redacted by a build that left a prune
/// record's copy of the text in place. A result that reads so, in any wording of the marker, keeps
/// reading so.
const LEFT_COPY_PREFIX: &str = "[removed at ";
const LEFT_COPY_SUFFIX: &str = "'s request: contained a password]";

/// A tool result as the pruned context holds it, named by its call id and message time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrunedResult {
    pub tool_call_id: String,
    pub message_timestamp: u64,
    pub text: String,
}

impl PrunedResult {
    /// The record of `message` as it reads now; `None` for a message that is no tool result.
    pub fn of(message: &Message) -> Option<Self> {
        let Message::ToolResult(result) = message else {
            return None;
        };
        Some(Self {
            tool_call_id: result.tool_call_id.clone(),
            message_timestamp: result.timestamp,
            text: blocks_text(&result.content),
        })
    }
}

/// A reply, named by its message time, with the context total it has once the tokens the prune
/// freed ahead of it are taken off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReducedReply {
    pub message_timestamp: u64,
    pub total_tokens: u64,
}

/// The body of one entry.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PruneRecord {
    pub(super) results: Vec<PrunedResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) replies: Vec<ReducedReply>,
}

/// Replaces with `marker` the copy of the result of `tool_call_id` at `message_timestamp` that
/// `entry`, the JSON of a prune entry, holds. Answers whether it changed the entry.
pub(super) fn redact_pruned(
    entry: &mut Value,
    tool_call_id: &str,
    message_timestamp: u64,
    marker: &str,
) -> bool {
    let Some(results) = entry.get_mut("results").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for result in results {
        if result.get("toolCallId").and_then(Value::as_str) == Some(tool_call_id)
            && result.get("messageTimestamp").and_then(Value::as_u64) == Some(message_timestamp)
            && result.get("text").and_then(Value::as_str) != Some(marker)
        {
            result["text"] = Value::String(marker.to_owned());
            changed = true;
        }
    }
    changed
}

fn is_left_copy(text: &str) -> bool {
    text.starts_with(LEFT_COPY_PREFIX) && text.ends_with(LEFT_COPY_SUFFIX)
}

/// Makes `messages` read as the context these results and replies describe; a later record of the
/// same message wins. The live prune and every rebuild go through this one function.
pub fn apply_tool_result_prunes<'a>(
    messages: &mut [Message],
    results: impl IntoIterator<Item = &'a PrunedResult>,
    replies: impl IntoIterator<Item = &'a ReducedReply>,
) {
    let results: HashMap<(&str, u64), &str> = results
        .into_iter()
        .map(|result| {
            (
                (result.tool_call_id.as_str(), result.message_timestamp),
                result.text.as_str(),
            )
        })
        .collect();
    let replies: HashMap<u64, u64> = replies
        .into_iter()
        .map(|reply| (reply.message_timestamp, reply.total_tokens))
        .collect();
    if results.is_empty() && replies.is_empty() {
        return;
    }
    for message in messages {
        match message {
            Message::ToolResult(result) => {
                if let Some(text) = results.get(&(result.tool_call_id.as_str(), result.timestamp))
                    && !is_left_copy(&blocks_text(&result.content))
                {
                    result.content = vec![UserContent::Text(TextContent {
                        text: (*text).to_owned(),
                    })];
                }
            }
            Message::Assistant(reply) => {
                if let Some(total) = replies.get(&reply.timestamp) {
                    reply.usage.total_tokens = Some(*total);
                }
            }
            _ => {}
        }
    }
}

impl SessionManager {
    /// Records what a prune of the live context changed, as a child of the leaf, so every later
    /// rebuild of this branch changes the same. Returns the entry id.
    pub fn append_tool_result_prune(
        &mut self,
        results: Vec<PrunedResult>,
        replies: Vec<ReducedReply>,
    ) -> Result<String> {
        let Value::Object(rest) = serde_json::to_value(PruneRecord { results, replies })? else {
            bail!("a prune record is not a JSON object");
        };
        let entry = SessionEntry::Unknown(UnknownEntry {
            kind: KIND.to_owned(),
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            rest: rest.into_iter().collect(),
        });
        self.push(entry)
    }

    /// Applies the prune entries among `branch` (slot indices, root to leaf) to `messages`, oldest
    /// first.
    pub(super) fn apply_prunes(&self, branch: &[usize], messages: &mut [Message]) -> Result<()> {
        let records = self.prune_records(branch)?;
        apply_tool_result_prunes(
            messages,
            records.iter().flat_map(|(_, record)| &record.results),
            records.iter().flat_map(|(_, record)| &record.replies),
        );
        Ok(())
    }

    /// The prune records among `branch` (slot indices), in order, each with its slot. An entry
    /// whose body does not decode is a warning and applies nothing: the context then holds the
    /// full results, as before the prune.
    pub(super) fn prune_records(&self, branch: &[usize]) -> Result<Vec<(usize, PruneRecord)>> {
        let mut file = None;
        let mut records = Vec::new();
        for &index in branch {
            if self.slots[index].head.kind != Kind::ToolResultPrune {
                continue;
            }
            let entry = self.body_with(index, &mut file)?;
            let SessionEntry::Unknown(entry) = &*entry else {
                continue;
            };
            let rest = entry.rest.clone().into_iter().collect();
            match serde_json::from_value::<PruneRecord>(Value::Object(rest)) {
                Ok(record) => records.push((index, record)),
                Err(error) => eprintln!(
                    "frank: warning: could not read the tool result prune {}: {error}",
                    entry.id
                ),
            }
        }
        Ok(records)
    }
}
