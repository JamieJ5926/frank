//! `frank acp-client <PROMPT>`: spawns an external ACP agent over stdio, sends it one prompt and prints the reply
//! through `frank_acp_client`.
use std::path::Path;
use std::process::ExitCode;

use frank_acp_client::{AcpClient, AgentCommand};

use super::exit_code;

pub(crate) fn run(cwd: Option<&Path>, agent_command: &str, prompt: &str) -> ExitCode {
    exit_code(run_once(cwd, agent_command, prompt))
}

fn run_once(cwd: Option<&Path>, agent_command: &str, prompt: &str) -> anyhow::Result<()> {
    let dir = match cwd {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let cwd = std::fs::canonicalize(dir)?;
    let mut words = agent_command.split_whitespace();
    let program = words
        .next()
        .ok_or_else(|| anyhow::anyhow!("--agent-command is empty"))?
        .to_string();
    let cmd = AgentCommand {
        program,
        args: words.map(str::to_string).collect(),
    };
    let mut client = AcpClient::spawn(&cmd, &cwd)?;
    client.initialize()?;
    let session = client.new_session(&cwd)?;
    let outcome = client.prompt(&session, prompt)?;
    println!("{}", outcome.text);
    eprintln!("stop_reason: {}", outcome.stop_reason);
    Ok(())
}
