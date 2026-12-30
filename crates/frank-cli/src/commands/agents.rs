// Source: cd5a1377ec8:crates/frank-cli/src/commands/agents.rs
use std::process::ExitCode;

pub(crate) async fn run(json: bool, trust_override: Option<bool>) -> ExitCode {
    frank_lane_commands::lane_cmd::agents(trust_override, json).await
}
