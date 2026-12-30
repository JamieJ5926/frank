//! One login, over either flow: the Claude browser login (PKCE, the authorize URL, the loopback
//! callback and the code exchange) or the xAI device login (the code the user enters on the
//! provider's page), then the store write both end with. Frank never opens a browser here. The
//! caller gets the URL, or the URL and the code, through its callback and decides how to show it, so
//! a headless host can paste the link elsewhere.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::callback;
use super::chatgpt;
use super::claude;
use super::config::LoginConfig;
use super::store::{self, StoredLogin};
use super::xai;

/// The client for a login's token calls. It carries the refresh request timeout, so an endpoint that
/// accepts the connection and never answers cannot hang the login.
fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(super::refresh::request_timeout())
        .build()
        .context("building the login client")
}

/// The stored login and the file it was written to. It holds tokens, so it has no `Debug`.
pub struct Outcome {
    pub login: StoredLogin,
    pub store_path: PathBuf,
}

/// What a browser login tells its caller while it waits: the sign-in address to show and open, or a
/// pasted line that was not the sign-in's answer, with the reason. A sum type, so a caller cannot
/// show one and miss the other.
pub enum Prompt<'a> {
    Url(&'a str),
    Refused(&'a str),
}

/// The lines a person pastes while a browser login waits: the redirect address, or the code a provider
/// shows. Whichever arrives first, the callback or a pasted line, completes the login.
pub type Pasted = tokio::sync::mpsc::UnboundedReceiver<String>;

/// Runs a full browser login and stores the result under `agent_dir`. An explicit `label` must hold
/// only letters, digits, `.`, `_` and `-`, because it becomes part of a file name. Without a label the
/// login is stored as [`choose_label`] says, with `name_free` telling whether the provider's name is
/// unused. `on_prompt` is `Send` so a caller can run the login
/// on a spawned task, as the chat's `/login` does. A pasted line ends the wait when `paste` yields it,
/// and a line that is not the answer is reported to `on_prompt` while the wait goes on.
pub async fn login(
    agent_dir: &Path,
    config: &LoginConfig,
    provider: &str,
    label: Option<&str>,
    name_free: bool,
    on_prompt: &mut (dyn for<'a> FnMut(Prompt<'a>) + Send),
    paste: &mut Pasted,
) -> Result<Outcome> {
    let (verifier, challenge) = claude::pkce();
    let state = claude::state();
    let explicit = label.map(checked_label).transpose()?;
    let derived = explicit.is_none();
    let (_, callback_port) = config.browser()?;
    let listener = callback::bind(callback_port).await?;
    on_prompt(Prompt::Url(&claude::authorize_url(config, &state, &challenge)?));
    let (timeout_secs, connection_secs) = config.callback_limits()?;
    let waiting = callback::wait(
        listener,
        &state,
        config.callback_path()?,
        Duration::from_secs(timeout_secs),
        Duration::from_secs(connection_secs),
    );
    tokio::pin!(waiting);
    let mut pasting = true;
    let callback = loop {
        tokio::select! {
            done = &mut waiting => break done?,
            line = paste.recv(), if pasting => match line {
                Some(line) => match callback::from_paste(&line, &state) {
                    Ok(callback) => break callback,
                    Err(error) => on_prompt(Prompt::Refused(&format!("{error:#}"))),
                },
                None => pasting = false,
            },
        }
    };
    let exchanged = if config.provider == "chatgpt" {
        chatgpt::exchange(&client()?, config, &callback.code, &verifier, &state).await?
    } else {
        claude::exchange(&client()?, config, &callback.code, &verifier, &state).await?
    };

    let mut login = stored_login(config, provider, provider.to_owned(), exchanged)?;
    choose_label(agent_dir, provider, explicit, name_free, &mut login)?;
    finish(agent_dir, provider, derived, login)
}

/// Runs an xAI device login and stores the result under `agent_dir`. `on_prompt` receives the page
/// and the code while the poll waits, so the caller decides where they are shown, and it is `Send`
/// for the same reason `on_url` is. `name_free` is as for [`login`].
pub async fn device_login(
    agent_dir: &Path,
    config: &LoginConfig,
    provider: &str,
    label: Option<&str>,
    name_free: bool,
    on_prompt: &mut (dyn FnMut(&xai::DevicePrompt) + Send),
) -> Result<Outcome> {
    let explicit = label.map(checked_label).transpose()?;
    let derived = explicit.is_none();
    let exchanged = xai::login(&client()?, config, on_prompt).await?;

    let mut login = stored_login(config, provider, provider.to_owned(), exchanged)?;
    choose_label(agent_dir, provider, explicit, name_free, &mut login)?;
    finish(agent_dir, provider, derived, login)
}

