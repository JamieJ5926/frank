// Source: cd5a1377ec8:crates/frank-cli/src/commands/msg.rs
use std::process::ExitCode;

pub(crate) async fn run(
    to: &str,
    text: &str,
    json: bool,
    urgent: bool,
    trust_override: Option<bool>,
) -> ExitCode {
    frank_lane_commands::lane_cmd::msg(trust_override, to, text, json, urgent).await
}

pub(crate) async fn mail(
    session: &str,
    peek: bool,
    follow: bool,
    interval: u64,
    json: bool,
    trust_override: Option<bool>,
) -> ExitCode {
    frank_lane_commands::lane_cmd::mail(trust_override, session, peek, follow, interval, json).await
}
