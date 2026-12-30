//! Streaming `Deserialize` for the tagged and untagged message wire types.
//!
//! Serde's `#[serde(tag = ...)]` and `#[serde(untagged)]` encodings decode the whole JSON object
//! into an intermediate `Content` tree before they know which variant it belongs to, and every
//! nested tagged enum does it again. A session entry can carry megabytes of message text, so
//! parsing a large transcript copied and reallocated the whole line at every level. The impls
//! here read the tag first and decode the rest of the map straight into the variant; a map whose
//! tag is not first still decodes, through a JSON value buffer. The same helpers drive the
//! session crate's `SessionEntry` and flattened entries.

use std::borrow::Cow;

use serde::de::{
    self, Deserialize, DeserializeSeed, Deserializer, Error as _, IntoDeserializer, MapAccess,
    SeqAccess, Visitor,
};
use serde_json::{Map, Value};

use crate::{
    AssistantContent, AssistantMessage, CustomMessage, ImageContent, Message, SystemMessage,
    TextContent, ThinkingContent, ToolCall, ToolResultMessage, UserContent, UserMessage,
    UserMessageContent,
};

/// A map key read as text: borrowed from the input when the format lends it, else owned.
pub enum Key<'de> {
    Borrowed(&'de str),
    Owned(String),
}

impl<'de> Key<'de> {
    pub fn as_str(&self) -> &str {
        match self {
            Key::Borrowed(key) => key,
            Key::Owned(key) => key,
        }
    }

    pub fn into_string(self) -> String {
        match self {
            Key::Borrowed(key) => key.to_owned(),
            Key::Owned(key) => key,
        }
    }

    fn into_cow(self) -> Cow<'de, str> {
        match self {
            Key::Borrowed(key) => Cow::Borrowed(key),
            Key::Owned(key) => Cow::Owned(key),
        }
    }

    /// Turns the key into a deserializer, so it can be replayed to a field-identifier visitor.
    pub fn into_deserializer<E: de::Error>(self) -> de::value::CowStrDeserializer<'de, E> {
        self.into_cow().into_deserializer()
    }
}

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KeyVisitor;

        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = Key<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map key")
            }

            fn visit_borrowed_str<E: de::Error>(self, key: &'de str) -> Result<Key<'de>, E> {
                Ok(Key::Borrowed(key))
            }

            fn visit_str<E: de::Error>(self, key: &str) -> Result<Key<'de>, E> {
                Ok(Key::Owned(key.to_owned()))
            }

            fn visit_string<E: de::Error>(self, key: String) -> Result<Key<'de>, E> {
                Ok(Key::Owned(key))
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

/// Reads the next map key as text.
pub fn next_key<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Option<Key<'de>>, A::Error> {
    map.next_key::<Key<'de>>()
}

/// The map that remains after its tag field was read: every other entry is forwarded in order,
/// and a repeated tag field is rejected as serde's internally tagged enum rejects it.
pub struct WithoutTag<'a, A> {
    map: &'a mut A,
    tag: &'static str,
}

