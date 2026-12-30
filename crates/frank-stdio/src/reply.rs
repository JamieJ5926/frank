use frank_types::{AssistantMessage, StopReason};

/// Why a reply did not finish, as the text print mode and the chat both show. `None` for a reply
/// that completed. A cut-off reply, a provider error, a cancel and a missing stop reason all count.
pub fn failure_text(reply: &AssistantMessage) -> Option<String> {
    match reply.stop_reason {
        StopReason::Stop | StopReason::Pause | StopReason::ToolUse | StopReason::Refusal => None,
        StopReason::Length => Some(
            "reply cut off at the output limit (maxTokens); raise maxTokens in models.toml"
                .to_owned(),
        ),
        StopReason::Error => Some(
            reply
                .error_message
                .clone()
                .unwrap_or_else(|| "the model request failed".to_owned()),
        ),
        StopReason::Aborted => Some("request aborted".to_owned()),
        StopReason::Pending => Some("the model reply has no stop reason".to_owned()),
    }
}

/// The line a refused turn shows: its `error_message`, else the generic refusal line.
pub fn refusal_text(reply: &AssistantMessage) -> String {
    reply
        .error_message
        .clone()
        .unwrap_or_else(|| frank_types::refusal_line(&reply.model, ""))
}
