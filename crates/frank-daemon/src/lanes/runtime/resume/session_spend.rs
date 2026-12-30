//! Raising the rows a restart left running to what their session files say they spent.
//!
//! Source: none (new code)

use super::*;
use frank_session::session::store::millis_from_iso8601;

impl LaneRuntime {
    /// The local `Running` rows, each first raised to the spend its session file records. A daemon
    /// stores a row before it exits but runs the lane until it does, so a reply can reach the file
    /// and not the row. Nothing is persisted here.
    pub(super) fn reconciled_running_rows(&self) -> Vec<Lane> {
        let running = || -> Vec<Lane> {
            self.orch
                .borrow()
                .roster()
                .into_iter()
                .filter(|lane| lane.state == LaneState::Running && lane.remote.is_none())
                .map(std::borrow::Cow::into_owned)
                .collect()
        };
        for row in running() {
            raise_to_session(&mut self.orch.borrow_mut(), &row);
        }
        running()
    }
}

/// Raises each of `row`'s figures to the session's, never lowering one and never adding the two.
fn raise_to_session(orch: &mut Orch, row: &Lane) {
    let Some(path) = row.transcript.as_deref() else {
        return;
    };
    // A revive appends to the session file of the lane it continues, so only the replies since this
    // lane was admitted are its own. A revive row with no admission time cannot tell them apart.
    let since = match row.started_at {
        Some(at) => at,
        None if row.revived_from.is_none() => 0,
        None => return,
    };
    let spent = match session_spend(path, since) {
        Ok(spent) => spent,
        Err(error) => {
            eprintln!(
                "frank-daemon: lane {} keeps its stored spend, its transcript did not read: {error:#}",
                row.id
            );
            return;
        }
    };
    if spent.tokens > 0 || spent.split.is_some() {
        let split = spent.split.map(|split| TokenSplit {
            input: split.input.max(row.input_tokens.unwrap_or(0)),
            output: split.output.max(row.output_tokens.unwrap_or(0)),
            cached: split.cached.max(row.cached_tokens.unwrap_or(0)),
        });
        // A session with no split keeps the row's.
        let split = split.or_else(|| {
            TokenSplit::from_counts(row.input_tokens, row.output_tokens, row.cached_tokens)
        });
        orch.set_totals(&row.id, spent.tokens.max(row.tokens.unwrap_or(0)), split);
    }
    // `None` when no reply was priced, so an unpriced session leaves the row's price alone.
    if let Some(cost) = spent.cost_micros {
        orch.set_cost(&row.id, cost.max(row.cost_micros.unwrap_or(0)));
    }
}

/// What the assistant replies written to `path` from the Unix second `since` on spent, on every
/// branch of the file, counted as a running lane counts them.
fn session_spend(path: &Path, since: u64) -> anyhow::Result<Spend> {
    let manager = SessionManager::open_read_only(path)?;
    let mut accum = Accum::default();
    for entry in manager.entries()? {
        if let SessionEntry::Message(entry) = entry.into_owned()
            && millis_from_iso8601(&entry.timestamp) / 1000 >= since
        {
            accum.observe(&AgentEvent::MessageEnd {
                message: entry.message,
            });
        }
    }
    Ok(accum.unreported())
}
