use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::preview_session_file::PreviewSessionFile;
use crate::port::RpcChat;

/// The `/resume` picker's preview reply: the session's last messages and the hit for the query.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    PreviewSessionFile { path, query }: PreviewSessionFile,
) -> Result<Option<Value>> {
    Ok(Some(
        chat.preview_session_file(Path::new(&path), query.as_deref())
            .await?,
    ))
}
