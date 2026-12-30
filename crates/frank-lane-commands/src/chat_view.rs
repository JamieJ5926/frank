//! The two reads the lane verbs need from the chat: the footer look that colours the cost column
//! of `frank lane list`, and a saved session drawn as the chat draws it. The chat implements this
//! trait and passes it to the verbs.

use std::path::Path;

use frank_runtime::runtime::setup::Setup;
use frank_session::session::SessionManager;
use frank_tui_chat::chat::FooterLook;

pub trait ChatView {
    /// The footer look that colours the cost column of `frank lane list`.
    fn cost_look(&self, setup: &Setup) -> FooterLook;

    /// The width in columns `frank lane list` fits its table to: the terminal's when stdout is a
    /// terminal, `None` when the output is piped or the width is unknown.
    fn table_width(&self) -> Option<usize>;

    /// The session in `transcript`, drawn as the chat draws it, as one string of lines.
    fn transcript(
        &self,
        trust_override: Option<bool>,
        session: &SessionManager,
        transcript: &Path,
    ) -> anyhow::Result<String>;
}
