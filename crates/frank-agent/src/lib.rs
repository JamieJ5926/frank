//! L2 agent runtime: the agent loop (model turns, tool dispatch, steering, follow-up, cancel)
//! and the types it runs on. Tools, the stream function and the prompt arrive as arguments.

pub mod accounting;
pub mod agent;
pub mod agent_loop;
pub mod approvals;
pub mod hooks;
pub mod large_output;
pub mod offered_definitions;
pub mod open_files;
pub mod pending_approval;
pub(crate) mod repeat_chain;
pub(crate) mod reply_quotes;
pub(crate) mod rule_scan;
pub(crate) mod run_guard;
pub mod safety_gate;
pub mod secrets;
pub mod stream;
