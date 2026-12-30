//! Which stdio `RpcCommand`s steer a running turn, and which change the chat's queued messages
//! for the other attached clients.

use frank_rpc::commands;
use frank_rpc::commands::entries::RpcCommand;
use frank_rpc::protocol::StreamingBehavior;

/// The text a command queues onto the running turn, with the id its client sent, for the two
/// commands that steer: `steer` itself and a `prompt` that carries a steer stream behaviour. Every
/// other command answers `None`.
pub(crate) fn steering_submission(command: &RpcCommand) -> Option<(Option<String>, String)> {
    match command {
        RpcCommand::Steer(commands::stdio::steer::Steer {
            message, client_id, ..
        }) => Some((client_id.clone(), message.clone())),
        RpcCommand::Prompt(commands::stdio::prompt::Prompt {
            message,
            streaming_behavior: Some(StreamingBehavior::Steer),
            client_id,
            ..
        }) => Some((client_id.clone(), message.clone())),
        _ => None,
    }
}

/// Whether a command that reaches a running turn adds to, empties or reorders the chat's queued
/// messages, so the other attached clients draw the same queue.
pub(crate) fn changes_queue(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::Steer(_)
            | RpcCommand::FollowUp(_)
            | RpcCommand::ClearQueue(_)
            | RpcCommand::PromoteFollowUp(_)
            | RpcCommand::Prompt(_)
    )
}
