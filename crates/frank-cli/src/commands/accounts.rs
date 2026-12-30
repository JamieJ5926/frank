//! Source: earlier Frank cd5a1377ec8: crates/frank-cli/src/commands/accounts.rs
//! `frank accounts`: the listing, or the `set` and `rm` verbs that edit accounts.toml. The printed
//! result names the row and the kind of its credential, never the credential.
use std::process::ExitCode;

use anyhow::{Result, bail};
use frank_commands::accounts::{AccountChange, AccountSet, AccountSource, rm_account, set_account};
use frank_runtime::runtime::setup::Setup;
use frank_settings::providers::AccountsSettings;

use super::{exit_code, refuse_lane_write};
use crate::accounts_args::{AccountsArgs, AccountsCmd, RmArgs, SetArgs};

pub(crate) async fn run(args: &AccountsArgs, trust_override: Option<bool>) -> ExitCode {
    exit_code(match &args.cmd {
        None => frank_commands::accounts::run(trust_override).await,
        Some(AccountsCmd::Set(args)) => set(args, trust_override),
        Some(AccountsCmd::Rm(args)) => rm(args, trust_override),
    })
}

fn set(args: &SetArgs, trust_override: Option<bool>) -> Result<()> {
    // The refusal names no word of the line: a command's arguments can hold a key.
    if !args.stray.is_empty() || args.credential_command == args.command.is_empty() {
        bail!(
            "nothing written: a credential command's words come after `--`: frank accounts set <label> [--provider ID] --credential-command [--dry-run] [--json] -- <program> [arg]..."
        );
    }
    let setup = setup_for_edit(args.dry_run, trust_override)?;
    let source = if args.credential_command {
        Some(AccountSource::Command(args.command.clone()))
    } else {
        args.oauth_file.clone().map(AccountSource::OauthFile)
    };
    let change = set_account(
        &setup.agent_dir,
        &AccountSet {
            label: &args.label,
            provider: args.provider.as_deref(),
            source,
            usage_limit_tokens: args.usage_limit_tokens,
            disabled_until: args.disabled_until.as_deref(),
        },
        args.dry_run,
    )?;
    print_change("set", &change, args.dry_run, args.json);
    Ok(())
}

fn rm(args: &RmArgs, trust_override: Option<bool>) -> Result<()> {
    let setup = setup_for_edit(args.dry_run, trust_override)?;
    let home_accounts = &setup
        .global_only
        .settings
        .get::<AccountsSettings>()
        .home_accounts;
    let change = rm_account(&setup.agent_dir, &args.label, home_accounts, args.dry_run)?;
    print_change("rm", &change, args.dry_run, args.json);
    Ok(())
}

/// The setup an edit runs on. A lane may not change the live agent directory, as for `frank provider`.
fn setup_for_edit(dry_run: bool, trust_override: Option<bool>) -> Result<Setup> {
    if !dry_run {
        refuse_lane_write()?;
    }
    Setup::load(trust_override)
}

/// Prints the change as one line, or as one JSON value.
fn print_change(action: &str, change: &AccountChange, dry_run: bool, json: bool) {
    let path = change.path.display();
    if json {
        let value = serde_json::json!({
            "action": action,
            "label": change.label,
            "provider": change.provider,
            "source": change.source,
            "path": path.to_string(),
            "dryRun": dry_run,
            "usedBy": change.used_by,
        });
        println!("{value}");
        return;
    }
    let prefix = if dry_run {
        "dry run, nothing written: "
    } else {
        ""
    };
    println!(
        "{prefix}{action} account '{}' (provider {}, {}) in {path}",
        change.label,
        change.provider.as_deref().unwrap_or("unset"),
        change.source.unwrap_or("no credential"),
    );
    if !change.used_by.is_empty() {
        println!(
            "account '{}' is still in use by {}",
            change.label,
            change.used_by.join(", ")
        );
    }
}
