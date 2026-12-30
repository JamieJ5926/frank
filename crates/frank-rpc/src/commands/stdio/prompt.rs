use crate::protocol::*;
use frank_types::hook::PromptSource;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompt {
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<frank_types::ImageContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming_behavior: Option<StreamingBehavior>,
    /// Frank's extension to pi's command: the id the client minted for this submission, which
    /// the daemon echoes on `submitted` for the user message it landed as. pi sends none, and
    /// a client that keeps no optimistic row leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Frank's extension: where the prompt came from, for the `UserPromptSubmit` hooks. Absent
    /// means a typed prompt, so an older client's prompt reads as `interactive`.
    #[serde(default, skip_serializing_if = "is_interactive")]
    pub source: PromptSource,
}

fn is_interactive(source: &PromptSource) -> bool {
    *source == PromptSource::Interactive
}
