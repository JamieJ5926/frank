use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::check_commands::CheckCommands;
use crate::port::RpcChat;

/// The first message that names an unknown `/name`, as the line the daemon's prompt refuses it
/// with, or `null` when every message is known.
pub(crate) fn read_only(
    chat: &impl RpcChat,
    CheckCommands { texts }: CheckCommands,
) -> Result<Option<Value>> {
    let unknown = texts.iter().find_map(|text| chat.unknown_command(text));
    Ok(Some(json!({"unknown": unknown})))
}
