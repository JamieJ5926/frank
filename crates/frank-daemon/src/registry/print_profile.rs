//! An interactive client that opens or attaches to a session the daemon holds under `printProfile`
//! moves it to `activeProfile`. The print run that opened the session pinned that profile for its own
//! run only, so the switch is staged here and lands at the chat's next command or turn, where the
//! change is recorded on the session.

use std::path::Path;
use std::rc::Rc;

use frank_runtime::runtime::setup::Setup;

use super::{Registry, SessionEntry};

/// Stages the switch from `printProfile` to `activeProfile` when the held chat still runs the print
/// profile. A session on any other profile, or with no chat held, is left as it is.
pub(super) fn leave_print_profile(
    entry: &SessionEntry,
    cwd: &Path,
    trust: Option<bool>,
) -> anyhow::Result<()> {
    let Some(chat) = entry.chat() else {
        return Ok(());
    };
    let setup = Setup::load_quiet_in(cwd.to_path_buf(), trust)?;
    if chat.profile_override().as_deref() != Some(setup.loaded.settings.print_profile.as_str()) {
        return Ok(());
    }
    chat.stage_active_profile_running(&setup.loaded.settings.active_profile)?;
    Ok(())
}

impl Registry {
    /// Adopts the session an attach names. An interactive attach leaves `printProfile` as an
    /// interactive open does; a print run's attach keeps the recorded profile.
    ///
    /// Answers no chat: the attach reads the transcript off the loop, and a caller holding the chat
    /// across that would make every command that needs it idle refuse as busy.
    ///
    /// A non-interactive attach leaves a chat a command holds alone: it answers from the hold, or
    /// waits for it. An interactive one is refused busy by `adopt`.
    pub async fn adopt_attached(
        &self,
        entry: &Rc<SessionEntry>,
        interactive: bool,
        print: bool,
    ) -> anyhow::Result<()> {
        // An idle compaction gives the chat up for an attach, as it does for a message or command,
        // so the attach is answered instead of waiting on or refusing the held chat. Its end
        // delivers any steers held during it, since an attach carries no message of its own.
        entry.yield_idle_compaction_for_open().await;
        if entry.chat_out() && !interactive {
            return Ok(());
        }
        self.adopt(entry, None, None, None, None, print, &[]).await?;
        if interactive {
            let cwd = entry.descriptor().cwd.clone();
            leave_print_profile(entry, &cwd, None)?;
        }
        Ok(())
    }
}
