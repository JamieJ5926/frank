//! Streaming `Deserialize` for the session entries and the records flattened into them.
//!
//! `SessionEntry` is internally tagged and also has an untagged `Unknown` fallback, so serde's
//! derive decoded every line into a `Content` tree before it could tell which variant the line
//! held. `CallEntry`, `BashExecutionEntry` and `GoalEntry` have flattened records, which serde
//! also buffers into `Content` before decoding the flattened type. A session line can carry
//! megabytes of message text and a large transcript holds tens of thousands of lines, so that
//! buffering copied and reallocated the whole file several times over. These impls read the tag
//! first and decode the rest of the map straight into the variant; a map whose tag is not first
//! falls back to a JSON value buffer.

use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, DeserializeSeed, Deserializer, Error as _, MapAccess, Visitor};
use serde_json::{Map, Value};

use frank_types::wire::{Key, WithTag, WithoutTag, buffer_map, next_key};
use frank_types::{CustomMessage, UserMessageContent};

use super::*;

const ENTRY_TAG: &str = "type";
/// The entry type pi writes for an extension's message. Frank writes the same message as a
/// `message` entry.
const CUSTOM_MESSAGE: &str = "custom_message";
const NO_ENTRY: &str = "data did not match any variant of untagged enum SessionEntry";

/// Parses one session-entry line. A known entry type whose body does not decode is retried as an
/// [`UnknownEntry`], as serde's former untagged fallback did, so a line a newer build wrote a
/// shape for still keeps its place in the tree.
pub(crate) fn parse_entry(line: &str) -> Result<SessionEntry, serde_json::Error> {
    match serde_json::from_str::<SessionEntry>(line) {
        Ok(entry) => Ok(entry),
        Err(error) => match serde_json::from_str::<UnknownEntry>(line) {
            Ok(entry) => Ok(SessionEntry::Unknown(entry)),
            Err(_) => Err(error),
        },
    }
}

impl<'de> Deserialize<'de> for SessionEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(EntryVisitor)
    }
}

struct EntryVisitor;

impl<'de> Visitor<'de> for EntryVisitor {
    type Value = SessionEntry;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("internally tagged enum SessionEntry")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        // Every writer emits the tag first, so the common path streams the variant from the map.
        // Any other field order goes through the JSON value buffer below.
        let Some(first) = next_key(&mut map)? else {
            return Err(A::Error::custom(NO_ENTRY));
        };
        if first.as_str() != ENTRY_TAG {
            let first_value: Value = map.next_value()?;
            let object = buffer_map(&mut map, first, first_value)?;
            return entry_from_object(object);
        }
        let tag: Key<'de> = map.next_value()?;
        match tag.as_str() {
            "message" => variant::<_, SessionMessageEntry>(&mut map).map(SessionEntry::Message),
            "model_change" => {
                variant::<_, ModelChangeEntry>(&mut map).map(SessionEntry::ModelChange)
            }
            "thinking_level_change" => variant::<_, ThinkingLevelChangeEntry>(&mut map)
                .map(SessionEntry::ThinkingLevelChange),
            "compaction" => variant::<_, CompactionEntry>(&mut map).map(SessionEntry::Compaction),
            "branch_summary" => {
                variant::<_, BranchSummaryEntry>(&mut map).map(SessionEntry::BranchSummary)
            }
            "session_info" => {
                variant::<_, SessionInfoEntry>(&mut map).map(SessionEntry::SessionInfo)
            }
            "label" => variant::<_, LabelEntry>(&mut map).map(SessionEntry::Label),
            "request_envelope" => {
                variant::<_, RequestEnvelopeEntry>(&mut map).map(SessionEntry::RequestEnvelope)
            }
            "call" => variant::<_, CallEntry>(&mut map).map(SessionEntry::Call),
            "bash_execution" => {
                variant::<_, BashExecutionEntry>(&mut map).map(SessionEntry::BashExecution)
            }
            "goal" => variant::<_, GoalEntry>(&mut map).map(SessionEntry::Goal),
            "asks" => variant::<_, AskEntry>(&mut map).map(SessionEntry::Asks),
            "brief_amend" => variant::<_, BriefAmendEntry>(&mut map).map(SessionEntry::BriefAmend),
            "fixed_context_note" => {
                variant::<_, FixedContextNoteEntry>(&mut map).map(SessionEntry::FixedContextNote)
            }
            "system_prompt" => {
                variant::<_, SystemPromptEntry>(&mut map).map(SessionEntry::SystemPrompt)
            }
            // Buffered, so a malformed body falls back to `Unknown` here for every reader and
            // not only in `parse_entry`.
            CUSTOM_MESSAGE => {
                let object = buffer_map(&mut map, first, Value::String(tag.into_string()))?;
                entry_from_object(object)
            }
            _ => UnknownEntry::deserialize(MapAccessDeserializer::new(WithTag::new(
                &mut map,
                ENTRY_TAG,
                tag.into_string(),
            )))
            .map(SessionEntry::Unknown),
        }
    }
}

