// Source: cd5a1377ec8:crates/frank-cli/src/args.rs

use std::path::PathBuf;

use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum PluginCmd {
    /// Link a local plugin directory.
    Install { path: PathBuf },
    /// List linked plugins.
    List,
    /// Remove a linked plugin by directory name.
    Remove { name: String },
}
