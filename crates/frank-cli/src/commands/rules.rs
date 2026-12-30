// Source: none (new code)
//! `frank rules`: the configured rules, loaded from disk the way a run loads them. The Rules tab's
//! fired counts and last-matched text are not here: the daemon does not publish them.

use std::io;
use std::process::ExitCode;

use frank_daemon_control::daemon_out;
use frank_runtime::runtime::setup::{Setup, load_rules};
use frank_tui::table::{self, Align};
use serde::Serialize;

/// One configured rule, in the four fields the chat's Rules section shows.
#[derive(Serialize)]
struct RuleRow {
    name: String,
    always_apply: bool,
    source: String,
    description: String,
}

pub(crate) fn run(json: bool, trust_override: Option<bool>) -> ExitCode {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let mut warnings = Vec::new();
    let rules = load_rules(&setup.agent_dir, setup.project_config().as_deref(), &mut warnings);
    for warning in &warnings {
        daemon_out::error_line(warning);
    }
    let rows: Vec<RuleRow> = rules
        .iter()
        .map(|rule| RuleRow {
            name: rule.name.clone(),
            always_apply: rule.always_apply,
            source: rule.source.display().to_string(),
            description: rule.description.clone(),
        })
        .collect();
    let written = if json {
        match serde_json::to_string(&rows) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode rules: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print_rules(&rows)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

fn print_rules(rows: &[RuleRow]) -> io::Result<()> {
    if rows.is_empty() {
        return daemon_out::line("no rules");
    }
    let mut cells = vec![["name", "always_apply", "source", "description"].map(String::from).to_vec()];
    for row in rows {
        let description = if row.description.is_empty() {
            "-".to_owned()
        } else {
            row.description.clone()
        };
        cells.push(vec![
            row.name.clone(),
            row.always_apply.to_string(),
            row.source.clone(),
            description,
        ]);
    }
    for line in table::lines(&cells, &[Align::Left; 4]) {
        daemon_out::line(line)?;
    }
    Ok(())
}
