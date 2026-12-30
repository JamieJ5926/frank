use std::path::Path;
use std::process::ExitCode;

use frank_commands::table::CliTable;

use super::exit_code;
use crate::args::UsageQuery;

pub(crate) async fn run(
    query: &UsageQuery,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> ExitCode {
    if query.sessions {
        return frank_lane_commands::lane_cmd::sessions(trust_override, query.json).await;
    }
    match &query.plan {
        Some(plan) => match frank_diagnostics::usage::plans::run(&plan.change(), trust_override) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(error) => exit_code(Err::<(), _>(error)),
        },
        None => exit_code(frank_diagnostics::usage::run::<CliTable>(
            &query.request(),
            session_dir,
            trust_override,
        )),
    }
}
