//! The stdio RPC protocol that `frank --mode rpc` reads on stdin and writes on stdout. Its types
//! follow pi's `rpc-types.ts`. `protocol` re-exports every item here, so the paths under
//! `protocol` keep resolving.

use serde::{Deserialize, Serialize};

/// The queued messages a `clear_queue` drops: by text, oldest first (an older chat sends only these,
/// and a text that appears twice drops its oldest queued copy for each listing), or by the id each
/// queued message was answered with (`steering_ids`, `follow_up_ids`), one copy per id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedTexts {
    #[serde(default)]
    pub steering: Vec<String>,
    #[serde(default)]
    pub follow_up: Vec<String>,
    #[serde(default)]
    pub steering_ids: Vec<String>,
    #[serde(default)]
    pub follow_up_ids: Vec<String>,
}

impl QueuedTexts {
    /// Whether the listing names nothing to drop.
    pub fn is_empty(&self) -> bool {
        self.steering.is_empty()
            && self.follow_up.is_empty()
            && self.steering_ids.is_empty()
            && self.follow_up_ids.is_empty()
    }
}

/// Which transcript views a [`RpcCommand::Mirror`] reply carries besides the base fields. The
/// transcript itself always rides once, as `messages`, alongside the small derived pieces a client
/// needs to draw a session it has just joined (`control`, `roster`). A view a client is not drawing
/// costs nothing: `/tree` and the panel's usage window ask for `tree`, the reports that count or show
/// old replies ask for `branch`, and `/fork` asks for `fork`.
///
/// `Default` is every part, because a client that sends no `parts` is an older client that draws all
/// of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MirrorParts {
    /// Every entry in file order, with the transcript in it: what `/tree` and the panel's usage
    /// window read.
    pub tree: bool,
    /// Every message on the branch, root to leaf, compaction ignored.
    pub branch: bool,
    /// The user messages a fork can start from.
    pub fork: bool,
}

impl Default for MirrorParts {
    fn default() -> Self {
        Self {
            tree: true,
            branch: true,
            fork: true,
        }
    }
}

impl MirrorParts {
    /// The base view: the messages and the small pieces, and no second copy of the transcript.
    pub const BASE: Self = Self {
        tree: false,
        branch: false,
        fork: false,
    };
}

/// Wire words: `steer`, `followUp`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamingBehavior {
    Steer,
    FollowUp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<serde_json::Value>,
    #[serde(rename = "type")]
    pub response_type: ResponseType,
    pub command: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The `type` every response carries. A unit enum rather than a `&'static str`, so the daemon can
/// deserialize a response off the wire (`ServerMsg::Rpc` carries one) without allocating.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseType {
    Response,
}

impl RpcResponse {
    /// `success: true`, `type: "response"`; `data` is omitted when `None`.
    pub fn ok(
        id: Option<serde_json::Value>,
        command: impl Into<String>,
        data: Option<serde_json::Value>,
    ) -> Self {
        Self {
            id,
            response_type: ResponseType::Response,
            command: command.into(),
            success: true,
            data,
            error: None,
        }
    }

    /// `success: false`, `type: "response"`, the message in `error`.
    pub fn failed(
        id: Option<serde_json::Value>,
        command: impl Into<String>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            id,
            response_type: ResponseType::Response,
            command: command.into(),
            success: false,
            data: None,
            error: Some(error.into()),
        }
    }
}

/// The `data` of `get_state`: pi's `RpcSessionState`, in pi's key order.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcSessionState {
    pub model: RpcModel,
    pub thinking_level: String,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub steering_mode: &'static str,
    pub follow_up_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub auto_compaction_enabled: bool,
    pub message_count: usize,
    pub pending_message_count: usize,
}

/// pi's `Model` as `get_state` reports it. Frank's model row has the same fields under the same
/// names, except that pi's `Model` also carries `api`, `baseUrl`, `input`, `cost` and `headers`,
/// which this reply leaves out.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcModel {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// The `data` of `compact`: pi's `CompactionResult`, without `details`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcCompaction {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub estimated_tokens_after: u64,
}

/// The `data` of `handoff`: where the note was written, its token count, and the session's token
/// count before the compaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcHandoff {
    pub note_path: String,
    pub note_tokens: u64,
    pub tokens_before: u64,
}
