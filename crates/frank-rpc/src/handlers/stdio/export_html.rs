use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

use crate::commands::stdio::export_html::ExportHtml;
use crate::port::RpcChat;

/// Exports the chat to HTML and reports the path written.
pub(crate) fn idle(
    chat: &impl RpcChat,
    ExportHtml { output_path }: ExportHtml,
) -> Result<Option<Value>> {
    let path = chat.export(output_path.as_deref().map(Path::new))?;
    Ok(Some(json!({"path": path})))
}
