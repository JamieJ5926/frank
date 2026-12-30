use super::super::commands::entries;
use super::super::journal_watch;
use super::super::remote::RemoteChat as Chat;
use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_settings::safety::ApprovalsSettings;
use std::time::Duration;

impl super::Ui<'_> {
    /// Brings the footer and the `/thinking` completions in step with the model and level the chat runs.
    pub(in crate) fn sync_model_view(&mut self, chat: &Chat) {
        let (reasoning, level) = chat.thinking();
        self.state.set_model(
            &chat.provider(),
            &chat.model_id(),
            chat.context_window(),
            reasoning,
            level,
        );
        self.state.set_plan(chat.plan_on());
        self.thinking_levels.set(chat.available_thinking_levels());
        self.publish_panel(chat, true);
    }
    /// Settles a chat whose registry was rebuilt by `/new` or a `/resume` pick, and shows a clash
    /// once, as the chat's start does.
    pub(in crate) fn settle_extensions(&mut self, chat: &Chat) {
        chat.extension_commands(&entries::names());
        for warning in chat.take_warnings() {
            self.state.push_warning(warning);
        }
        self.restore_goal(chat);
    }
    /// Re-reads the approval journal's directory and poll interval after `/reload`, so a changed
    /// `approvals.dir`, `approvals.pollMs` or `approvals.idlePollMs` takes effect without a restart.
    pub(in crate) fn apply_approvals(&mut self, trust: Option<bool>) -> Result<()> {
        let setup = Setup::load(trust)?;
        self.state.approvals_dir = Some(
            setup
                .cwd
                .join(&setup.loaded.settings.get::<ApprovalsSettings>().dir),
        );
        self.approvals_poll = Duration::from_millis(
            setup
                .loaded
                .settings
                .get::<ApprovalsSettings>()
                .poll_ms
                .max(1),
        );
        self.approvals_idle_poll = Duration::from_millis(
            setup
                .loaded
                .settings
                .get::<ApprovalsSettings>()
                .idle_period_ms(),
        );
        self.journal = self
            .state
            .approvals_dir
            .as_deref()
            .and_then(journal_watch::open);
        self.approval_at = Some(tokio::time::Instant::now());
        Ok(())
    }
    /// Rebuilds the popup's command table from the resources the chat carries now, after a reload.
    pub(in crate) fn refresh_commands(&mut self, chat: &Chat) {
        // Taken before the read below can fail, so one mirror reports its error once.
        self.commands_stamp = chat.mirror_stamp();
        let models = match chat.available_models() {
            Ok(models) => models,
            Err(error) => {
                self.state.push_error(format!("{error:#}"));
                return;
            }
        };
        let rows = entries::specs(
            models,
            self.thinking_levels.clone(),
            &chat.extension_commands(&entries::names()),
            &chat.templates(),
            &chat.skills(),
        );
        self.provider.set_commands(rows);
    }
    /// Rebuilds the table when the mirror was refilled since the table was built, as after a
    /// redial that follows a failed first `mirror` call.
    pub(super) fn refresh_commands_on_new_mirror(&mut self, chat: &Chat) {
        if self.commands_stamp != chat.mirror_stamp() {
            self.refresh_commands(chat);
        }
    }
}
