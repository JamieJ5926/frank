use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::get_profile::GetProfile;
use crate::port::RpcChat;

/// The profile report. Busy and idle answer the same.
pub(crate) fn idle(chat: &impl RpcChat, _: GetProfile) -> Result<Option<Value>> {
    Ok(Some(chat.profile_report()?))
}

pub(crate) fn busy(chat: &impl RpcChat, _: GetProfile) -> Result<Option<Value>> {
    Ok(Some(chat.profile_report()?))
}
