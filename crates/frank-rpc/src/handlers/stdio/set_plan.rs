use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::set_plan::SetPlan;
use crate::port::RpcChat;

/// Refused on an idle chat: plan mode rebuilds the chat's tools and prompt, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} rebuilds the chat's tools and prompt, so it runs through idle_mut")
}

/// Turns plan mode on or off while a turn runs; the change applies before the next message. The reply says `applied: false`.
pub(crate) fn busy(chat: &impl RpcChat, SetPlan { on }: SetPlan) -> Result<Option<Value>> {
    chat.set_plan_running(on)?;
    Ok(Some(json!({"applied": false})))
}

/// Turns plan mode on or off. Answers with no data.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    SetPlan { on }: SetPlan,
) -> Result<Option<Value>> {
    chat.set_plan(on).await?;
    Ok(None)
}
