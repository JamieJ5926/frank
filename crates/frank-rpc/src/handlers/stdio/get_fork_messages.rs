use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::get_fork_messages::GetForkMessages;
use crate::port::RpcChat;
use crate::session::fork_rows;
use crate::window::page;

/// The user messages a fork can start from, the newest that fit the budget.
pub(crate) fn idle(
    chat: &impl RpcChat,
    GetForkMessages { paging }: GetForkMessages,
) -> Result<Option<Value>> {
    let rows = fork_rows(chat)?;
    let (window, messages) = page(
        &rows,
        paging.before_index,
        paging.max_bytes,
        chat.mirror_max_bytes(),
    );
    Ok(Some(json!({"messages": messages, "window": window})))
}
