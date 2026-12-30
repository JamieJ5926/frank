use anyhow::{Result, bail};
use serde_json::Value;

use crate::commands::stdio::set_profile::SetProfile;
use crate::port::RpcChat;
use crate::session::print_warnings;

/// Refused on an idle chat: switching profile needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// Stages the named profile while a turn runs: it applies before the next message. The reply is the chat's
/// `{profile, applied: false, warnings}`, naming the resolved profile and carrying the resolver's diagnostics.
pub(crate) fn busy(
    chat: &impl RpcChat,
    SetProfile { name, save }: SetProfile,
) -> Result<Option<Value>> {
    let reply = chat.set_profile_running(&name, save)?;
    print_warnings(chat);
    Ok(Some(reply))
}

/// Switches to the named profile, optionally saving it, and reports the result.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    SetProfile { name, save }: SetProfile,
) -> Result<Option<Value>> {
    let switched = chat.set_profile(&name, save).await?;
    print_warnings(chat);
    Ok(Some(switched))
}