impl<'a, A> WithoutTag<'a, A> {
    pub fn new(map: &'a mut A, tag: &'static str) -> Self {
        Self { map, tag }
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for WithoutTag<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error>
    where
        K: DeserializeSeed<'de>,
    {
        let Some(key) = next_key(self.map)? else {
            return Ok(None);
        };
        if key.as_str() == self.tag {
            return Err(A::Error::duplicate_field(self.tag));
        }
        seed.deserialize(key.into_deserializer::<A::Error>())
            .map(Some)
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

/// A map with a tag entry prepended before forwarding the remaining entries. The unknown-entry
/// fallback reads the tag field back as one of its own fields.
pub struct WithTag<'a, A> {
    map: &'a mut A,
    first: Option<(&'static str, String)>,
}

impl<'a, A> WithTag<'a, A> {
    pub fn new(map: &'a mut A, tag: &'static str, value: String) -> Self {
        Self {
            map,
            first: Some((tag, value)),
        }
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for WithTag<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if let Some((tag, _)) = self.first.as_ref() {
            let tag = *tag;
            return seed
                .deserialize(de::value::BorrowedStrDeserializer::<A::Error>::new(tag))
                .map(Some);
        }
        self.map.next_key_seed(seed)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, A::Error>
    where
        V: DeserializeSeed<'de>,
    {
        if let Some((_, value)) = self.first.take() {
            return seed.deserialize(de::value::StringDeserializer::new(value));
        }
        self.map.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        self.map.size_hint().map(|hint| hint + 1)
    }
}

/// Buffers the rest of a map, with its already-read first key and value, as a JSON object. Only
/// maps whose tag is not the first field take this path.
pub fn buffer_map<'de, A>(
    map: &mut A,
    first_key: Key<'de>,
    first_value: Value,
) -> Result<Map<String, Value>, A::Error>
where
    A: MapAccess<'de>,
{
    let mut object = Map::new();
    object.insert(first_key.into_string(), first_value);
    while let Some(key) = next_key(map)? {
        let value: Value = map.next_value()?;
        object.insert(key.into_string(), value);
    }
    Ok(object)
}

const ROLE: &str = "role";
const CONTENT_TYPE: &str = "type";

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(MessageVisitor)
    }
}

struct MessageVisitor;

impl<'de> Visitor<'de> for MessageVisitor {
    type Value = Message;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("internally tagged enum Message")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let Some(first) = next_key(&mut map)? else {
            return Err(A::Error::missing_field(ROLE));
        };
        if first.as_str() != ROLE {
            let first_value: Value = map.next_value()?;
            let object = buffer_map(&mut map, first, first_value)?;
            return message_from_object(object);
        }
        let role: Key<'de> = map.next_value()?;
        match role.as_str() {
            "system" => SystemMessage::deserialize(MapAccessDeserializer(&mut map, ROLE))
                .map(Message::System),
            "user" => {
                UserMessage::deserialize(MapAccessDeserializer(&mut map, ROLE)).map(Message::User)
            }
            "assistant" => AssistantMessage::deserialize(MapAccessDeserializer(&mut map, ROLE))
                .map(Message::Assistant),
            "toolResult" => ToolResultMessage::deserialize(MapAccessDeserializer(&mut map, ROLE))
                .map(Message::ToolResult),
            "custom" => CustomMessage::deserialize(MapAccessDeserializer(&mut map, ROLE))
                .map(Message::Custom),
            other => Err(A::Error::unknown_variant(
                other,
                &["system", "user", "assistant", "toolResult", "custom"],
            )),
        }
    }
}

/// A deserializer for the rest of the map after the tag was read.
struct MapAccessDeserializer<'a, A>(&'a mut A, &'static str);

impl<'de, A: MapAccess<'de>> Deserializer<'de> for MapAccessDeserializer<'_, A> {
    type Error = A::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, A::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(WithoutTag::new(self.0, self.1))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

fn message_from_object<E: de::Error>(mut object: Map<String, Value>) -> Result<Message, E> {
    let role = match object.remove(ROLE) {
        Some(Value::String(role)) => role,
        Some(_) => return Err(E::custom("invalid role")),
        None => return Err(E::missing_field(ROLE)),
    };
    let value = Value::Object(object);
    match role.as_str() {
        "system" => serde_json::from_value::<SystemMessage>(value)
            .map(Message::System)
            .map_err(E::custom),
        "user" => serde_json::from_value::<UserMessage>(value)
            .map(Message::User)
            .map_err(E::custom),
        "assistant" => serde_json::from_value::<AssistantMessage>(value)
            .map(Message::Assistant)
            .map_err(E::custom),
        "toolResult" => serde_json::from_value::<ToolResultMessage>(value)
            .map(Message::ToolResult)
            .map_err(E::custom),
        "custom" => serde_json::from_value::<CustomMessage>(value)
            .map(Message::Custom)
            .map_err(E::custom),
        other => Err(E::unknown_variant(
            other,
            &["system", "user", "assistant", "toolResult", "custom"],
        )),
    }
}

impl<'de> Deserialize<'de> for UserContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(UserContentVisitor)
    }
}

struct UserContentVisitor;

