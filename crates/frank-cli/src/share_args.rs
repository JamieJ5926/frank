// Source: cd5a1377ec8:crates/frank-cli/src/share_args.rs
use std::path::PathBuf;

use clap::{Args, Subcommand};

/// `frank share PATH|ID`: seal a saved session's page, upload it, and print the link. `frank share
/// open LINK` is the other half: fetch what a link names, decrypt it, and open the page.
#[derive(Debug, Args)]
pub struct ShareArgs {
    #[command(subcommand)]
    pub command: Option<ShareCmd>,
    /// The session to share: a file path, or an id or id prefix looked up in the session
    /// directory. `-` reads nothing and is refused.
    #[arg(value_name = "PATH|ID")]
    pub session: Option<String>,
    /// Directory the session id is looked up in, as `frank --session-dir` names one.
    #[arg(long = "session-dir", value_name = "DIR")]
    pub session_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum ShareCmd {
    /// Fetch a share link, decrypt it with the key in its fragment, and open the page it carries.
    Open(ShareOpenArgs),
}

#[derive(Debug, Args)]
pub struct ShareOpenArgs {
    /// The link a share printed: the store's address and the key after `#`.
    #[arg(value_name = "LINK")]
    pub link: String,
    /// Write the page and print where it went instead of opening it.
    #[arg(long)]
    pub print: bool,
}
