use anyhow::Result;
use serde_json::{Value, json, to_value};

use crate::commands::stdio::get_tree::GetTree;
use crate::port::RpcChat;
use crate::window::page;

/// The session tree, the newest entries that fit the budget.
pub(crate) async fn idle(chat: &impl RpcChat, GetTree { paging }: GetTree) -> Result<Option<Value>> {
    let entries = chat.tree().await?;
    let (window, entries) = page(
        &entries,
        paging.before_index,
        paging.max_bytes,
        chat.mirror_max_bytes(),
    );
    Ok(Some(
        json!({"entries": to_value(entries)?, "window": window}),
    ))
}