impl<'de> Visitor<'de> for UserContentVisitor {
    type Value = UserContent;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("internally tagged enum UserContent")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let Some(first) = next_key(&mut map)? else {
            return Err(A::Error::missing_field(CONTENT_TYPE));
        };
        if first.as_str() != CONTENT_TYPE {
            let first_value: Value = map.next_value()?;
            let object = buffer_map(&mut map, first, first_value)?;
            return user_content_from_object(object);
        }
        let tag: Key<'de> = map.next_value()?;
        match tag.as_str() {
            "text" => TextContent::deserialize(MapAccessDeserializer(&mut map, CONTENT_TYPE))
                .map(UserContent::Text),
            "image" => ImageContent::deserialize(MapAccessDeserializer(&mut map, CONTENT_TYPE))
                .map(UserContent::Image),
            other => Err(A::Error::unknown_variant(other, &["text", "image"])),
        }
    }
}

fn user_content_from_object<E: de::Error>(
    mut object: Map<String, Value>,
) -> Result<UserContent, E> {
    let tag = match object.remove(CONTENT_TYPE) {
        Some(Value::String(tag)) => tag,
        Some(_) => return Err(E::custom("invalid content type")),
        None => return Err(E::missing_field(CONTENT_TYPE)),
    };
    let value = Value::Object(object);
    match tag.as_str() {
        "text" => serde_json::from_value(value)
            .map(UserContent::Text)
            .map_err(E::custom),
        "image" => serde_json::from_value(value)
            .map(UserContent::Image)
            .map_err(E::custom),
        other => Err(E::unknown_variant(other, &["text", "image"])),
    }
}

impl<'de> Deserialize<'de> for AssistantContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(AssistantContentVisitor)
    }
}

struct AssistantContentVisitor;

impl<'de> Visitor<'de> for AssistantContentVisitor {
    type Value = AssistantContent;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("internally tagged enum AssistantContent")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let Some(first) = next_key(&mut map)? else {
            return Err(A::Error::missing_field(CONTENT_TYPE));
        };
        if first.as_str() != CONTENT_TYPE {
            let first_value: Value = map.next_value()?;
            let object = buffer_map(&mut map, first, first_value)?;
            return assistant_content_from_object(object);
        }
        let tag: Key<'de> = map.next_value()?;
        match tag.as_str() {
            "text" => TextContent::deserialize(MapAccessDeserializer(&mut map, CONTENT_TYPE))
                .map(AssistantContent::Text),
            "thinking" => {
                ThinkingContent::deserialize(MapAccessDeserializer(&mut map, CONTENT_TYPE))
                    .map(AssistantContent::Thinking)
            }
            "toolCall" => ToolCall::deserialize(MapAccessDeserializer(&mut map, CONTENT_TYPE))
                .map(Box::new)
                .map(AssistantContent::ToolCall),
            other => Err(A::Error::unknown_variant(
                other,
                &["text", "thinking", "toolCall"],
            )),
        }
    }
}

fn assistant_content_from_object<E: de::Error>(
    mut object: Map<String, Value>,
) -> Result<AssistantContent, E> {
    let tag = match object.remove(CONTENT_TYPE) {
        Some(Value::String(tag)) => tag,
        Some(_) => return Err(E::custom("invalid content type")),
        None => return Err(E::missing_field(CONTENT_TYPE)),
    };
    let value = Value::Object(object);
    match tag.as_str() {
        "text" => serde_json::from_value(value)
            .map(AssistantContent::Text)
            .map_err(E::custom),
        "thinking" => serde_json::from_value(value)
            .map(AssistantContent::Thinking)
            .map_err(E::custom),
        "toolCall" => serde_json::from_value(value)
            .map(Box::new)
            .map(AssistantContent::ToolCall)
            .map_err(E::custom),
        other => Err(E::unknown_variant(other, &["text", "thinking", "toolCall"])),
    }
}

impl<'de> Deserialize<'de> for UserMessageContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(UserMessageContentView)
    }
}

struct UserMessageContentView;

impl<'de> Visitor<'de> for UserMessageContentView {
    type Value = UserMessageContent;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("untagged enum UserMessageContent")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<UserMessageContent, E> {
        Ok(UserMessageContent::Text(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<UserMessageContent, E> {
        Ok(UserMessageContent::Text(value))
    }

    fn visit_seq<A>(self, seq: A) -> Result<UserMessageContent, A::Error>
    where
        A: SeqAccess<'de>,
    {
        Vec::<UserContent>::deserialize(de::value::SeqAccessDeserializer::new(seq))
            .map(UserMessageContent::Blocks)
    }
}
