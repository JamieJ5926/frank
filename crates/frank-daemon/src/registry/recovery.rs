//! Read the daemon directory's descriptors at start into unloaded entries.
//!
//! Recovery reads files, builds no chat and runs no tool or provider call. A descriptor whose
//! session file is gone still becomes an entry, so `Sessions` reports it and a client learns why
//! it cannot be opened rather than seeing the session vanish.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/recovery.rs` at b134a9536. Reshaped: the
//! recovered transcript and todo sidecar are not loaded, because a v2 session's transcript is
//! read by the chat that opens it; `Session::load` at start would cost one parse per session for
//! data nothing reads until the first client touch.

use std::rc::Rc;

use super::{Registry, SessionEntry};

impl Registry {
    /// Fill the table from the descriptor files.
    pub(super) fn recover(&self) -> anyhow::Result<()> {
        for descriptor in self.descriptors.load_all()? {
            let entry = Rc::new(SessionEntry::new(descriptor));
            // The restart lost the chat, so a file missing now was deleted.
            entry.set_written();
            self.park(entry);
        }
        Ok(())
    }
}
