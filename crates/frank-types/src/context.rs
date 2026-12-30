use serde::{Deserialize, Serialize};

use crate::{Message, Tool};

/// A request's system prompt, messages, and tools.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    /// The leading context messages whose signed thinking blocks may not be replayed: a block at an
    /// index below this floor is dropped. A provider binds a thinking signature to the whole request
    /// prefix it was minted under (the system prompt and every message before the block) and
    /// refuses a block from another prefix, so a prefix rewrite makes the blocks behind it
    /// unreplayable. The session store computes it (`SessionManager::thinking_floor`); 0 replays
    /// everything, which is what a request outside a session gets.
    #[serde(default)]
    pub thinking_floor: usize,
    /// The opaque digest of the conversation this request continues (`prompt_cache_key` in
    /// `hash.rs`): the session owner sets it before each run from the live session id, so a
    /// fork or a rebuilt agent sends its own session's key. `None` outside a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_key: Option<u64>,
}
