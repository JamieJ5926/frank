//! The handover entry point on the registry. The work itself is in `shutdown`.

use super::{Handed, Registry};

impl Registry {
    /// Refuse new turns and lanes and leave the running lanes to the next daemon, which continues
    /// each from its transcript. Returns what the exit cut short.
    pub fn hand_over(&self) -> Handed {
        super::shutdown::hand_over(self)
    }
}
