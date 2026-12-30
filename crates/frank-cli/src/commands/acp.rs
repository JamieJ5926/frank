// Source: cd5a1377ec8:crates/frank-cli/src/commands/acp.rs

use std::process::ExitCode;

use frank_runtime::runtime::SessionFlags;
use tokio_util::sync::CancellationToken;

use super::exit_code;

pub(crate) async fn run(
    model: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
) -> ExitCode {
    exit_code(
        frank_stdio::acp::run_acp_mode(
            model,
            trust_override,
            flags,
            &CancellationToken::new(),
            &crate::stdio_seams::CliDaemonDial,
        )
        .await,
    )
}
