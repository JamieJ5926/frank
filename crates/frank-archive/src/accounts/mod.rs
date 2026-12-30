//! The accounts a run draws keys from: `<agent_dir>/accounts.toml`, then the read-only login files of
//! the `authDir` setting. Also the chains of model rows a run may fail over along.

mod auth_dir;
pub mod balance;
mod login_row;
pub mod login_ship;
mod names;
pub mod usage;
pub use names::{account_names, shown_account};
pub use login_row::{
    check_key_account, env_row, key_used_elsewhere, remove_account, upsert_account,
    upsert_env_account, upsert_key_account,
};

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use frank_ai::accounts::{
    self, AccountCredential, AccountRow, AccountsFile, CooldownPolicy, Route, RouteStep,
    route_step, with_local_fallbacks,
};
use frank_ai::catalog::{self, ModelRow};
use frank_ai::retry::ProviderError;
use frank_types::FailureCode;

const FILE: &str = "accounts.toml";

/// The accounts and chains, and a warning for each auth-dir file that was skipped or dropped.
pub struct Loaded {
    pub file: AccountsFile,
    pub warnings: Vec<String>,
}

/// The accounts file under `agent_dir`, absolute so error messages name the real path.
pub fn file_path(agent_dir: &Path) -> Result<PathBuf> {
    std::path::absolute(agent_dir.join(FILE)).context("resolving the accounts file")
}

/// The directory `authDir` names. Empty or whitespace counts as unset, so no accounts come from a
/// directory; a set-but-empty agent directory variable is an error instead.
pub fn auth_dir(setting: Option<&str>) -> Option<&Path> {
    setting
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map(Path::new)
}

/// The distinct provider ids of the account rows, in first-seen order. The login files from `authDir`
/// are rows of `file.accounts` too, so their providers count.
pub fn provider_ids(file: &AccountsFile) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for account in &file.accounts {
        if !ids.contains(&account.provider) {
            ids.push(account.provider.clone());
        }
    }
    ids
}

/// Runs the own-login probe on a thread of its own with a current-thread Tokio runtime, so a sync
/// caller already inside a runtime is safe.
async fn resolve_own_login(rows: &[ModelRow]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    let mut failed: Vec<Vec<String>> = Vec::new();
    for row in rows {
        if kept.contains(&row.model.provider) || failed.contains(&row.credential_command) {
            continue;
        }
        let account = frank_ai::accounts::keychain_account(row);
        if frank_ai::credentials::api_key_for(row, Some(&account)).await.is_ok() {
            kept.push(row.model.provider.clone());
        } else {
            failed.push(row.credential_command.clone());
        }
    }
    kept
}

/// The provider ids whose own-login model rows resolve a usable credential now: rows with a
/// `credentialCommand` and their provider's own account label are read through `api_key_for` (with
/// no provider env fallback), which refuses an expired or malformed Claude login. A relayed row is skipped.
pub fn own_login_provider_ids(agent_dir: &Path) -> Result<Vec<String>> {
    let rows = catalog::load_merged(agent_dir)?;
    let own: Vec<ModelRow> = rows
        .into_iter()
        .filter(|row| row.relay.is_none() && row.reads_own_login())
        .collect();
    if own.is_empty() {
        return Ok(Vec::new());
    }
    std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<Vec<String>> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("building the own-login credential runtime")?;
                Ok(runtime.block_on(resolve_own_login(&own)))
            })
            .join()
            .map_err(|_| anyhow!("the own-login credential thread panicked"))?
    })
}

/// Provider ids kept on while no settings layer sets `enabledProviders`, with one warning per
/// credential source that did not load: account rows, shipped providers whose catalog credential env
/// var is set, relay rows, and providers whose own-login model row resolves a usable credential.
pub struct KeptProviders {
    pub ids: Vec<String>,
    pub warnings: Vec<String>,
}

/// The provider ids kept on while no settings layer sets `enabledProviders`: account rows, shipped
/// providers whose catalog credential env var is set, relay rows, and providers whose own-login
/// model row resolves a usable credential. A broken accounts, relay or models file is named by one
/// warning and that source contributes nothing, so a settings load still succeeds; the catalog's
/// own env-credential error is returned.
pub fn kept_provider_ids(agent_dir: &Path, auth_dir: Option<&Path>) -> Result<KeptProviders> {
    let mut warnings: Vec<String> = Vec::new();
    let mut ids = match load(agent_dir, auth_dir) {
        Ok(loaded) => provider_ids(&loaded.file),
        Err(_) => {
            warnings.push(
                "warning: accounts.toml did not load, so no account row keeps a provider on"
                    .to_owned(),
            );
            Vec::new()
        }
    };
    let relayed = catalog::providers_with_relay_row(agent_dir).unwrap_or_else(|_| {
        warnings.push(
            "warning: relay.toml did not load, so no relayed row keeps a provider on".to_owned(),
        );
        Vec::new()
    });
    let own_login = own_login_provider_ids(agent_dir).unwrap_or_else(|_| {
        warnings.push(
            "warning: models.toml did not load, so no own-login credential keeps a provider on"
                .to_owned(),
        );
        Vec::new()
    });
    for provider in catalog::providers_with_env_credential()?
        .into_iter()
        .chain(relayed)
        .chain(own_login)
    {
        if !ids.contains(&provider) {
            ids.push(provider);
        }
    }
    Ok(KeptProviders { ids, warnings })
}

