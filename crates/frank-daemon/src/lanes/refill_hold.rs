//! The refill pool's hold on a unit whose READY head the lander refused: the hold is written
//! at the refused settle, stands while the unit is `blocked`, and is released when the unit leaves it.

use std::path::Path;

use frank_orch::pool::{self, Close};

/// Hold the unit whose READY head the lander refused, so the pool does not offer it again: the
/// refusal closes the unit `blocked` (`pool::finish`), and the hold stands while it stays blocked. A
/// refusal that names a conflict or a STALE master is not held: its owner merges, re-gates and lands
/// the same unit again. The hold is written after the close in the same blocking store job, under the
/// store gate (`STORE_GATE` in `refill.rs`), so a tick never sees the unit blocked without its hold.
pub(super) fn hold_refused(root: &Path, id: &str, close: &Close) {
    let Close::Refused(reason) = close else {
        return;
    };
    if rerun_refusal(reason) {
        return;
    }
    if let Err(error) = pool::hold(root, id) {
        eprintln!("frank-daemon: refill: holding unit {id} after its refused head: {error}");
    }
}

/// Whether a refusal's reason names a re-run the owner makes, not a head to hold: a conflict or a
/// STALE master. The reason is the lander's line, so its first word decides it (the lander prints
/// `STALE <branch>:` and `CONFLICT <lane>:`, and `conflict:` lowercase from an older lander).
fn rerun_refusal(reason: &str) -> bool {
    let reason = reason.trim_start();
    let first = reason.split_whitespace().next().unwrap_or_default();
    first == "STALE" || first == "CONFLICT" || reason.starts_with("conflict:") || reason.starts_with("landing: retrying as BATCH")
}

/// Release each hold whose unit no longer reads `blocked`: its head was dropped, re-offered, landed
/// or abandoned by hand. Returns the holds still in force.
pub(super) fn release_stale_holds(
    root: &Path,
    units: &[pool::Unit],
) -> Result<Vec<String>, String> {
    let mut kept = Vec::new();
    for id in pool::held(root)? {
        let open = units
            .iter()
            .any(|unit| unit.id == id && unit.state == pool::BLOCKED);
        if open {
            kept.push(id);
        } else {
            match pool::release_hold(root, &id) {
                Ok(()) => eprintln!(
                    "frank-daemon: refill: unit {id} is no longer held: its head was dropped or settled"
                ),
                Err(error) => {
                    eprintln!("frank-daemon: refill: releasing the hold on unit {id}: {error}");
                    kept.push(id);
                }
            }
        }
    }
    Ok(kept)
}

