use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::cycle_model::CycleModel;
use crate::port::{CycleDirection, ModelCycle, RpcChat};

/// Moves to the next scoped model and reports whether it switched.
pub(crate) async fn idle(chat: &mut impl RpcChat, _: CycleModel) -> Result<Option<Value>> {
    match chat.cycle_model(CycleDirection::Forward).await? {
        ModelCycle::Switched { warning } => Ok(Some(json!({"switched": true, "warning": warning}))),
        ModelCycle::OneScoped => bail!("only one model is in scope, so nothing changed"),
        ModelCycle::OneAvailable => bail!("only one model is available, so nothing changed"),
    }
}
