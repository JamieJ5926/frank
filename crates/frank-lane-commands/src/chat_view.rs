//! The reads the lane verbs need from the chat: the footer look that colours the cost column of
//! `frank lane list`, a saved session drawn as the chat draws it, and the archived messages of a lane
//! whose transcript file is gone. The chat implements this trait and passes it to the verbs.

use std::path::Path;

use frank_archive::session_archive::SessionRow;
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

    /// The messages the sessions archive saved for a lane whose transcript file is gone, drawn as the
    /// chat draws a session, as one string of lines.
    fn archived(&self, trust_override: Option<bool>, rows: &[SessionRow]) -> anyhow::Result<String>;
}
