use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::rename_session_file::RenameSessionFile;
use crate::port::RpcChat;

/// Renames the session at the path and reports the name it now carries.
pub(crate) fn idle(
    chat: &impl RpcChat,
    RenameSessionFile { path, name }: RenameSessionFile,
) -> Result<Option<Value>> {
    let name = chat.rename_session_file(Path::new(&path), &name)?;
    Ok(Some(json!({"name": name})))
}
