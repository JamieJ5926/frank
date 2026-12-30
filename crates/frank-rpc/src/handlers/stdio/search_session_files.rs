use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::search_session_files::SearchSessionFiles;
use crate::port::RpcChat;

/// The `/resume` picker's search reply: the matching session paths and whether the index answered.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    SearchSessionFiles {
        query,
        all_projects,
    }: SearchSessionFiles,
) -> Result<Option<Value>> {
    Ok(Some(chat.search_session_files(&query, all_projects).await?))
}
