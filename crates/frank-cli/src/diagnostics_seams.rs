//! The CLI's implementations of the seams `frank-diagnostics` leaves open. Each is a unit struct
//! because the trait and the wrapped type are both foreign to `frank-cli` (orphan rule).

use std::path::Path;

use anyhow::Result;
use frank_diagnostics::seams::{ReplyFailure, UpdateTarget};
use frank_types::AssistantMessage;

/// The update the doctor and status reports read.
pub(crate) struct CliUpdate(frank_update::update::Update);

impl UpdateTarget for CliUpdate {
    fn resolve(settings: &frank_settings::Settings, agent_dir: &Path) -> Result<Self> {
        frank_update::update::resolve(settings, agent_dir).map(Self)
    }

    fn repo(&self) -> &Path {
        &self.0.repo
    }

    fn worktree(&self) -> &Path {
        &self.0.worktree
    }

    fn bin_dir(&self) -> &Path {
        &self.0.bin_dir
    }

    fn install_script(&self) -> &str {
        &self.0.install_script
    }

    fn build_inputs_changed(&self, from: &str, to: &str) -> Result<bool> {
        frank_update::update::build_inputs_changed(&self.0, from, to)
    }
}

/// The failure text of an assistant reply, as print mode shows it.
pub(crate) struct CliReply;

impl ReplyFailure for CliReply {
    fn failure_text(reply: &AssistantMessage) -> Option<String> {
        frank_headless::run::failure_text(reply)
    }
}
