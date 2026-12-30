use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::cycle_model::CycleModel;
use crate::port::{ModelCycle, RpcChat};

/// Moves to the next or previous scoped model as asked and reports whether it switched.
pub(crate) async fn idle(chat: &mut impl RpcChat, cycle: CycleModel) -> Result<Option<Value>> {
    match chat.cycle_model(cycle.direction).await? {
        ModelCycle::Switched { warning } => Ok(Some(json!({"switched": true, "warning": warning}))),
        ModelCycle::OneScoped => bail!("only one model is in scope, so nothing changed"),
        ModelCycle::OneAvailable => bail!("only one model is available, so nothing changed"),
    }
}
