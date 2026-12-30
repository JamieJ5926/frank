//! The stop hooks the settings switch on: the verify check and the finish check, both off by
//! default, then the turn-end language-server check.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use frank_agent::hooks::{Hooks, StopHooks, StopVerdict, StopView};
use frank_extensions::hooks::merge;
use frank_settings::hooks::HooksSettings;
use frank_tool_trait::types::BoxFuture;
use frank_types::{
    AssistantContent, CustomMessage, Message, StopReason, ToolCall, ToolResultMessage,
    UserMessageContent, now_ms,
};
use regex::RegexSet;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::setup::Setup;

/// The `custom_type` of a verify-check message; the cap counts these in the prompt's cycle.
const VERIFY_CHECK_TYPE: &str = "verify-check";

const VERIFY_CHECK_TEXT: &str = include_str!("../../assets/prompts/verify_check.md");

/// The verify check's stop hook, then the finish check's, then `lsp_notes`'s. The first two are empty
/// unless their setting, `hooks.verifyCheck` or `hooks.finishCheck`, is on; the last one is for an
/// `interactive` run only.
pub(super) fn stop_check_hooks(
    setup: &Setup,
    texts: &crate::prompt::PromptTexts,
    interactive: bool,
) -> Hooks {
    let h = setup.loaded.settings.get::<HooksSettings>();
    merge(
        merge(verify_check_hooks(h), finish_check_hooks(h, texts)),
        super::lsp_notes::hooks(setup, interactive),
    )
}

/// When `hooks.finishCheck` is on, the model gets the `finish_check` text at most
/// `hooks.finishCheckMax` times per prompt.
fn finish_check_hooks(h: &HooksSettings, texts: &crate::prompt::PromptTexts) -> Hooks {
    if !h.finish_check {
        return Hooks::default();
    }
    frank_agent::hooks::finish_check(
        texts.get(crate::prompt::Text::FinishCheck),
        h.finish_check_max,
    )
}

/// An invalid pattern in `hooks.verifyCheckCommands` mounts no verify check.
fn verify_check_hooks(h: &HooksSettings) -> Hooks {
    if !h.verify_check {
        return Hooks::default();
    }
    let commands = match RegexSet::new(&h.verify_check_commands) {
        Ok(commands) => commands,
        Err(error) => {
            let error = error.to_string().replace('\n', " ");
            eprintln!(
                "frank: warning: hooks.verifyCheckCommands has an invalid regex, so the verify check is off: {error}"
            );
            return Hooks::default();
        }
    };
    Hooks {
        stop: Arc::from([Arc::new(VerifyCheck {
            commands,
            skip_extensions: h.verify_check_skip_extensions.clone(),
            max: h.verify_check_max,
        }) as Arc<dyn StopHooks>]),
        ..Hooks::default()
    }
}

/// Sends one message when a code file was edited in this prompt and no check command has passed
/// since the last such edit, at most `max` times per prompt.
struct VerifyCheck {
    commands: RegexSet,
    skip_extensions: Vec<String>,
    max: usize,
}

impl VerifyCheck {
    /// Whether the last code edit in `messages` has no passing check after it.
    fn unchecked(&self, messages: &[Message]) -> bool {
        let mut calls = HashMap::new();
        let mut unchecked = false;
        for message in messages {
            match message {
                Message::Assistant(reply) => {
                    for content in &reply.content {
                        if let AssistantContent::ToolCall(call) = content {
                            calls.insert(call.id.as_str(), call);
                        }
                    }
                }
                Message::ToolResult(result) if !result.is_error => {
                    let Some(call) = calls.get(result.tool_call_id.as_str()) else {
                        continue;
                    };
                    if self.is_code_edit(call) {
                        unchecked = true;
                    } else if self.is_passing_check(call, result) {
                        unchecked = false;
                    }
                }
                _ => {}
            }
        }
        unchecked
    }

    /// An `edit` or `write` of a file whose extension is not skipped. A call with no `path` (the
    /// patch forms of `edit`) counts as code; a `write` to a device or service address does not.
    fn is_code_edit(&self, call: &ToolCall) -> bool {
        let write = call.name == "write";
        if !write && call.name != "edit" {
            return false;
        }
        let Some(path) = call.arguments.get("path").and_then(Value::as_str) else {
            return true;
        };
        if write && path.contains("://") && !path.starts_with("conflict://") {
            return false;
        }
        Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_none_or(|extension| !self.skip_extensions.iter().any(|skip| skip == extension))
    }

    /// A `bash` call that matches a check pattern and exited 0. A background job has no exit code.
    fn is_passing_check(&self, call: &ToolCall, result: &ToolResultMessage) -> bool {
        call.name == "bash"
            && result
                .details
                .as_ref()
                .and_then(|details| details.get("exitCode"))
                .and_then(Value::as_i64)
                == Some(0)
            && call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| self.commands.is_match(command))
    }
}

impl StopHooks for VerifyCheck {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            // Only the normal stop, as the finish check.
            if end.reason != StopReason::Stop {
                return StopVerdict::Stop;
            }
            let messages = &end.messages[end.prompt_start..];
            let sent = messages
                .iter()
                .filter(|message| {
                    matches!(message, Message::Custom(custom) if custom.custom_type == VERIFY_CHECK_TYPE)
                })
                .count();
            if sent >= self.max || !self.unchecked(messages) {
                return StopVerdict::Stop;
            }
            StopVerdict::Continue(vec![Message::Custom(CustomMessage {
                custom_type: VERIFY_CHECK_TYPE.to_owned(),
                content: UserMessageContent::Text(VERIFY_CHECK_TEXT.trim().to_owned()),
                display: true,
                details: Some(serde_json::json!({"origin": "frank-harness", "customType": VERIFY_CHECK_TYPE})),
                timestamp: now_ms(),
            })])
        })
    }
}
