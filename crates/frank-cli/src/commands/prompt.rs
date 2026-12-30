use std::process::ExitCode;

use super::{exit_code, guarded_write};
use crate::args::PromptCmd;
use frank_runtime::overrides::RunOverrides;

/// The `frank prompt` arguments as the command line gave them.
pub(crate) struct Request<'a> {
    pub brief: &'a Option<String>,
    pub goal: &'a Option<String>,
    pub named: &'a frank_commands::config_show::NamedBrief<'a>,
    pub delegable: &'a Option<String>,
    pub agent: &'a Option<String>,
    pub cmd: &'a Option<PromptCmd>,
}

pub(crate) async fn run(
    request: Request<'_>,
    trust_override: Option<bool>,
    overrides: &RunOverrides,
) -> ExitCode {
    let Request {
        brief,
        goal,
        named,
        delegable,
        agent,
        cmd,
    } = request;
    match (brief, cmd, agent) {
        (Some(_), Some(_), _) | (_, Some(_), Some(_)) => {
            eprintln!("frank prompt: `--brief` and `--agent` cannot be given with `dump` or `promote`; give one of them");
            ExitCode::from(2)
        }
        (Some(role), _, _) => exit_code(
            frank_commands::config_show::prompt_brief(
                trust_override,
                role,
                goal.as_deref(),
                named,
                delegable.as_deref(),
                overrides,
            )
            .await,
        ),
        (None, Some(PromptCmd::Promote { name }), _) => guarded_write(|| {
            exit_code(frank_commands::config_show::prompt_promote(
                name.as_str(),
                trust_override,
            ))
        }),
        (None, Some(PromptCmd::Dump), _) | (None, None, Some(_)) => exit_code(
            frank_commands::config_show::prompt_dump(trust_override, agent.as_deref(), overrides)
                .await,
        ),
        (None, None, None) => {
            eprintln!(
                "frank prompt: give `dump`, `promote <profile>`, `--agent <role>` or `--brief <role>`"
            );
            ExitCode::from(2)
        }
    }
}
