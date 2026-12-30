use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::branch_at::BranchAt;
use crate::port::RpcChat;
use crate::session::print_warnings;

/// Forks the chat at `seq` and reports the new branch.
pub(crate) fn idle(chat: &impl RpcChat, BranchAt { seq }: BranchAt) -> Result<Option<Value>> {
    let fork = chat.fork_at(seq)?;
    print_warnings(chat);
    Ok(Some(fork))
}
