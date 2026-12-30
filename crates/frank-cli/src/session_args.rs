use clap::Subcommand;

/// The `frank session` subcommands.
#[derive(Debug, Subcommand)]
pub enum SessionCmd {
    /// Run one slash line on the session `id`, and print what the chat would show.
    Cmd {
        /// The session id the daemon holds.
        id: String,
        /// The slash line, such as `/cost`.
        line: String,
    },
}
