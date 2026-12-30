use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::get_commands::GetCommands;
use crate::port::RpcChat;

/// The commands the chat runs from a prompt, in pi's order: extension commands, prompt templates,
/// then skills named `skill:<name>`. Extensions carry no source path in the chat, so their rows
/// have no `sourceInfo`.
pub(crate) fn idle(
    chat: &impl RpcChat,
    GetCommands { builtin }: GetCommands,
) -> Result<Option<Value>> {
    Ok(Some(json!({"commands": chat.command_rows(&builtin)})))
}
