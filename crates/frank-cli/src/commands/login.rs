//! Source: earlier Frank cd5a1377ec8: crates/frank-cli/src/commands/login.rs
use std::process::ExitCode;

use anyhow::{Result, bail};
use frank_commands::{accounts, login};
use frank_runtime::runtime::setup::Setup;

use super::{exit_code, refuse_lane_write};

/// `frank login [provider]`. With no provider, lists the sign-in rows. Otherwise signs the provider in
/// by its auth kind: a flow for `oauth` and `device`, the key for `apiKey`, a note for `none`. A
/// `label` names the account the login or the key is stored under.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    provider: Option<&str>,
    label: Option<&str>,
    no_browser: bool,
    base_url: Option<&str>,
    key_from_stdin: bool,
    key_env: Option<&str>,
    no_models: bool,
    trust_override: Option<bool>,
) -> ExitCode {
    let Some(provider) = provider else {
        return exit_code(login::list(trust_override).map(|text| {
            print!("{text}");
            println!("sign in with: frank login <provider>");
        }));
    };
    exit_code(
        sign_in(
            provider,
            label,
            no_browser,
            base_url,
            key_from_stdin,
            key_env,
            no_models,
            trust_override,
        )
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn sign_in(
    provider: &str,
    label: Option<&str>,
    no_browser: bool,
    base_url: Option<&str>,
    key_from_stdin: bool,
    key_env: Option<&str>,
    no_models: bool,
    trust_override: Option<bool>,
) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let key_requested = base_url.is_some() || key_from_stdin || key_env.is_some();
    // A login provider with a key page takes a key when the key options are given, and a login otherwise.
    let choice = match login::choose(&setup.agent_dir, provider)? {
        login::Choice::Flow {
            provider,
            base_url,
            takes_key: true,
        } if key_requested => login::Choice::Key { provider, base_url },
        other => other,
    };
    match choice {
        login::Choice::Flow { provider, .. } => {
            if key_requested {
                bail!(
                    "{provider} signs in with a login; the key options are for an apiKey provider"
                );
            }
            refuse_lane_write()?;
            login::run(&provider, label, !no_browser, trust_override).await
        }
        login::Choice::Key {
            provider,
            base_url: row_base_url,
        } => {
            if label.is_some() && !key_from_stdin && key_env.is_none() {
                bail!("the key for --label is read from stdin or --key-env: pass --key-from-stdin or --key-env VAR");
            }
            refuse_lane_write()?;
            if key_from_stdin {
                accounts::check_pasted_key_store(&setup.agent_dir, &provider)?;
            }
            // --base-url overrides the row's base URL: the catalog's, or an added provider's descriptor's.
            // A labelled key leaves the choice to the add owner, which prefers the descriptor's.
            let base_url = match (label, key_env) {
                // An environment key is read from its variable on each use: nothing is saved.
                (_, Some(var)) => {
                    eprintln!("frank: {provider} will read its key from {var} each time it is used");
                    match label {
                        Some(_) => base_url,
                        None => base_url.or(row_base_url.as_deref()),
                    }
                }
                (Some(label), None) => {
                    if accounts::labelled_key(&setup.agent_dir, &provider, label)?.exists {
                        eprintln!(
                            "frank: saving a new key for account {label} of {provider}; it replaces any key already saved for it"
                        );
                    }
                    base_url
                }
                (None, None) => {
                    eprintln!(
                        "frank: saving a new key for {provider}; it replaces any key already saved for it"
                    );
                    base_url.or(row_base_url.as_deref())
                }
            };
            let key = accounts::read_key(key_from_stdin, key_env)?;
            match key_env {
                Some(var) => login::add_env_key(
                    &provider,
                    label,
                    base_url,
                    var,
                    &key,
                    trust_override,
                    !no_models,
                ),
                None => login::add_key(
                    &provider,
                    label,
                    base_url,
                    &key,
                    trust_override,
                    !no_models,
                ),
            }
        }
        login::Choice::NoSignIn { provider, base_url } => {
            println!(
                "{provider} needs no sign-in; its base URL is {}",
                base_url.as_deref().unwrap_or("unset")
            );
            Ok(())
        }
        login::Choice::Custom => bail!(
            "a custom provider takes a name, a base address and a key: frank provider add <name> --base-url URL --key-from-stdin, or --key-env VAR on a computer with no key store"
        ),
    }
}
