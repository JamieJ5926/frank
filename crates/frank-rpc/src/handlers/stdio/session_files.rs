use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::session_files::SessionFiles;
use crate::port::RpcChat;

/// The sessions the `/resume` picker lists, for this project or all of them.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    SessionFiles { all_projects }: SessionFiles,
) -> Result<Option<Value>> {
    Ok(Some(
        json!({"sessions": chat.sessions(all_projects).await?}),
    ))
}

/// The same list for a busy chat.
pub(crate) async fn busy(
    chat: &impl RpcChat,
    SessionFiles { all_projects }: SessionFiles,
) -> Result<Option<Value>> {
    Ok(Some(
        json!({"sessions": chat.sessions(all_projects).await?}),
    ))
}
