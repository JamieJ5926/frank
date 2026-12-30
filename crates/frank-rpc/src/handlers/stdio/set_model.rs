use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::set_model::SetModel;
use crate::port::RpcChat;

/// Switches to `provider/model_id` and reports the model now in use, and the warning the switch raised.
/// Idle and during a reply alike: a reply that runs takes the model at its next request.
pub(crate) async fn run(
    chat: &impl RpcChat,
    SetModel { provider, model_id }: SetModel,
) -> Result<Option<Value>> {
    let warning = chat.set_model(&format!("{provider}/{model_id}")).await?;
    Ok(Some(
        json!({"provider": chat.provider(), "id": chat.model_id(), "warning": warning}),
    ))
}
