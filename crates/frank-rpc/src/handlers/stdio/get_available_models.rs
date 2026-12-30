use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::get_available_models::GetAvailableModels;
use crate::port::RpcChat;

/// The models the chat can switch to.
pub(crate) fn idle(chat: &impl RpcChat, _: GetAvailableModels) -> Result<Option<Value>> {
    let models: Vec<Value> = chat
        .available_models()?
        .iter()
        .map(|model| json!({"provider": model.provider, "id": model.id, "name": model.name}))
        .collect();
    Ok(Some(json!({"models": models})))
}