/// The store record both flows write: the config's endpoint and client, and the tokens the flow got.
fn stored_login(
    config: &LoginConfig,
    provider: &str,
    label: String,
    exchanged: claude::Exchanged,
) -> Result<StoredLogin> {
    let now = store::now_ms()?;
    let expires_in_ms =
        i64::try_from(exchanged.expires_in.saturating_mul(1000)).unwrap_or(i64::MAX);
    Ok(StoredLogin {
        provider: provider.to_owned(),
        label,
        access_token: exchanged.access_token,
        refresh_token: exchanged.refresh_token,
        expires_at_ms: now.saturating_add(expires_in_ms),
        scopes: config.scope.clone(),
        token_url: config.token_url.clone(),
        client_id: config.client_id.clone(),
        refresh_skew_secs: config.refresh_skew_secs,
        account_email: exchanged.account_email,
        account_uuid: exchanged.account_uuid,
        account_id: exchanged.account_id,
        received: false,
    })
}

/// Writes the login and returns it with its path. A label derived from the account must not replace
/// another account's login, while an explicit label overwrites by design.
fn finish(agent_dir: &Path, provider: &str, derived: bool, login: StoredLogin) -> Result<Outcome> {
    let store_path = store::path(agent_dir, provider, &login.label);
    if derived {
        refuse_other_account(&store_path, &login)?;
    }
    store::write(&store_path, &login)?;
    Ok(Outcome { login, store_path })
}

/// The explicit label, checked before the login starts so a bad one costs no sign-in. It becomes
/// part of a file name.
pub fn checked_label(label: &str) -> Result<String> {
    if !label.is_empty() && label.chars().all(is_label_char) {
        return Ok(label.to_owned());
    }
    bail!("the login label {label:?} may hold only letters, digits, '.', '_' and '-'");
}

/// Sets the login's label. An explicit label is used as given. Otherwise, in order: the account
/// email's derived label when the store under it holds this account (so a re-login keeps its label);
/// else the provider id when its store holds this account, and the derived label when it holds another;
/// else the provider id when `name_free` (no account of the provider is in `accounts.toml`), and the
/// derived label otherwise.
fn choose_label(
    agent_dir: &Path,
    provider: &str,
    explicit: Option<String>,
    name_free: bool,
    login: &mut StoredLogin,
) -> Result<()> {
    if let Some(label) = explicit {
        login.label = label;
        return Ok(());
    }
    let derived = derived_label(login.account_email.as_deref(), provider);
    let derived_path = store::path(agent_dir, provider, &derived);
    let provider_path = store::path(agent_dir, provider, provider);
    login.label = if derived != provider
        && derived_path.exists()
        && !held_by_other_account(&derived_path, login)?
    {
        derived
    } else if provider_path.exists() {
        if held_by_other_account(&provider_path, login)? {
            derived
        } else {
            provider.to_owned()
        }
    } else if name_free {
        provider.to_owned()
    } else {
        derived
    };
    Ok(())
}

/// Whether the store at `path` holds the login of an account other than `login`'s. A missing store holds none.
fn held_by_other_account(path: &Path, login: &StoredLogin) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    Ok(is_other_account(&store::read(path)?, login))
}

/// Whether `existing` and `login` are known to be two different accounts.
fn is_other_account(existing: &StoredLogin, login: &StoredLogin) -> bool {
    differs(
        existing.account_uuid.as_deref(),
        login.account_uuid.as_deref(),
    ) || differs(
        existing.account_email.as_deref(),
        login.account_email.as_deref(),
    ) || differs(
        existing.account_id.as_deref(),
        login.account_id.as_deref(),
    )
}

/// The account email's local part, lowercased with every character outside `[a-z0-9._-]` turned
/// into `-`, else `fallback`, the provider whose login has no email.
pub fn derived_label(email: Option<&str>, fallback: &str) -> String {
    let local = email.unwrap_or("").split('@').next().unwrap_or("");
    let derived: String = local
        .to_ascii_lowercase()
        .chars()
        .map(|c| if is_label_char(c) { c } else { '-' })
        .collect();
    if derived.is_empty() {
        fallback.to_owned()
    } else {
        derived
    }
}

/// Fails when the store at `path` holds the login of a different account, so a derived label cannot
/// replace it. An explicit label overwrites by design.
fn refuse_other_account(path: &Path, login: &StoredLogin) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let existing = store::read(path)?;
    // ChatGPT carries no email or uuid, so its identity is account_id alone. A new login with
    // no account id cannot be told apart from the stored account, so it must not overwrite a
    // stored login that has one; a new login with an id may replace a stored login with none,
    // repairing it, and differs() below refuses a genuinely different account.
    if login.provider == "chatgpt"
        && existing.account_id.is_some()
        && login.account_id.is_none()
    {
        bail!(
            "{} already holds the login of '{}', which carries an account id, and the new login carries none, so it cannot be told apart from the stored account; re-run `frank login chatgpt` so the sign-in carries an account id (ensure the id_token is present and parsable) - signing in again will not help while the exchange returns no id_token",
            path.display(),
            existing.label,
        );
    }
    if is_other_account(&existing, login) {
        bail!(
            "{} already holds the login of '{}' ({}), a different account; pass --label with another name to add this login",
            path.display(),
            existing.label,
            existing.account_email.as_deref().unwrap_or("no email"),
        );
    }
    Ok(())
}

/// Two identities differ only when both are known and unequal.
fn differs(stored: Option<&str>, new: Option<&str>) -> bool {
    matches!((stored, new), (Some(a), Some(b)) if a != b)
}

fn is_label_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

