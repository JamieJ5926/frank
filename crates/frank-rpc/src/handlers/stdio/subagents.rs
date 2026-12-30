use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::subagents::Subagents;
use crate::port::RpcChat;

/// Refused on an idle chat: subagents rebuild the chat's tools and prompt, so they run through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} rebuilds the chat's tools and prompt, so it runs through idle_mut")
}

/// Turns subagents on or off while a turn runs: the change applies before the next message. A change replies
/// with the state the chat holds once staged (false while `task.maxRecursionDepth` is 0) and `applied: false`;
/// a read replies with the same state.
pub(crate) fn busy(chat: &impl RpcChat, Subagents { on }: Subagents) -> Result<Option<Value>> {
    match on {
        Some(on) => {
            chat.set_subagents_running(on)?;
            Ok(Some(json!({"subagents": chat.subagents_on(), "applied": false})))
        }
        None => Ok(Some(json!({"subagents": chat.subagents_on()}))),
    }
}

/// Turns subagents on or off when `on` is given, and reports whether they are on.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    Subagents { on }: Subagents,
) -> Result<Option<Value>> {
    if let Some(on) = on {
        chat.set_subagents(on).await?;
    }
    Ok(Some(json!({"subagents": chat.subagents_on()})))
}
