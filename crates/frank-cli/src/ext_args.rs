// Source: cd5a1377ec8:crates/frank-cli/src/args.rs

use clap::Subcommand;

/// Subcommands. Each exits without starting an agent, except `proxy`, which serves until the process dies. Inspection subcommands print, and `build` runs a command.
#[derive(Debug, Subcommand)]
pub enum ExtCmd {
    /// Register a local extension executable, an HTTP MCP endpoint, or a Claude plugin folder.
    Add { source: String },
    /// List the registered extensions without starting any of them.
    List,
    /// Remove a registered extension by name.
    Remove {
        /// The extension's name: a row name in the MCP config, or a Claude plugin's name.
        name: String,
    },
}
