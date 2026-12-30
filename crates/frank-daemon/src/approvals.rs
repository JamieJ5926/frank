//! `Op::Approvals`: a chat lists the approval tickets its session waits on, and answers one, in the daemon's own
//! journal. The daemon's gate writes those tickets, so the daemon is their only source.

use std::path::Path;

use frank_agent::approvals::{Ticket, TicketSource, TicketStatus, TicketStore};
use frank_rpc::commands::approvals::{ApprovalRow, ApprovalsCall};

/// Runs `call` against the journal in `dir`, for the session `root` the gate stamps its tickets with. A
/// chat sees the pending tickets of its own session and those with no session, as it does on its own
/// machine. A resolve of another session's ticket is refused as unknown. Returns the pending tickets
/// after the call.
pub fn run(dir: &Path, root: &str, call: &ApprovalsCall) -> Result<Vec<ApprovalRow>, String> {
    let mut store = TicketStore::open(dir)?;
    if let ApprovalsCall::Resolve { ticket, approve } = call {
        let visible = store
            .list()
            .iter()
            .any(|row| row.id == *ticket && visible(row, root));
        if !visible {
            return Err(format!("unknown approval ticket {ticket}"));
        }
        store.resolve_with_source(ticket, *approve, TicketSource::User, None, None)?;
    }
    Ok(store
        .list()
        .into_iter()
        .filter(|row| row.status == TicketStatus::Pending && visible(row, root))
        .map(|row| ApprovalRow {
            id: row.id,
            tool_name: row.tool_name,
            args: row.args,
            reason: row.reason,
            helper_session: row.helper_session,
            cwd: row.cwd,
            requester: row.requester,
        })
        .collect())
}

/// Whether a chat for the session `root` may see `ticket`: its own, or one no session asked for.
fn visible(ticket: &Ticket, root: &str) -> bool {
    match ticket.session.as_deref() {
        None => true,
        Some(session) => session == root,
    }
}
