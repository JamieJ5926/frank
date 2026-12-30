use std::path::Path;
use std::process::ExitCode;

use super::exit_code;
use crate::args::CurationCmd;

pub(crate) fn run(
    cmd: &Option<CurationCmd>,
    path: &Path,
    system: &Option<String>,
    role: &Option<String>,
    subrole: &Option<String>,
    shared: &[String],
    trust_override: Option<bool>,
) -> ExitCode {
    exit_code(match cmd {
        Some(CurationCmd::Find(find)) => frank_commands::curation::find(
            &frank_commands::curation::FindArgs {
                path: find.path.clone(),
                name: find.name.clone(),
                intent: find.intent.clone(),
                class: find
                    .class
                    .map_or_else(|| "code-reuse".to_owned(), |class| class.name().to_owned()),
                reinvent: find.reinvent,
                json: find.json,
            },
            trust_override,
        ),
        None => frank_commands::curation::plan(
            &frank_commands::curation::PlanArgs {
                path: path.to_path_buf(),
                system: system.clone(),
                role: role.clone(),
                subrole: subrole.clone(),
                shared: shared.to_vec(),
            },
            trust_override,
        ),
    })
}
