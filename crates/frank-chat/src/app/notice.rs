//! The chat's terminal notifications: one when a long turn ends or a question waits while the user is
//! in another window. The focus, the turn's time and the bytes are `frank_tui::osc`'s; this file
//! gives it the settings, the chat title and the reply.

use std::time::Duration;

use frank_settings::chat::{ChatSettings, Notice};
use frank_tui::osc::NoticeRules;

use crate::commands::copy::last_reply;
use crate::remote::RemoteChat as Chat;

impl super::Ui<'_> {
    /// Hands the `chat.notice*` settings to the status reporter, which sees every turn end and wait.
    pub(super) fn arm_notice(&mut self) {
        let chat = self.settings.get::<ChatSettings>();
        let rules = (chat.notice != Notice::Off).then(|| NoticeRules {
            unknown_focus: chat.notice == Notice::Always,
            min_turn: Duration::from_secs(chat.notice_min_secs),
            bell: chat.notice_bell,
            max_cols: chat.notice_max_cols,
        });
        self.program_status.set_notice(rules);
    }

    /// Tells the user about the turn that ended since the last pass, with the first words of its
    /// reply or its error. The idle loop calls it once a pass, when no turn runs. The title is set
    /// here for the next turn's questions too.
    pub(super) fn notice_settled(&mut self, chat: &Chat) {
        self.program_status.set_title(chat.session_name());
        let Some(turn) = self.program_status.take_settled() else {
            return;
        };
        let text = turn
            .error
            .or_else(|| last_reply(&chat.history()))
            .unwrap_or_default();
        self.program_status.notify(&text);
    }
}
