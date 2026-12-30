use anyhow::Result;
use serde_json::{Value, json, to_value};

use crate::commands::stdio::branch_messages::BranchMessages;
use crate::port::RpcChat;
use crate::window::message_page;

/// The messages on the current branch, the newest that fit the budget.
pub(crate) fn idle(
    chat: &impl RpcChat,
    BranchMessages { paging }: BranchMessages,
) -> Result<Option<Value>> {
    let branch = chat.branch_messages()?;
    let (window, messages) = message_page(chat, &branch, paging)?;
    Ok(Some(
        json!({"messages": to_value(messages)?, "window": window}),
    ))
}
