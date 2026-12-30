use std::process::ExitCode;

use frank_commands::table::CliTable;

use super::exit_code;

pub(crate) async fn run(
    json: bool,
    all: bool,
    pretty: bool,
    asks: bool,
    trust_override: Option<bool>,
) -> ExitCode {
    if asks {
        return exit_code(
            frank_diagnostics::status_milestone::run::<CliTable>(
                trust_override,
                json,
                frank_update::update::installed_client_build,
            )
            .await,
        );
    }
    if all {
        // `--all` shows every project's lanes, then the one-view queue.
        let lanes =
            frank_diagnostics::status::run::<CliTable>(trust_override, false, true, pretty).await;
        if lanes.is_err() {
            return exit_code(lanes);
        }
        return exit_code(
            frank_diagnostics::status_all::run::<CliTable>(trust_override, pretty).await,
        );
    }
    exit_code(frank_diagnostics::status::run::<CliTable>(trust_override, json, false, pretty).await)
}
