//! Why a `[machines.<name>]` row could not be built, added or removed.

use std::fmt;

use super::Machine;

/// Why a machine could not be built, added or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineError {
    /// A field is out of range. `field` is the settings key under `machines.<name>`.
    Invalid {
        name: String,
        field: &'static str,
        reason: String,
    },
    /// `add` found a different machine under the same name.
    Duplicate { existing: Box<Machine> },
    /// `rm` found no machine of that name.
    Unknown { name: String },
}

impl fmt::Display for MachineError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid {
                name,
                field,
                reason,
            } => {
                write!(out, "machines.{name}.{field}: {reason}")
            }
            Self::Duplicate { existing } => write!(
                out,
                "machine `{}` already exists (ssh {}, socket {}, slots {}); remove it first to change it",
                existing.name,
                existing.ssh,
                existing.socket.display(),
                existing.slots
            ),
            Self::Unknown { name } => write!(out, "no machine named `{name}`"),
        }
    }
}

impl std::error::Error for MachineError {}