/// Decodes a known variant from the rest of the map, with the tag field already consumed.
fn variant<'de, A, T>(map: &mut A) -> Result<T, A::Error>
where
    A: MapAccess<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(MapAccessDeserializer::new(WithoutTag::new(map, ENTRY_TAG)))
}

/// The slow path for a map whose tag is not its first field.
fn entry_from_object<E: de::Error>(object: Map<String, Value>) -> Result<SessionEntry, E> {
    let tag = match object.get(ENTRY_TAG) {
        Some(Value::String(tag)) => tag.clone(),
        _ => return Err(E::custom(NO_ENTRY)),
    };
    let mut rest = object.clone();
    rest.remove(ENTRY_TAG);
    let parsed = match tag.as_str() {
        "message" => serde_json::from_value::<SessionMessageEntry>(Value::Object(rest))
            .map(SessionEntry::Message),
        "model_change" => serde_json::from_value::<ModelChangeEntry>(Value::Object(rest))
            .map(SessionEntry::ModelChange),
        "thinking_level_change" => {
            serde_json::from_value::<ThinkingLevelChangeEntry>(Value::Object(rest))
                .map(SessionEntry::ThinkingLevelChange)
        }
        "compaction" => serde_json::from_value::<CompactionEntry>(Value::Object(rest))
            .map(SessionEntry::Compaction),
        "branch_summary" => serde_json::from_value::<BranchSummaryEntry>(Value::Object(rest))
            .map(SessionEntry::BranchSummary),
        "session_info" => serde_json::from_value::<SessionInfoEntry>(Value::Object(rest))
            .map(SessionEntry::SessionInfo),
        "label" => {
            serde_json::from_value::<LabelEntry>(Value::Object(rest)).map(SessionEntry::Label)
        }
        "request_envelope" => serde_json::from_value::<RequestEnvelopeEntry>(Value::Object(rest))
            .map(SessionEntry::RequestEnvelope),
        "call" => serde_json::from_value::<CallEntry>(Value::Object(rest)).map(SessionEntry::Call),
        "bash_execution" => serde_json::from_value::<BashExecutionEntry>(Value::Object(rest))
            .map(SessionEntry::BashExecution),
        "goal" => serde_json::from_value::<GoalEntry>(Value::Object(rest)).map(SessionEntry::Goal),
        "asks" => serde_json::from_value::<AskEntry>(Value::Object(rest)).map(SessionEntry::Asks),
        "brief_amend" => serde_json::from_value::<BriefAmendEntry>(Value::Object(rest))
            .map(SessionEntry::BriefAmend),
        "fixed_context_note" => {
            serde_json::from_value::<FixedContextNoteEntry>(Value::Object(rest))
                .map(SessionEntry::FixedContextNote)
        }
        "system_prompt" => serde_json::from_value::<SystemPromptEntry>(Value::Object(rest))
            .map(SessionEntry::SystemPrompt),
        CUSTOM_MESSAGE => serde_json::from_value::<CustomMessageLine>(Value::Object(rest))
            .and_then(SessionMessageEntry::try_from)
            .map(SessionEntry::Message),
        _ => return unknown_from_object(object),
    };
    match parsed {
        Ok(entry) => Ok(entry),
        Err(_) => unknown_from_object(object),
    }
}

/// The body of a pi `custom_message` line.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomMessageLine {
    id: String,
    #[serde(default)]
    parent_id: Option<String>,
    timestamp: String,
    custom_type: String,
    content: UserMessageContent,
    #[serde(default)]
    details: Option<Value>,
    display: bool,
}

