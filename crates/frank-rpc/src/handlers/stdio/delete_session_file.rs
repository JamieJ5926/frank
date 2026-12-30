use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::delete_session_file::DeleteSessionFile;
use crate::port::RpcChat;

/// Deletes the session file at the path and reports the files removed.
pub(crate) fn idle(
    chat: &impl RpcChat,
    DeleteSessionFile { path }: DeleteSessionFile,
) -> Result<Option<Value>> {
    let removed = chat.delete_session_file(Path::new(&path))?;
    Ok(Some(json!({"removed": removed})))
}
