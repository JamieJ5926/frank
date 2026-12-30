//! `frank approvals list` and `frank approvals resolve`: read and decide the approval tickets in the
//! durable journal under `approvals.dir`. The donor is old Frank's approval ticket store, which
//! the gate and the chat share.

use std::process::ExitCode;

use anyhow::Result;
use frank_agent::approvals::{TicketSource, TicketStatus, TicketStore};
use frank_runtime::runtime::setup::Setup;
use frank_settings::safety::ApprovalsSettings;

/// Prints every ticket in id order, one line each, or one JSON array with `json`. An empty store
/// prints `no approval tickets`.
pub fn list(trust_override: Option<bool>, json: bool) -> Result<ExitCode> {
    let store = open_store(trust_override)?;
    let tickets = store.list();
    if json {
        println!("{}", serde_json::to_string(&tickets)?);
    } else if tickets.is_empty() {
        println!("no approval tickets");
    } else {
        for ticket in &tickets {
            println!(
                "{} {} {} {}",
                ticket.id,
                status_text(ticket.status),
                ticket.tool_name,
                ticket.args
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Approves or denies the ticket `id`, then prints the status it now holds. An id the store does
/// not know exits 2 with an error on stderr.
pub fn resolve(id: &str, approve: bool, trust_override: Option<bool>) -> Result<ExitCode> {
    let mut store = open_store(trust_override)?;
    if !store.list().iter().any(|ticket| ticket.id == id) {
        eprintln!("error: unknown approval ticket {id}");
        return Ok(ExitCode::from(2));
    }
    let ticket = store
        .resolve_with_source(id, approve, TicketSource::User, None, None)
        .map_err(anyhow::Error::msg)?;
    println!("{}", status_text(ticket.status));
    Ok(ExitCode::SUCCESS)
}

/// Opens the store at `approvals.dir`, resolved against the working directory.
fn open_store(trust_override: Option<bool>) -> Result<TicketStore> {
    let setup = Setup::load(trust_override)?;
    let dir = setup
        .cwd
        .join(&setup.loaded.settings.get::<ApprovalsSettings>().dir);
    TicketStore::open(&dir).map_err(anyhow::Error::msg)
}

fn status_text(status: TicketStatus) -> &'static str {
    match status {
        TicketStatus::Pending => "pending",
        TicketStatus::Approved => "approved",
        TicketStatus::Denied => "denied",
        TicketStatus::Released => "released",
    }
}
