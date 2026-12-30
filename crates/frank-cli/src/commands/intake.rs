// Source: none (new code)

use std::process::ExitCode;

use anyhow::{Context as _, Result};
use frank_session::session::intake::{accept, scan};

use super::exit_code;
use crate::intake_args::IntakeArgs;

pub(crate) async fn run(args: &IntakeArgs, _trust_override: Option<bool>) -> ExitCode {
    exit_code(execute(args))
}

fn execute(args: &IntakeArgs) -> Result<()> {
    let proposals = scan(&args.dir, &args.from, args.min, args.max_files)?;
    let accepted = match &args.accept {
        None => None,
        Some(text) => {
            let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
            frank_config::app::refuse_lane_live_write(
                frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
                &app,
            )?;
            let ranks = parse_ranks(text)?;
            let agent_dir = frank_config::app::process_agent_dir(&app)?;
            Some((ranks.len(), accept(&agent_dir, &proposals, &ranks)?))
        }
    };
    match &accepted {
        None => println!("intake: {} proposals, applied none", proposals.len()),
        Some((applied, _)) => println!("intake: {} proposals, applied {applied}", proposals.len()),
    }
    for (index, proposal) in proposals.iter().enumerate() {
        println!("{}. {} ({})", index + 1, proposal.kind, proposal.count);
        println!("   {}", proposal.title);
        println!("   evidence:");
        for evidence in &proposal.evidence {
            println!(
                "     - {}:{}: {}",
                evidence.file, evidence.line, evidence.text
            );
        }
    }
    if let Some((_, path)) = accepted {
        println!("applied: {}", path.display());
    }
    Ok(())
}

/// Reads `--accept`'s comma-separated 1-based ranks.
fn parse_ranks(text: &str) -> Result<Vec<u32>> {
    text.split(',')
        .map(|part| {
            part.trim()
                .parse::<u32>()
                .with_context(|| format!("--accept takes 1-based ranks, got {part:?}"))
        })
        .collect()
}
