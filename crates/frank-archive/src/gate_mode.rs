//! The gate proof a lane's READY claim carries: its own gate, or a handoff to the parent that
//! owns the gate. The caller decides ownership; this module only names the two modes and the
//! ledger a claim is checked against.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Whether a lane's READY claim must carry its own gate proof, or is a handoff to a parent that
/// owns the gate. `Final` is the landing claim: the lane (or the daemon settling a top-level
/// lane) is the one that gates and lands, so `check_gate_run` decides it. `Handoff` is a child
/// whose parent runs the unit to a gated branch, so the child's READY is accepted without a gate
/// row and the parent's own claim is checked in `Final`. Every other landing check (ancestor,
/// diff, already-landed) applies in both modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMode {
    Final,
    Handoff,
}

impl GateMode {
    /// The mode for a lane whose parent owns its gate (`handoff`), or any other lane.
    pub fn for_handoff(handoff: bool) -> Self {
        if handoff {
            Self::Handoff
        } else {
            Self::Final
        }
    }
}

/// Whether `full` is a merge commit (two parents or more) in `repo`. Only a merge landing may
/// borrow its first parent's gate proof in `check_gate_run`.
pub fn is_merge(repo: &Path, full: &str) -> bool {
    let out = Command::new("git")
        .arg("-C").arg(repo).args(["rev-list", "--parents", "-n", "1", full])
        .stdin(std::process::Stdio::null()).output();
    out.is_ok_and(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).split_whitespace().count() > 2)
}

/// The landing gate a top-level lane's claim is checked against: the gate-step ledger, and the lander
/// script `task.landScript` names. Empty `lander` means no gate.
#[derive(Debug, Clone)]
pub struct GateLedger {
    pub steps: PathBuf,
    pub lander: String,
    pub mode: GateMode,
    /// When true a head with no green record is accepted without its own gate run because the
    /// car that lands it gates the merged head once (`task.carGated`).
    pub car_gated: bool,
}
