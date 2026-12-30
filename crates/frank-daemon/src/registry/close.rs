//! Ending a session for good. The close refuses a session that a client, a turn or an unsettled
//! child still holds, so nothing is lost by it.

use super::Registry;

impl Registry {
    /// End the named session for good. A session with an attached client is refused and left as it
    /// is. A session with a running or queued turn, or with children not yet settled (its chat's
    /// children, and the running lanes it owns, its `task` children included), is refused and
    /// left as it is; handing those children to the root chat is not implemented. Otherwise the
    /// session leaves the table, so no later command reloads it, and its session file stays on disk.
    pub fn close(&self, session: &str) -> anyhow::Result<()> {
        let entry = self.addressed(Some(session), None)?;
        let attached = entry.attached();
        if attached > 0 {
            anyhow::bail!(
                "session {session} has {attached} attached client(s); detach them, then close it"
            );
        }
        if entry.running() || entry.queued() {
            anyhow::bail!(
                "session {session} has a turn running or queued; cancel it, then close it"
            );
        }
        let children = entry
            .chat()
            .map_or(0, |chat| chat.running_children() + chat.pending_completions())
            + self.lanes.orch().running_owned_by(entry.id());
        if children > 0 {
            anyhow::bail!(
                "session {session} has {children} unsettled children; wait for them to settle before closing it (handing them to the root chat is not implemented)"
            );
        }
        if entry.chat_out() {
            anyhow::bail!("session {session} is in use by a command; try again");
        }
        let file = entry.descriptor().session_file.clone();
        entry.unload();
        match file {
            Some(path) => self.forget_unloaded_at_file(&path),
            None => {
                self.unpark(&entry);
                self.descriptors.remove(entry.id())?;
            }
        }
        Ok(())
    }
}