/// Reads the accounts file, then the auth directory when one is set. A missing accounts file is no
/// accounts and no chains. An auth-dir account whose label an accounts.toml account already has is
/// dropped with a warning, so the accounts.toml account wins. Chains come from accounts.toml only.
pub fn load(agent_dir: &Path, auth_dir: Option<&Path>) -> Result<Loaded> {
    let path = file_path(agent_dir)?;
    let src = match std::fs::read_to_string(&path) {
        Ok(src) => src,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    let mut file = accounts::parse(&src).with_context(|| format!("parsing {}", path.display()))?;
    let oauth_dir = oauth_dir(agent_dir)?;
    for account in &mut file.accounts {
        if let AccountCredential::Oauth { store } = &mut account.credential {
            *store = oauth_dir.join(&*store);
        }
    }
    let mut warnings = Vec::new();
    if let Some(dir) = auth_dir {
        let (rows, auth_warnings) = auth_dir::load(dir)?;
        warnings.extend(auth_warnings);
        for row in rows {
            if file
                .accounts
                .iter()
                .any(|account| account.label == row.label)
            {
                warnings.push(format!(
                    "frank: warning: account label '{}' in {} wins over the login file {}; the login file is not used",
                    row.label,
                    path.display(),
                    auth_dir::login_path(&row)
                ));
                continue;
            }
            file.accounts.push(row);
        }
    }
    Ok(Loaded { file, warnings })
}

/// The directory of the OAuth store files, `<agent_dir>/oauth`, absolute.
fn oauth_dir(agent_dir: &Path) -> Result<PathBuf> {
    std::path::absolute(agent_dir.join("oauth")).context("resolving the oauth directory")
}

/// Whether this machine is a relay peer: the key holder shipped its rows into `agent_dir`. A model
/// the holder cannot serve is not shipped, so it falls back to this machine's own catalog row, which
/// may name accounts this machine does not define.
fn is_relay_peer(agent_dir: &Path) -> bool {
    agent_dir.join(catalog::RELAY_ROWS_FILE).exists()
}

/// The route a list of rows takes: each row a step, in order, so a failure `Route::advance` admits
/// moves the run to the next row. A `--account` label pins the starting account, and the row's
/// other accounts follow it. A row whose accounts do not resolve is an error; on a relay peer it is
/// left out instead, and the first such error is returned only when no step remains.
pub fn route_for_rows(
    rows: &[ModelRow],
    file: &AccountsFile,
    agent_dir: &Path,
    account: Option<&str>,
    policy: CooldownPolicy,
    disabled: &[String],
) -> Result<Route> {
    let path = file_path(agent_dir)?;
    let on: Vec<&ModelRow> = rows.iter().filter(|row| !is_off(row, disabled)).collect();
    if on.is_empty() && !rows.is_empty() {
        bail!("{}", off_message(rows));
    }
    let now_ms = frank_types::now_ms();
    let mut steps = Vec::new();
    let mut resting = None;
    let relay_peer = is_relay_peer(agent_dir);
    let mut broken = None;
    for row in on {
        match route_step(row, file, &path, now_ms) {
            Ok(Some(step)) => steps.push(step),
            Ok(None) => {
                resting.get_or_insert(row);
            }
            Err(error) if relay_peer => {
                broken.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    if steps.is_empty() {
        if let Some(error) = broken {
            return Err(error);
        }
        if let Some(row) = resting {
            bail!("{}", all_disabled_message(row, file));
        }
    }
    let steps = with_local_fallbacks(steps, file, &path, now_ms)?;
    Route::new(steps, account, policy)
}

/// The account labels a lane walking `rows` can use from `file` at `now_ms`: each enabled row's
/// listed accounts the file defines and whose `disabledUntil` has passed, in first-seen order. When
/// every listed account the file defines for a row is disabled, the provider's other enabled
/// accounts follow them, as [`route_step`] does. Unknown labels are skipped here; [`route_step`]
/// reports them when the lane is placed.
pub fn usable_accounts(
    rows: &[ModelRow],
    file: &AccountsFile,
    disabled: &[String],
    now_ms: u64,
) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for row in rows.iter().filter(|row| !is_off(row, disabled)) {
        let listed: Vec<&AccountRow> = row
            .accounts
            .iter()
            .filter_map(|label| {
                file.accounts
                    .iter()
                    .find(|account| &account.label == label)
            })
            .collect();
        for account in &listed {
            if account.is_disabled_at(now_ms) || labels.contains(&account.label) {
                continue;
            }
            labels.push(account.label.clone());
        }
        if !listed.is_empty()
            && listed
                .iter()
                .all(|account| account.is_disabled_at(now_ms))
        {
            for account in file.accounts.iter().filter(|account| {
                account.provider == row.model.provider && !account.is_disabled_at(now_ms)
            }) {
                if !labels.contains(&account.label) {
                    labels.push(account.label.clone());
                }
            }
        }
    }
    labels
}

/// The route one row takes: the row alone, with its `accounts` labels resolved. A `--account`
/// label pins the starting account, and the row's other accounts follow it.
pub fn route_for_row(
    row: &ModelRow,
    file: &AccountsFile,
    agent_dir: &Path,
    account: Option<&str>,
    policy: CooldownPolicy,
    disabled: &[String],
) -> Result<Route> {
    route_for_rows(
        std::slice::from_ref(row),
        file,
        agent_dir,
        account,
        policy,
        disabled,
    )
}

/// The route the `chain` setting names, its steps in order. A `--account` label pins the starting
/// account, and the steps' other accounts follow it.
pub fn route_for_chain(
    name: &str,
    file: &AccountsFile,
    agent_dir: &Path,
    account: Option<&str>,
    policy: CooldownPolicy,
    disabled: &[String],
) -> Result<Route> {
    let path = file_path(agent_dir)?;
    let Some(config) = file.chains.get(name) else {
        let names: Vec<&str> = file.chains.keys().map(String::as_str).collect();
        let known = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        bail!(
            "chain '{name}' is not in {}; chains: {known}",
            path.display()
        );
    };
    let rows = config
        .steps
        .iter()
        .map(|step| {
            catalog::find(step, agent_dir)
                .with_context(|| format!("chain '{name}' step '{step}' in {}", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let on: Vec<ModelRow> = rows
        .iter()
        .filter(|row| !is_off(row, disabled))
        .cloned()
        .collect();
    if on.is_empty() && !rows.is_empty() {
        bail!("chain '{name}': {}", off_message(&rows));
    }
    Ok(route_for_rows(&on, file, agent_dir, account, policy, disabled)?.with_chain(config))
}

/// Reads whether a lane walking the chain `rows` can make its first call. The route starts on the first row
/// that is on (a row whose provider is switched off, or whose accounts are all disabled, is left out).
/// There it starts an unpinned step on whichever enabled account the lane's rotation picks. Every enabled
/// account of that row must read, except a login that is refused while a later account of the step reads:
/// a call moves past that login to the saved key. A row with no accounts reads its own credential, unless it
/// is a relayed row (`relay` set): its calls stream through the key holder's relay socket, so the socket is
/// probed and no credential is read. When the probe fails, the row passes if this machine's own row for the
/// model (`fallback`), resolved as the run resolves it ([`with_local_fallbacks`]), has a credential that
/// reads; else the walk goes on, and any later row that works passes the chain. A socket that has failed is
/// not probed again for the rows that follow on it. The key is read and never returned. A row whose
/// accounts do not resolve or whose credential does not read is the error; on a relay peer it is skipped,
/// any later row that works passes the chain, and when none does the error is the first relay failure, else
/// the first skipped row's. With neither, the error is that no row is on. A daemon asked to place a lane
/// here checks the machine this way before it takes the lane.
pub async fn chain_credential(
    rows: &[ModelRow],
    file: &AccountsFile,
    agent_dir: &Path,
    disabled: &[String],
) -> Result<()> {
    let path = file_path(agent_dir)?;
    if !rows.is_empty() && rows.iter().all(|row| is_off(row, disabled)) {
        bail!("{}", off_message(rows));
    }
    let now_ms = frank_types::now_ms();
    // The first relay that failed: its socket, and the reason the refusal gives.
    let mut relay_down: Option<(&Path, String)> = None;
    let relay_peer = is_relay_peer(agent_dir);
    let mut broken = None;
    for row in rows.iter().filter(|row| !is_off(row, disabled)) {
        let step = match route_step(row, file, &path, now_ms) {
            Ok(Some(step)) => step,
            Ok(None) => continue,
            Err(error) if relay_peer => {
                broken.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        if step.accounts.is_empty()
            && let Some(socket) = &row.relay
        {
            if relay_down.as_ref().is_none_or(|(down, _)| *down != socket) {
                let Err(error) = frank_ai::relay::probe(socket).await else {
                    return Ok(());
                };
                relay_down.get_or_insert_with(|| {
                    let name = model_name(row);
                    (
                        socket,
                        format!("{name}: the relay socket does not answer ({error:#})"),
                    )
                });
            }
            // The fallback resolves as the run resolves it: an undefined label is left out with a
            // warning, and no usable account or an unreadable credential means no fallback.
            let steps = with_local_fallbacks(vec![step], file, &path, now_ms)?;
            if let Some(local) = steps.get(1)
                && let Ok(true) = read_credentials(local, now_ms).await
            {
                return Ok(());
            }
            continue;
        }
        match read_credentials(&step, now_ms).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if relay_peer => {
                broken.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    if let Some((_, reason)) = relay_down {
        bail!(
            "{reason} and this machine has no usable credential of its own for that model or a later one of the chain"
        );
    }
    if let Some(error) = broken {
        return Err(error);
    }
    bail!("no model of the chain is on with an account that can be used")
}

/// Reads every credential a route step can start on: the row's own when it lists no accounts, else
/// each enabled account. A login the provider refuses (`CredentialRefused`) is passed over when another
/// account of the step reads, since a call moves past a refused login to the saved key; when none reads,
/// that login's error is returned. Any other error is returned at once. `false` when every listed account
/// is disabled at `now_ms`.
async fn read_credentials(step: &RouteStep, now_ms: u64) -> Result<bool> {
    if step.accounts.is_empty() {
        frank_ai::credentials::api_key_for(&step.row, None).await?;
        return Ok(true);
    }
    let mut usable = false;
    let mut refused_login = None;
    for account in step
        .accounts
        .iter()
        .filter(|account| !account.is_disabled_at(now_ms))
    {
        match frank_ai::credentials::api_key_for(&step.row, Some(account)).await {
            Ok(_) => usable = true,
            Err(error)
                if frank_ai::accounts::is_login(account)
                    && error
                        .downcast_ref::<ProviderError>()
                        .is_some_and(|failure| failure.code == FailureCode::CredentialRefused) =>
            {
                refused_login.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    match refused_login {
        Some(error) if !usable => Err(error),
        _ => Ok(usable),
    }
}

/// Whether the row's provider is switched off, that is named in `disabled` (`disabledProviders`).
pub fn is_off(row: &ModelRow, disabled: &[String]) -> bool {
    disabled.contains(&row.model.provider)
}

/// Refuses a row whose provider is switched off in `disabledProviders`, with the same message a
/// route gives. Tools that call one row directly (judge, web search, media) use it.
pub fn refuse_if_off(row: &ModelRow, disabled: &[String]) -> Result<()> {
    if is_off(row, disabled) {
        bail!("{}", off_message(std::slice::from_ref(row)));
    }
    Ok(())
}

/// The error when every row is off: the first row's id, the off providers it names, and the
/// command that switches the first provider on.
fn off_message(rows: &[ModelRow]) -> String {
    let mut providers: Vec<&str> = Vec::new();
    for row in rows {
        if !providers.contains(&row.model.provider.as_str()) {
            providers.push(&row.model.provider);
        }
    }
    let first = providers[0];
    let id = model_name(&rows[0]);
    if let [_] = providers.as_slice() {
        format!(
            "{id}: provider {first} is off (disabledProviders); turn it on with `frank provider on {first}`"
        )
    } else {
        let list = providers.join(", ");
        format!(
            "{id}: providers {list} are off (disabledProviders); turn one on with `frank provider on {first}`"
        )
    }
}

/// The one line a route fails with when every row it has left lists only disabled accounts: each
/// listed account with its date, and that no other enabled account of the provider exists.
fn all_disabled_message(row: &ModelRow, file: &AccountsFile) -> String {
    let listed: Vec<String> = row
        .accounts
        .iter()
        .filter_map(|label| file.accounts.iter().find(|account| &account.label == label))
        .filter_map(|account| {
            account
                .disabled_label()
                .map(|date| format!("account '{}' {date}", account.label))
        })
        .collect();
    format!(
        "{}: {}, and no other enabled {} account",
        model_name(row),
        listed.join(", "),
        row.model.provider
    )
}

fn model_name(row: &ModelRow) -> String {
    format!("{}/{}", row.model.provider, row.model.id)
}
