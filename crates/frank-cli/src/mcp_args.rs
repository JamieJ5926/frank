// Source: cd5a1377ec8:crates/frank-cli/src/args.rs

use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum McpCmd {
    /// List MCP servers: connect each enabled one and print its state and tools.
    List {
        /// Print one JSON object instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Add a server from a JSON object to the user MCP config.
    Add {
        /// Server name.
        name: String,
        /// Server definition as a JSON object.
        definition: String,
    },
    /// Remove a server from the user MCP config.
    Remove {
        /// Server name.
        name: String,
    },
    /// Sign in to a `url` server over OAuth, storing the grant under `<agent_dir>/oauth`.
    Login {
        /// Server name.
        name: String,
        /// Print the authorize URL without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Remove the stored OAuth grant of a `url` server.
    Logout {
        /// Server name.
        name: String,
    },
    /// Copy server definitions from another tool's MCP config into the user MCP config.
    Import {
        /// Only this tool: one of the names in the `[mcp.import]` table.
        #[arg(long, value_name = "TOOL")]
        from: Option<String>,
    },
    /// Serve Frank's tools over MCP stdio, so another harness can drive them.
    Serve,
}
