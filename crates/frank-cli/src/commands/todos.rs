// Source: none (new code)
//! `frank todos`: the todo items the daemon's panel document carries, one row per item. `frank todos
//! clear` empties the shared root list that a standing chat takes when it opens.

use std::io;
use std::process::ExitCode;

use anyhow::Result;
use frank_daemon_control::daemon_out;
use frank_lane_commands::lane_cmd;
use frank_rpc::protocol::ServerMsg;
use frank_session::session::todo::{Cleared, TodoStore, root_path};
use frank_tui::table::{self, Align};
use frank_types::now_ms;
use serde::Serialize;

use crate::exit::exit_code;

const DAY_MS: u64 = 86_400_000;

/// One todo item with the phase it sits in.
#[derive(Serialize)]
struct TodoRow {
    phase: String,
    status: String,
    text: String,
    blocker: Option<String>,
}

pub(crate) async fn run(json: bool, trust_override: Option<bool>) -> ExitCode {
    let (mut client, _) = match lane_cmd::connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Err(error) = client.subscribe().await {
        eprintln!("frank: {error}");
        return ExitCode::FAILURE;
    }
    // The daemon sends the document after the subscribe reply; any other message is skipped.
    let state = loop {
        match client.next_msg().await {
            Ok(Some(ServerMsg::Feed { state })) => break state,
            Ok(Some(_)) => {}
            Ok(None) => {
                eprintln!("frank: the daemon closed the feed connection");
                return ExitCode::FAILURE;
            }
            Err(error) => {
                eprintln!("frank: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    let mut rows = Vec::new();
    for phase in state.todos.as_deref().unwrap_or_default() {
        for item in &phase.items {
            let Ok(serde_json::Value::String(status)) = serde_json::to_value(item.status) else {
                eprintln!("frank: a todo status did not encode as a word");
                return ExitCode::FAILURE;
            };
            rows.push(TodoRow {
                phase: phase.phase.clone(),
                status,
                text: item.text.clone(),
                blocker: item.blocker.clone(),
            });
        }
    }
    let written = if json {
        match serde_json::to_string(&rows) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode todos: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print_todos(&rows)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

/// Removes items from the shared root list: all, those of one phase, or those added more than
/// `older_than` days ago. It edits the file under its lock and needs no daemon.
pub(crate) fn clear(phase: Option<&str>, older_than: Option<u64>) -> ExitCode {
    let added_before = older_than.map(|days| now_ms().saturating_sub(days.saturating_mul(DAY_MS)));
    let cleared = match clear_root(phase, added_before) {
        Ok(cleared) => cleared,
        Err(error) => return exit_code(Err(format!("{error:#}"))),
    };
    daemon_out::code(print_cleared(&cleared), ExitCode::SUCCESS)
}

fn clear_root(phase: Option<&str>, added_before: Option<u64>) -> Result<Cleared> {
    let app = frank_config::app::load(|_| Ok(()))?;
    let file = root_path(&frank_config::app::process_agent_dir(&app)?);
    TodoStore::clear_file(&file, phase, added_before)
}

fn print_cleared(cleared: &Cleared) -> io::Result<()> {
    match &cleared.backup {
        Some(backup) => {
            daemon_out::line(format!("cleared {} todos", cleared.count))?;
            daemon_out::line(format!("backup: {}", backup.display()))?;
            daemon_out::line("a standing chat that is open keeps its own copy until its next todo init or rm")?;
        }
        None => daemon_out::line("nothing to clear")?,
    }
    if cleared.undated > 0 {
        daemon_out::line(format!(
            "kept {} todos with no recorded time: --older-than cannot judge them",
            cleared.undated
        ))?;
    }
    Ok(())
}

fn print_todos(rows: &[TodoRow]) -> io::Result<()> {
    if rows.is_empty() {
        return daemon_out::line("no todos");
    }
    let mut cells = vec![["phase", "status", "text", "blocker"].map(String::from).to_vec()];
    for row in rows {
        let blocker = row
            .blocker
            .as_deref()
            .filter(|text| !text.is_empty())
            .unwrap_or("-");
        cells.push(vec![
            row.phase.clone(),
            row.status.clone(),
            row.text.clone(),
            blocker.to_owned(),
        ]);
    }
    for line in table::lines(&cells, &[Align::Left; 4]) {
        daemon_out::line(line)?;
    }
    Ok(())
}
