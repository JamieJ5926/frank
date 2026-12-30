use anyhow::Result;
use serde_json::{Value, json, to_value};

use crate::commands::stdio::get_entries::GetEntries;
use crate::port::RpcChat;
use crate::session::entry_id;
use crate::window::{page, sizes};

/// The session entries after `since`, or all of them when it is absent, windowed like the tree.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    GetEntries { since, paging }: GetEntries,
) -> Result<Option<Value>> {
    let entries = chat.tree().await?;
    let entries_len = entries.len();
    let skip = since
        .as_deref()
        .and_then(|id| entries.iter().position(|entry| entry_id(entry) == Some(id)))
        .map_or(0, |index| index + 1);
    let skipped_bytes: u64 = sizes(&entries[..skip])
        .iter()
        .map(|&size| size as u64)
        .sum();
    let (mut window, entries) = page(
        &entries[skip..],
        paging
            .before_index
            .map(|before| before.saturating_sub(skip)),
        paging.max_bytes,
        chat.mirror_max_bytes(),
    );
    window.first_index += skip;
    window.total = entries_len;
    window.older_bytes += skipped_bytes;
    Ok(Some(
        json!({"entries": to_value(entries)?, "window": window}),
    ))
}
