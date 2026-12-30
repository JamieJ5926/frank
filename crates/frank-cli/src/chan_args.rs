// Source: cd5a1377ec8:crates/frank-cli/src/chan_args.rs
//! `frank chan` arguments.

use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct ChanArgs {
    #[command(subcommand)]
    pub cmd: ChanCmd,
}

#[derive(Debug, Subcommand)]
pub enum ChanCmd {
    /// Print each configured channel account, its dmPolicy, and whether its credential command exits 0.
    Doctor,
    /// List the live pairing requests, or approve one by its code.
    Pairing {
        #[command(subcommand)]
        cmd: PairingCmd,
    },
}

#[derive(Debug, Subcommand)]
pub enum PairingCmd {
    /// Print each live pairing request: its account, its code and the sender it came from.
    List,
    /// Approve the live request with this code: its sender id joins the account's approved list.
    Approve {
        /// The account id, as `chan.accounts.<id>` names it.
        account: String,
        /// The 8-character code the sender was sent.
        code: String,
    },
}
