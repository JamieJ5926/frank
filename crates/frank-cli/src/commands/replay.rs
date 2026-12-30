// Source: cd5a1377ec8:crates/frank-cli/src/commands/replay.rs
use std::process::ExitCode;
use std::sync::Arc;

use frank_headless::daemon_port::DaemonPort;

use crate::daemon_port::CliDaemon;
use crate::exit::exit_code;
use crate::replay_args::ReplayArgs;

pub(crate) async fn run(rep: &ReplayArgs, trust_override: Option<bool>) -> ExitCode {
    let daemon: Arc<dyn DaemonPort> = Arc::new(CliDaemon);
    match frank_headless::replay::replay(
        &rep.session,
        rep.at,
        rep.model.as_deref(),
        rep.n,
        rep.prompt.as_deref(),
        trust_override,
        &daemon,
    )
    .await
    {
        Ok(code) => code,
        Err(error) => exit_code(Err::<(), _>(error)),
    }
}
