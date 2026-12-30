//! `frank accounts` arguments: the listing when no verb is given, and the `set` and `rm` verbs.

use clap::builder::NonEmptyStringValueParser;
use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct AccountsArgs {
    #[command(subcommand)]
    pub cmd: Option<AccountsCmd>,
}

#[derive(Debug, Subcommand)]
pub enum AccountsCmd {
    /// Change an account in accounts.toml, or add it when the label is new.
    ///
    /// Only the given fields change. A new account needs --provider and one of --oauth-file or
    /// --credential-command. The words of a credential command come after `--`, at the end of the
    /// line: `--credential-command [--dry-run] [--json] -- <program> [arg]...`. Everything after
    /// `--` belongs to the command. The credential is never printed.
    Set(SetArgs),
    /// Remove an account from accounts.toml.
    ///
    /// A stored key the row reads is deleted too, unless another row uses it or it is a provider's
    /// own key; a login file is never deleted. An unknown label is an error.
    Rm(RmArgs),
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
pub struct SetArgs {
    /// The account label, as `[accounts.<label>]` names it.
    #[arg(value_parser = NonEmptyStringValueParser::new())]
    pub label: String,
    /// The provider id the account is for.
    #[arg(long, value_name = "ID", group = "change")]
    pub provider: Option<String>,
    /// The login file for the account, a file name under `<agent_dir>/oauth`.
    #[arg(
        long,
        value_name = "FILE",
        group = "change",
        conflicts_with = "credential_command"
    )]
    pub oauth_file: Option<String>,
    /// Usage limit for the account, in tokens.
    #[arg(long, value_name = "N", group = "change")]
    pub usage_limit_tokens: Option<u64>,
    /// Disable the account until this RFC 3339 date or unix-ms integer; 0 turns it back on.
    #[arg(long, value_name = "T", group = "change")]
    pub disabled_until: Option<String>,
    /// Set the command whose stdout is the key. The command's words come after `--`.
    #[arg(long, group = "change")]
    pub credential_command: bool,
    /// Words that stand before `--`; any is refused, so a flag meant for frank is never stored as
    /// part of the command and a command word is never read as anything else.
    #[arg(hide = true)]
    pub stray: Vec<String>,
    /// The credential command's program and arguments, after `--`.
    #[arg(last = true, value_name = "ARG")]
    pub command: Vec<String>,
    /// Check the change and print it; write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print the result as one JSON value.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RmArgs {
    /// The account label to remove.
    pub label: String,
    /// Check the removal and print it; write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print the result as one JSON value.
    #[arg(long)]
    pub json: bool,
}
