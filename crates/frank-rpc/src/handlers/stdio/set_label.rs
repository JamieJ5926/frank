use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::set_label::SetLabel;
use crate::port::RpcChat;

/// Refused on an idle chat: label entries are written through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} writes the session's label entries, so it runs through idle_mut")
}

/// Sets or clears the label on `entry_id` and reports the label now stored.
pub(crate) fn idle_mut(
    chat: &mut impl RpcChat,
    SetLabel { entry_id, label }: SetLabel,
) -> Result<Option<Value>> {
    let label = chat.set_label(&entry_id, label.as_deref())?;
    Ok(Some(json!({"label": label})))
}