impl TryFrom<CustomMessageLine> for SessionMessageEntry {
    type Error = serde_json::Error;

    fn try_from(line: CustomMessageLine) -> Result<Self, Self::Error> {
        let at = chrono::DateTime::parse_from_rfc3339(&line.timestamp)
            .map_err(serde_json::Error::custom)?;
        let millis = u64::try_from(at.timestamp_millis()).map_err(serde_json::Error::custom)?;
        Ok(SessionMessageEntry {
            id: line.id,
            parent_id: line.parent_id,
            timestamp: line.timestamp,
            message: Message::Custom(CustomMessage {
                custom_type: line.custom_type,
                content: line.content,
                display: line.display,
                details: line.details,
                timestamp: millis,
            }),
        })
    }
}

fn unknown_from_object<E: de::Error>(object: Map<String, Value>) -> Result<SessionEntry, E> {
    serde_json::from_value::<UnknownEntry>(Value::Object(object))
        .map(SessionEntry::Unknown)
        .map_err(|_| E::custom(NO_ENTRY))
}

impl<'de> Deserialize<'de> for CallEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let (id, parent_id, timestamp, call) = flat_entry(deserializer)?;
        Ok(CallEntry {
            id,
            parent_id,
            timestamp,
            call,
        })
    }
}

impl<'de> Deserialize<'de> for BashExecutionEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let (id, parent_id, timestamp, run) = flat_entry(deserializer)?;
        Ok(BashExecutionEntry {
            id,
            parent_id,
            timestamp,
            run,
        })
    }
}

impl<'de> Deserialize<'de> for GoalEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let (id, parent_id, timestamp, record) = flat_entry(deserializer)?;
        Ok(GoalEntry {
            id,
            parent_id,
            timestamp,
            record,
        })
    }
}

/// Decodes an entry whose record is flattened into it: `id`, `parentId` and `timestamp` are the
/// entry's own fields, and every other field is handed to `T` as it is read, without serde's
/// `#[serde(flatten)]` content buffer.
fn flat_entry<'de, D, T>(deserializer: D) -> Result<(String, Option<String>, String, T), D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct FlatVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for FlatVisitor<T> {
        type Value = (String, Option<String>, String, T);

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a session entry")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut id: Option<String> = None;
            let mut parent_id: Option<Option<String>> = None;
            let mut timestamp: Option<String> = None;
            let record = {
                let mut fields = FlatFields {
                    map: &mut map,
                    id: &mut id,
                    parent_id: &mut parent_id,
                    timestamp: &mut timestamp,
                };
                T::deserialize(MapAccessDeserializer::new(&mut fields))?
            };
            let id = id.ok_or_else(|| A::Error::missing_field("id"))?;
            let timestamp = timestamp.ok_or_else(|| A::Error::missing_field("timestamp"))?;
            Ok((id, parent_id.flatten(), timestamp, record))
        }
    }

    deserializer.deserialize_map(FlatVisitor(PhantomData))
}

/// The map that hands an entry's own fields to [`flat_entry`] and forwards every other field to
/// the flattened record.
struct FlatFields<'a, A> {
    map: &'a mut A,
    id: &'a mut Option<String>,
    parent_id: &'a mut Option<Option<String>>,
    timestamp: &'a mut Option<String>,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for FlatFields<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error>
    where
        K: DeserializeSeed<'de>,
    {
        loop {
            let Some(key) = next_key(self.map)? else {
                return Ok(None);
            };
            match key.as_str() {
                "id" => {
                    if self.id.is_some() {
                        return Err(A::Error::duplicate_field("id"));
                    }
                    *self.id = Some(self.map.next_value()?);
                }
                "parentId" => {
                    if self.parent_id.is_some() {
                        return Err(A::Error::duplicate_field("parentId"));
                    }
                    *self.parent_id = Some(self.map.next_value()?);
                }
                "timestamp" => {
                    if self.timestamp.is_some() {
                        return Err(A::Error::duplicate_field("timestamp"));
                    }
                    *self.timestamp = Some(self.map.next_value()?);
                }
                _ => {
                    return seed
                        .deserialize(key.into_deserializer::<A::Error>())
                        .map(Some);
                }
            }
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, A::Error>
    where
        V: DeserializeSeed<'de>,
    {
        self.map.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        self.map.size_hint()
    }
}

