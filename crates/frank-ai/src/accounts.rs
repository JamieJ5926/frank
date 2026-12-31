//! Labeled accounts and the fallback route over a chain of model rows. An account is a credential
//! source a row can draw its key from. A chain is an ordered list of `provider/id` steps. A route
//! walks the accounts of one step, then the next step, when a call fails.
//!
//! An account record keeps a label, a provider and a credential source. The chain stepper moves a
//! route to its next step. A quota failure opens a cooldown on a quota ladder
//! (`quotaCooldownAfterFailure`, `nextQuotaCooldown`), and the deadline only ever extends. The
//! rotation pick chooses the account a lane starts on, and the usage view shows each account's spend.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use frank_types::{AssistantMessage, FailureCode, StopReason, Usage};
use serde::{Deserialize, Serialize};

use crate::catalog::{CredentialFormat, ModelRow, default_credential_ttl_secs};
use crate::retry::{ProviderError, RetryPolicy};

mod cooldown;
mod failure;
mod local_fallback;
mod route_hop;
mod spent;

pub(crate) use spent::{answered, probe_refusal, refusal};

use cooldown::{clear_window, extend, next_quota_cooldown};
pub use failure::credential_failure;

pub use local_fallback::{
    RouteStep, is_login, keychain_account, route_step, with_local_fallbacks,
};
pub use route_hop::RouteHop;

/// Where one account's secret comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCredential {
    /// An `accounts.toml` account's `credentialCommand`: an argv whose stdout is read as `format`,
    /// kept in process for `ttl_secs`.
    Command {
        argv: Vec<String>,
        format: CredentialFormat,
        ttl_secs: u32,
    },
    /// One login file in an external auth directory. Read on every call, never written.
    LoginFile { path: PathBuf },
    /// A Claude OAuth login file under `<agent_dir>/oauth`, read and refreshed on demand. `store` is
    /// relative to that directory as written; the loader resolves it to an absolute path.
    Oauth { store: PathBuf },
    Stored { account: String },
    /// The environment variable `var` holds the key, read on every call. Nothing is stored.
    Env { var: String },
}

/// One labeled account. Caching follows `credentials::api_key_for`: a `key` command is cached for
/// its `ttl_secs`; a `claudeCodeOauth` command and a login file are read on every call.
/// `usage_limit_tokens` caps the tokens the route may spend on the account; `None` is no cap.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountRow {
    pub label: String,
    pub provider: String,
    pub credential: AccountCredential,
    pub usage_limit_tokens: Option<u64>,
    /// The date until which the operator has disabled the account, in the offset it was written
    /// with. `None` when it is not disabled. See `is_disabled_at`.
    pub disabled_until: Option<chrono::DateTime<chrono::FixedOffset>>,
    /// The operator's `balance = true`: poll the provider's balance endpoint for this account.
    pub balance: bool,
    /// Per-account override of `accounts.lowBalanceUsd`; `None` uses the settings mark.
    pub low_balance_usd: Option<f64>,
    /// Per-account override of `accounts.lowUsagePercent`; `None` uses the settings mark.
    pub low_usage_percent: Option<f64>,
}

impl AccountRow {
    /// Whether the operator's `disabledUntil` is still in the future at `now_ms`. A disabled account
    /// is never picked by a route, and never has its login refreshed.
    pub fn is_disabled_at(&self, now_ms: u64) -> bool {
        self.disabled_until.is_some_and(|until| {
            until.timestamp_millis() > i64::try_from(now_ms).unwrap_or(i64::MAX)
        })
    }

    /// `disabled until <date>`, the date in the offset the operator wrote, for `frank accounts`.
    pub fn disabled_label(&self) -> Option<String> {
        self.disabled_until
            .map(|until| format!("disabled until {}", until.format("%Y-%m-%d")))
    }
}

/// Why an account was passed over on the current step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkipReason {
    Cooling,
    QuotaExhausted,
    AuthFailed,
    Exhausted,
    /// The operator's `disabledUntil` on the account has not passed yet.
    Disabled,
}

/// One account a call did not use, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedAccount {
    pub account: String,
    pub reason: SkipReason,
}

/// The cooldown windows, in milliseconds, and when a route hops early. A quota error that names a
/// wait (`ProviderError::retry_after`) opens the window for that wait, capped at `quota_max_ms`;
/// one that names none doubles from `base_ms` to `max_ms`. A transient failure waits
/// `transient_ms`; a transport failure on an account opens no window, though leaving its step holds the step. A 429 with a `Retry-After` header waits that long, capped at `max_ms`.
/// `fallback_after` is the consecutive count of 5xx, transport or timeout failures on a step before
/// the route moves to the next step; 0 disables the early hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CooldownPolicy {
    pub base_ms: u64,
    pub max_ms: u64,
    pub quota_max_ms: u64,
    pub transient_ms: u64,
    /// A route that fell back returns to step 0 at every call unless a Retry-After hold blocks it.
    pub retry_primary_each_request: bool,
    pub fallback_after: u32,
}

/// Which failures may move a route to the next step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FallbackOn {
    #[default]
    Any,
    UsageLimit,
    ExceptUsageLimit,
}

impl FallbackOn {
    pub fn admits(&self, failure: &ProviderError) -> bool {
        match self {
            Self::Any => true,
            Self::UsageLimit => failure.code == FailureCode::Quota,
            Self::ExceptUsageLimit => failure.code != FailureCode::Quota,
        }
    }
}

/// Whether a route that fell back returns to its primary once the primary's cooldown ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RevertPolicy {
    #[default]
    CooldownExpiry,
    Never,
}

/// A chain as written: its name, its `provider/id` steps, and how it falls back and reverts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainConfig {
    pub name: String,
    pub steps: Vec<String>,
    pub fallback_on: FallbackOn,
    pub revert: RevertPolicy,
}

/// A parsed `accounts.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountsFile {
    pub accounts: Vec<AccountRow>,
    pub chains: BTreeMap<String, ChainConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawAccount {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    credential_command: Vec<String>,
    #[serde(default)]
    credential_format: CredentialFormat,
    #[serde(default = "default_credential_ttl_secs")]
    credential_ttl_secs: u32,
    oauth_file: Option<String>,
    stored_key: Option<String>,
    key_env: Option<String>,
    #[serde(default)]
    usage_limit_tokens: Option<u64>,
    #[serde(default)]
    disabled_until: Option<RawDisabledUntil>,
    #[serde(default)]
    balance: bool,
    #[serde(default)]
    low_balance_usd: Option<f64>,
    #[serde(default)]
    low_usage_percent: Option<f64>,
}

/// `disabledUntil` as written: a unix-ms integer or an RFC 3339 date.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawDisabledUntil {
    Ms(i64),
    Rfc3339(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawChain {
    #[serde(default)]
    steps: Vec<String>,
    #[serde(default)]
    fallback_on: Option<String>,
    #[serde(default)]
    revert: Option<String>,
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    accounts: BTreeMap<String, RawAccount>,
    #[serde(default)]
    chains: BTreeMap<String, RawChain>,
}

/// Errors name the key path that is wrong, such as
/// `accounts[claude-max].credentialCommand` or `chains[default].steps[1]`.
pub fn parse(src: &str) -> Result<AccountsFile> {
    let raw: RawFile = toml::from_str(src).context("parsing accounts.toml")?;
    let accounts = raw
        .accounts
        .into_iter()
        .map(|(label, raw)| account_row(label, raw))
        .collect::<Result<Vec<_>>>()?;
    let chains = raw
        .chains
        .into_iter()
        .map(|(name, raw)| {
            let chain = chain_config(name.clone(), raw)?;
            Ok((name, chain))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    Ok(AccountsFile { accounts, chains })
}

fn account_row(label: String, raw: RawAccount) -> Result<AccountRow> {
    if raw.provider.is_empty() {
        bail!("accounts[{label}].provider must not be empty");
    }
    let account = match (
        raw.credential_command.is_empty(),
        raw.oauth_file,
        raw.stored_key,
        raw.key_env,
    ) {
        (false, None, None, None) => AccountCredential::Command {
            argv: raw.credential_command,
            format: raw.credential_format,
            ttl_secs: raw.credential_ttl_secs,
        },
        (true, Some(file), None, None) => {
            if file.is_empty() {
                bail!("accounts[{label}].oauthFile must not be empty");
            }
            AccountCredential::Oauth {
                store: PathBuf::from(file),
            }
        }
        (true, None, Some(account), None) => AccountCredential::Stored { account },
        (true, None, None, Some(var)) => {
            if var.is_empty() {
                bail!("accounts[{label}].keyEnv must not be empty");
            }
            AccountCredential::Env { var }
        }
        _ => bail!(
            "accounts[{label}] must set exactly one of accounts[{label}].credentialCommand, accounts[{label}].oauthFile, accounts[{label}].storedKey or accounts[{label}].keyEnv"
        ),
    };
    let disabled_until = match raw.disabled_until {
        None => None,
        Some(RawDisabledUntil::Ms(ms)) => {
            u64::try_from(ms).map_err(|_| {
                anyhow!("accounts[{label}].disabledUntil must be a unix-ms integer or an RFC 3339 date, not {ms}")
            })?;
            let at = chrono::DateTime::from_timestamp_millis(ms).ok_or_else(|| {
                anyhow!("accounts[{label}].disabledUntil is outside the range of a date, not {ms}")
            })?;
            Some(at.fixed_offset())
        }
        Some(RawDisabledUntil::Rfc3339(text)) => Some(
            chrono::DateTime::parse_from_rfc3339(&text).with_context(|| {
                format!(
                    "accounts[{label}].disabledUntil must be a unix-ms integer or an RFC 3339 date, not '{text}'"
                )
            })?,
        ),
    };
    Ok(AccountRow {
        label,
        provider: raw.provider,
        credential: account,
        usage_limit_tokens: raw.usage_limit_tokens,
        disabled_until,
        balance: raw.balance,
        low_balance_usd: raw.low_balance_usd,
        low_usage_percent: raw.low_usage_percent,
    })
}

fn chain_config(name: String, raw: RawChain) -> Result<ChainConfig> {
    if raw.steps.is_empty() {
        bail!("chains[{name}].steps must not be empty");
    }
    for (index, step) in raw.steps.iter().enumerate() {
        check_step(step).with_context(|| format!("chains[{name}].steps[{index}]"))?;
    }
    let fallback_on = match raw.fallback_on.as_deref() {
        None | Some("any") => FallbackOn::Any,
        Some("usage-limit") => FallbackOn::UsageLimit,
        Some("except-usage-limit") => FallbackOn::ExceptUsageLimit,
        Some(other) => bail!(
            "chains[{name}].fallbackOn must be any, usage-limit or except-usage-limit, not '{other}'"
        ),
    };
    let revert = match raw.revert.as_deref() {
        None | Some("cooldown-expiry") => RevertPolicy::CooldownExpiry,
        Some("never") => RevertPolicy::Never,
        Some(other) => {
            bail!("chains[{name}].revert must be cooldown-expiry or never, not '{other}'")
        }
    };
    Ok(ChainConfig {
        name,
        steps: raw.steps,
        fallback_on,
        revert,
    })
}

/// A step is `provider/id`, split on its first `/`, so an id may contain `/` itself.
fn check_step(step: &str) -> Result<()> {
    match step.split_once('/') {
        Some((provider, id)) if !provider.is_empty() && !id.is_empty() => Ok(()),
        _ => bail!("'{step}' is not provider/id"),
    }
}

/// The tokens each account has spent, by label. A clone is the same count, not a copy: a holder that
/// builds a route again hands it the old route's, so a usage limit still counts what was spent.
#[derive(Debug, Clone, Default)]
pub struct Spend(Arc<Mutex<BTreeMap<String, u64>>>);

impl Spend {
    fn tokens(&self) -> MutexGuard<'_, BTreeMap<String, u64>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whose cooling window a call sends under: a labeled account, or the one row of an account-less step.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Holder {
    Account(String),
    Row(String),
}

impl Holder {
    fn of(row: &ModelRow, account: Option<&AccountRow>) -> Holder {
        match account {
            Some(account) => Holder::Account(account.label.clone()),
            None => Holder::Row(row.model.key().to_string()),
        }
    }

    /// The holder as the daemon log names it.
    fn describe(&self) -> String {
        match self {
            Holder::Account(label) => format!("account {label}"),
            Holder::Row(key) => format!("model {key}"),
        }
    }
}

/// One holder's cooling window: its deadline, and the quota ladder's level.
#[derive(Debug, Clone, Default)]
struct Cooldown {
    /// Unix ms until which the holder is cooling.
    until: Option<u64>,
    /// Per model key, unix ms until which its calls wait: a 429's Retry-After. Other windows only skip.
    holds: BTreeMap<String, Option<u64>>,
    /// Escalation step of the quota ladder. A successful call resets it.
    level: u32,
    /// The last failure was a quota error that named no wait, so nothing says when the holder can
    /// take a call again: its window is only the ladder's guess.
    unstated_quota: bool,
    /// The stated waits too long to sit out, per model key; `None` covers the whole account.
    spent: BTreeMap<Option<String>, spent::Spent>,
}

/// The cooling windows of every account and account-less row in the process. A daemon runs all its
/// lanes in one process, so a 429 that one lane gets holds the account for each of them.
static COOLDOWNS: LazyLock<Mutex<BTreeMap<Holder, Cooldown>>> = LazyLock::new(Mutex::default);

fn cooldowns() -> MutexGuard<'static, BTreeMap<Holder, Cooldown>> {
    COOLDOWNS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The deadline of a holder's cooling window, when it has one.
fn cooling_until(holder: &Holder) -> Option<u64> {
    cooldowns().get(holder).and_then(|cooldown| cooldown.until)
}

/// Whether a Retry-After hold on the holder still keeps `model`'s calls waiting at `now_ms`.
fn hold_live(holder: &Holder, model: &str, now_ms: u64) -> bool {
    cooldowns()
        .get(holder)
        .and_then(|cooldown| cooldown.holds.get(model).copied().flatten())
        .is_some_and(|until| until > now_ms)
}

/// Opens or extends a holder's window to `duration_ms` after `now_ms`. A deadline only moves later. A
/// `held` model's calls on the holder also wait until then. The daemon log gets one line when a window
/// opens, so lanes that wait on it do not each log one.
fn open_window(
    holder: &Holder,
    cooldown: &mut Cooldown,
    now_ms: u64,
    duration_ms: u64,
    cause: &str,
    held: Option<String>,
) {
    if cooldown.until.is_none_or(|until| until <= now_ms) {
        eprintln!(
            "frank: {} cools for {duration_ms} ms after {cause}; every lane on it waits",
            holder.describe()
        );
    }
    let until = now_ms.saturating_add(duration_ms);
    extend(&mut cooldown.until, until);
    if let Some(model) = held {
        extend(cooldown.holds.entry(model).or_default(), until);
    }
}

/// What the route decided about its model or account, queued for the chat that keeps it.
#[derive(Debug, Clone)]
pub enum RouteEvent {
    /// The route moved to another step or account. `from_account` is the account it left.
    Moved {
        hop: RouteHop,
        from_account: Option<String>,
    },
    /// The route considered a move and stayed. `on` is the selector it stays on, `cause` says why.
    Stayed { on: String, cause: String },
}

/// What a failed call did to the route.
enum Advance {
    /// The call is sent again on the step or account the route now points at.
    Moved,
    /// The call is retried in place; no move was due.
    Retry,
    /// A move was considered and refused, for this reason.
    Refused(&'static str),
}

/// A route with no later step refused a move. True for every failure kind that reaches it (a refusal,
/// an unsupported request, a stall, a spent retry budget or a 429), so it claims neither that the call
/// stopped nor what to wait for. Logged as `model kept <model>: <cause>` in the daemon log, and shown as
/// a chat notice while the chat holds the warning sink.
const NO_NEXT_STEP: &str = "no later step on this route to fall back to";
const NOT_ADMITTED: &str = "fallbackOn does not admit it";

/// Whether `reply` stays in the history a later request carries. A lane that falls back moves to any later
/// step, at any provider; it returns to an earlier step only within the provider of such a reply. A failed, aborted or refused reply is never sent again, a `Pending` one is the text
/// a cut reply is continued from, and an empty one is retried.
pub fn is_kept_reply(reply: &AssistantMessage) -> bool {
    !matches!(
        reply.stop_reason,
        StopReason::Error | StopReason::Aborted | StopReason::Refusal | StopReason::Pending
    ) && !reply.content.is_empty()
}

/// The caller reports each failure to `advance`.
#[derive(Debug)]
pub struct Route {
    pub steps: Vec<RouteStep>,
    /// Whether a subscription login's row warning has been queued on this route. Set once, so a chat warns once.
    login_warned: bool,
    /// The account the user pinned, by label. Each step starts at its position, else at `rotation`.
    pin: Option<String>,
    /// Where an unpinned step starts among its accounts, modulo their count. A route that has not
    /// been `rotated` starts at the first account.
    rotation: usize,
    policy: CooldownPolicy,
    fallback_on: FallbackOn,
    revert: RevertPolicy,
    hop: usize,
    /// Index into the current step's accounts.
    account: usize,
    /// Consecutive 5xx, transport or timeout failures on the current step.
    failures: u32,
    moves: usize,
    skips: Vec<SkippedAccount>,
    /// What each account has spent. Kept by label, so a hop does not forget it. The cooling window
    /// is not here; see `COOLDOWNS`.
    spend: Spend,
    /// Accounts a credential refused: set by a non-retryable failure, cleared when the account is
    /// next used.
    auth_failed: BTreeSet<String>,
    /// Events queued since the chat last drained them. A call start does not clear it, so a whole
    /// run's events reach the session. No routing decision reads it.
    events: Vec<RouteEvent>,
    /// Whether events are queued at all. See `keep_events`.
    keep: bool,
    /// A drained event was a move. See `take_moved`.
    moved: bool,
    /// A refusal was already queued for the current model call.
    refusal_queued: bool,
    /// The held primary was already queued since the route left step 0.
    held_queued: bool,
    /// The relay failure the route stepped past on a relayed hop. See `relay_away`.
    relay_away: Option<(usize, String)>,
    /// The provider of a lane's last kept reply; a return to an earlier step is allowed only on it. See `bind`.
    bound: Option<String>,
    /// The longest Retry-After a route with nothing else to try waits for. See `limit_wait`.
    max_wait: Duration,
    /// The account whose payment mark has just ended, due one check: the walk starts at it again
    /// while it is available, so a funded sibling does not keep the route away from a top-up.
    check_after_spent: Option<String>,
}

impl Route {
    /// Claims the right to queue a subscription login's warning: true the first time, false after.
    pub fn claim_login_warning(&mut self) -> bool {
        !std::mem::replace(&mut self.login_warned, true)
    }

    /// Starts a route at the first step. `account` pins the starting account by label, and the label
    /// must name an account on at least one step.
    pub fn new(
        steps: Vec<RouteStep>,
        account: Option<&str>,
        policy: CooldownPolicy,
    ) -> Result<Route> {
        if steps.is_empty() {
            bail!("a route needs at least one step");
        }
        if let Some(label) = account {
            let found = steps
                .iter()
                .any(|step| step.accounts.iter().any(|row| row.label == label));
            if !found {
                let selectors: Vec<String> = steps
                    .iter()
                    .map(|step| step.row.model.key().to_string())
                    .collect();
                bail!(
                    "account '{label}' is on no step of the route; steps: {}",
                    selectors.join(", ")
                );
            }
        }
        let mut route = Route {
            steps,
            pin: account.map(str::to_owned),
            rotation: 0,
            policy,
            fallback_on: FallbackOn::default(),
            revert: RevertPolicy::default(),
            hop: 0,
            account: 0,
            failures: 0,
            moves: 0,
            skips: Vec::new(),
            spend: Spend::default(),
            auth_failed: BTreeSet::new(),
            events: Vec::new(),
            keep: false,
            moved: false,
            refusal_queued: false,
            held_queued: false,
            relay_away: None,
            bound: None,
            max_wait: Duration::from_millis(RetryPolicy::default().max_delay_ms),
            check_after_spent: None,
            login_warned: false,
        };
        route.account = route.start(0);
        Ok(route)
    }

    /// Starts every unpinned step at account `offset` of its list, wrapping, instead of the first.
    /// Routes that run side by side, such as a chat and its lanes, take different offsets so a burst
    /// does not open on one account. A pinned account still starts where it sits. This sets only the
    /// start: failures and cooldowns are the route's own, as before.
    pub fn rotated(mut self, offset: usize) -> Route {
        self.rotation = offset;
        self.account = self.start(self.hop);
        self
    }

    /// Counts this route's spend in `spend`, on top of what it already holds.
    pub fn with_spend(mut self, spend: Spend) -> Route {
        self.spend = spend;
        self
    }

    /// Starts the current step on the account labeled `label`, the one a session used last. It is a
    /// start, not a pin; a pinned route, or a label that is off or not on the step, is left as it is.
    /// A kept key account does not outrank a login that now comes before it on the step: the route
    /// starts on the first enabled login instead.
    pub fn start_on_account(&mut self, label: &str) {
        if self.pin.is_some() {
            return;
        }
        let accounts = &self.steps[self.hop].accounts;
        let now = frank_types::now_ms();
        if let Some(index) = accounts
            .iter()
            .position(|row| row.label == label)
            .filter(|&index| !accounts[index].is_disabled_at(now))
        {
            let earlier_login = accounts[..index]
                .iter()
                .position(|row| local_fallback::is_login(row) && !row.is_disabled_at(now));
            self.account = match earlier_login {
                Some(login) if !local_fallback::is_login(&accounts[index]) => login,
                _ => index,
            };
        }
    }

    /// Applies the chain's `fallbackOn` and `revert`. A route without a chain keeps the defaults.
    pub fn with_chain(mut self, chain: &ChainConfig) -> Route {
        self.fallback_on = chain.fallback_on;
        self.revert = chain.revert;
        self
    }

    /// Records `provider` as the provider of a lane's last kept reply without moving the route, so a live
    /// lane keeps the step it serves, even a new role primary. Only the resume `bind` moves it.
    pub fn keep(&mut self, provider: &str) {
        if self.steps.iter().any(|step| step.row.model.provider == provider) {
            self.bound = Some(provider.to_owned());
        }
    }

    /// Records `provider` as the provider of a lane's last kept reply: a return to an earlier step is then
    /// allowed only within it (`restore_primary`). A route with no step of `provider` belongs to a lane that
    /// was moved off it, and is left as it is. A route with a first step of `provider` at or before its
    /// current one stays where it is; a resumed route moves forward to that step.
    pub fn bind(&mut self, provider: &str) {
        let Some(hop) = self
            .steps
            .iter()
            .position(|step| step.row.model.provider == provider)
        else {
            return;
        };
        if self.bound.as_deref() != Some(provider) {
            self.bound = Some(provider.to_owned());
        }
        if hop <= self.hop {
            return;
        }
        self.hop = hop;
        self.account = self.start(hop);
        self.moves = 0;
        self.failures = 0;
    }

    /// Sets the longest Retry-After a route with nothing else to try waits for:
    /// `retry.maxAgentDelayMs`.
    pub fn limit_wait(&mut self, max_wait: Duration) {
        self.max_wait = max_wait;
    }

    fn allows(&self, hop: usize) -> bool {
        self.bound
            .as_deref()
            .is_none_or(|provider| self.steps[hop].row.model.provider == provider)
    }

    /// The first later step the route may take: any later step, at any provider.
    fn next_hop(&self) -> Option<usize> {
        (self.hop + 1 < self.steps.len()).then_some(self.hop + 1)
    }

    /// Settles a limit with no account or step left to take it, before the caller reads the
    /// failure. A wait longer than `max_wait` ends the call with the provider's own error and the
    /// time its limit ends. A relayed row states no time: the key holder cuts the wait to its own
    /// hold cap. A shorter one is waited out; a bound route retries a quota answer that names one
    /// as it does a rate limit.
    pub fn settle_limit(&mut self, failure: &mut ProviderError) {
        if !matches!(failure.code, FailureCode::Quota | FailureCode::RateLimited) {
            return;
        }
        let Some(wait) = failure.retry_after else {
            return;
        };
        let now = frank_types::now_ms();
        if self.moves + 1 < self.usable_from(now).0
            || (self.next_hop().is_some()
                && (self.fallback_on.admits(failure) || self.spent_by_429(now)))
        {
            return;
        }
        if wait <= self.max_wait {
            if self.bound.is_some() {
                failure.code = FailureCode::RateLimited;
            }
        } else if !self.other_account_soon(now) {
            // Recorded first: a final failure opens no window for the other lanes.
            self.record_failure(failure, now);
            failure.no_retry = true;
            let row = &self.steps[self.hop].row;
            let until = u64::try_from(wait.as_millis())
                .ok()
                .and_then(|wait| i64::try_from(now.saturating_add(wait)).ok())
                .and_then(chrono::DateTime::from_timestamp_millis)
                .filter(|_| row.relay.is_none());
            if let Some(until) = until {
                let provider = &row.model.provider;
                let until = until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                failure.message = format!(
                    "{}; provider {provider} limit ends at {until}",
                    failure.message
                );
            }
        }
    }

    /// Whether another account of the step that a 429 limited is free again within `max_wait`: its
    /// cooling window or its hold on the model ends by then, and neither its usage limit, a refused
    /// login, a spent mark nor a quota error that named no wait keeps it out.
    fn other_account_soon(&self, now_ms: u64) -> bool {
        let step = &self.steps[self.hop];
        let model = step.row.model.key().to_string();
        let latest =
            now_ms.saturating_add(u64::try_from(self.max_wait.as_millis()).unwrap_or(u64::MAX));
        step.accounts.iter().enumerate().any(|(index, row)| {
            index != self.account
                && !row.is_disabled_at(latest)
                && self.barred(row).is_none()
                && self.spent_until(self.hop, row, latest).is_none()
                && cooldowns()
                    .get(&Holder::Account(row.label.clone()))
                    .is_none_or(|cooldown| {
                        // The window may outlast `latest` while the model's own hold does not.
                        !cooldown.unstated_quota
                            && (cooldown.until.is_none_or(|until| until <= latest)
                                || cooldown
                                    .holds
                                    .get(&model)
                                    .copied()
                                    .flatten()
                                    .is_some_and(|until| until <= latest))
                    })
        })
    }

    /// How long until the first Retry-After hold on the current step's accounts ends.
    pub fn recovers_in(&self, now_ms: u64) -> Option<Duration> {
        let step = &self.steps[self.hop];
        let model = step.row.model.key().to_string();
        let shared = cooldowns();
        let left = |holder: Holder| -> Option<Duration> {
            let held = (*shared.get(&holder)?.holds.get(&model)?)?;
            (held > now_ms).then(|| Duration::from_millis(held - now_ms))
        };
        if step.accounts.is_empty() {
            return left(Holder::of(&step.row, None));
        }
        step.accounts
            .iter()
            .filter(|row| !row.is_disabled_at(now_ms))
            .filter_map(|row| left(Holder::Account(row.label.clone())))
            .min()
    }

    /// The row of the current step, and the account it draws from. `None` when the step has no
    /// accounts.
    pub fn current(&self) -> (&ModelRow, Option<&AccountRow>) {
        let step = &self.steps[self.hop];
        (&step.row, step.accounts.get(self.account))
    }

    /// The index of the current step.
    pub fn hop(&self) -> usize {
        self.hop
    }

    /// The relay failure the route stepped past, only while `self.hop` is later than the relayed hop.
    pub fn relay_away(&self) -> Option<&str> {
        self.relay_away
            .as_ref()
            .filter(|(hop, _)| *hop < self.hop)
            .map(|(_, message)| message.as_str())
    }

    /// Queues events from now on. Off by default: a relay or proxy route is long-lived and nothing
    /// drains it.
    pub fn keep_events(&mut self) {
        self.keep = true;
    }

    /// Drains the queued events, oldest first.
    pub fn take_events(&mut self) -> Vec<RouteEvent> {
        let events = std::mem::take(&mut self.events);
        self.moved |= events
            .iter()
            .any(|event| matches!(event, RouteEvent::Moved { .. }));
        events
    }

    /// Whether `take_events` drained a move since the last call of this.
    pub fn take_moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }

    /// The accounts the last pick passed over, and why: every unavailable account, plus the account
    /// the call uses when it was itself unavailable and no account was better.
    pub fn skips(&self) -> &[SkippedAccount] {
        &self.skips
    }

    /// Moves past a failed call at the current clock. See `advance_at`.
    pub fn advance(&mut self, failure: &ProviderError, retries_spent: bool) -> bool {
        self.advance_at(failure, retries_spent, frank_types::now_ms())
    }

    /// Reads the credential of the account `current()` names, for a call that makes one request and
    /// does not walk the route. A login that cannot yield a credential (refused: a keychain with no
    /// login, or an expired one) moves the route to the step's next account, as a call does, so the
    /// saved key behind it is read. Any other failure, or a refusal with no account left, is returned.
    pub async fn settle_credential(&mut self) -> Result<()> {
        if self.steps[self.hop].accounts.len() < 2 {
            return Ok(());
        }
        loop {
            let (row, account) = self.current();
            let Err(error) = crate::credentials::api_key_for(row, account).await else {
                return Ok(());
            };
            let Some(failure) = error.downcast_ref::<ProviderError>() else {
                return Err(error);
            };
            if failure.code != FailureCode::CredentialRefused || !self.advance(failure, false) {
                return Err(error);
            }
        }
    }

    /// A relayed call's provider error on `used`, the account label the call streamed under (`None`
    /// for an account-less row): the failure is charged to that holder, and the shared route advances
    /// only while it still points at it. The route re-picks an open account before the call is sent
    /// again, and returns `false` when every account is cooling or unavailable.
    pub fn advance_used(
        &mut self,
        used: Option<&str>,
        failure: &ProviderError,
        retries_spent: bool,
    ) -> bool {
        let now = frank_types::now_ms();
        let holder = match used {
            Some(label) => Holder::Account(label.to_owned()),
            None => Holder::Row(self.steps[self.hop].row.model.key().to_string()),
        };
        if holder != self.current_holder() {
            self.record_failure_on(holder, failure, now);
            return false;
        }
        if !self.advance_at(failure, retries_spent, now) {
            return false;
        }
        self.repick();
        self.current_open(frank_types::now_ms())
    }

    /// The step's accounts the operator has not disabled at `now_ms`: how many there are, and the
    /// index after the current one, wrapping. A disabled account takes no request, so a step move
    /// never lands on one and `moves` counts only the accounts a call can reach.
    fn usable_from(&self, now_ms: u64) -> (usize, usize) {
        let accounts = &self.steps[self.hop].accounts;
        let usable: Vec<usize> = (0..accounts.len())
            .filter(|&index| !accounts[index].is_disabled_at(now_ms))
            .collect();
        let next = usable
            .iter()
            .copied()
            .find(|&index| index > self.account)
            .or_else(|| usable.first().copied())
            .unwrap_or(self.account);
        (usable.len(), next)
    }

    /// Moves past a failed call. Returns `true` when the call should be sent again, and `false` when
    /// the failure is final: a response that refused the retry (`x-should-retry: false`), a status that is not retryable and not a quota error (a refused login,
    /// `CredentialRefused`, moves on to the step's next untried account, when there is one; a 400 that refuses a request parameter,
    /// `UnsupportedRequest`, or a model refusal, `Refused`, moves on to the next step), or no account or
    /// step left, or a step change that `fallbackOn` does not admit. A quota error is never retried,
    /// and a 429 on the step's last untried account would spend the whole retry-after wait on the
    /// only account a fallback step could have served, so on a step's last untried account both
    /// move to the next step at once, without waiting for `retries_spent`. Otherwise `retries_spent` says the retries on the current account are used
    /// up, which lets the route move to the next step. `moves` counts the accounts a call can reach that were stepped past on this step in the current call; an account the operator disabled is never walked onto, so it is neither counted nor sent a request.
    /// The failure is recorded on the current account before any of this is decided.
    /// A transport failure never moves to another account of the step: they all share its endpoint.
    /// When it moves the route off a step with accounts, that step is held for `transient_ms`.
    /// A 429 that `fallbackOn` lets leave the step also skips that walk when no account of the step can
    /// take a call and one is inside a named wait, so the route moves to the next step at once.
    pub fn advance_at(
        &mut self,
        failure: &ProviderError,
        retries_spent: bool,
        now_ms: u64,
    ) -> bool {
        let from_hop = self.hop;
        let from_account = self.current_label();
        let advance = self.step_past(failure, retries_spent, now_ms);
        if self.hop != from_hop && self.steps[from_hop].row.relay.is_some() {
            self.relay_away = (failure.code == FailureCode::Transport)
                .then(|| (from_hop, failure.message.clone()));
        }
        if self.keep {
            self.queue_advance(&advance, failure, from_hop, from_account);
        }
        matches!(advance, Advance::Moved)
    }

    /// Queues the move a failed call made from `from_hop` and `from_account`, or the first refused
    /// move of the model call.
    fn queue_advance(
        &mut self,
        advance: &Advance,
        failure: &ProviderError,
        from_hop: usize,
        from_account: Option<String>,
    ) {
        let account = self.current_label();
        if self.hop != from_hop || account != from_account {
            self.events.push(RouteEvent::Moved {
                hop: RouteHop {
                    from: self.steps[from_hop].row.clone(),
                    cause: format!("{:?}: {}", failure.code, failure.message),
                    to: self.steps[self.hop].row.clone(),
                    hop: self.hop,
                    account,
                    skipped: Vec::new(),
                },
                from_account,
            });
        } else if let Advance::Refused(reason) = advance
            && !self.refusal_queued
        {
            self.refusal_queued = true;
            self.events.push(RouteEvent::Stayed {
                on: self.steps[self.hop].row.model.key().to_string(),
                cause: format!("{reason}: {:?}: {}", failure.code, failure.message),
            });
        }
    }

    /// The decision and state change of `advance_at`.
    fn step_past(&mut self, failure: &ProviderError, retries_spent: bool, now_ms: u64) -> Advance {
        self.record_failure(failure, now_ms);
        // A provider that sent `x-should-retry: false` refused the request on every route, quota included.
        if failure.no_retry {
            return Advance::Refused("the provider refused a retry");
        }
        let (accounts, next) = self.usable_from(now_ms);
        if failure.code == FailureCode::CredentialRefused && self.moves + 1 < accounts {
            if let Some(account) = self.current_label() {
                self.skips.push(SkippedAccount {
                    account,
                    reason: SkipReason::AuthFailed,
                });
            }
            self.moves += 1;
            self.account = next;
            return Advance::Moved;
        }
        // The model refused this request, so every account of the step refuses it too: the route
        // moves to the next step at once, without an account move or a retry.
        if matches!(
            failure.code,
            FailureCode::UnsupportedRequest | FailureCode::Refused
        ) {
            if let Some(hop) = self.next_hop()
                && self.fallback_on.admits(failure)
            {
                self.hop = hop;
                self.moves = 0;
                self.failures = 0;
                self.account = self.start(self.hop);
                return Advance::Moved;
            }
            return Advance::Refused(self.step_refusal());
        }
        // A reply that showed no first token within `firstTokenTimeoutMs` is not sent to the same
        // model again: the model stalled, so the route moves to its next step at once.
        if failure.code == FailureCode::FirstTokenTimeout {
            if let Some(hop) = self.next_hop()
                && self.fallback_on.admits(failure)
            {
                self.hop = hop;
                self.moves = 0;
                self.failures = 0;
                self.account = self.start(self.hop);
                return Advance::Moved;
            }
            self.record_exhausted();
            return Advance::Refused(self.step_refusal());
        }
        if !(failure.is_retryable() || failure.code == FailureCode::Quota) {
            return Advance::Refused("the error is not one a move answers");
        }
        if failure.code != FailureCode::Transport
            && self.moves + 1 < accounts
            && !self.step_spent(now_ms)
            && !self.leaves_held_step(failure, now_ms)
        {
            self.moves += 1;
            self.account = next;
            return Advance::Moved;
        }
        if matches!(
            failure.code,
            FailureCode::Server | FailureCode::Transport | FailureCode::Timeout
        ) {
            self.failures += 1;
        }
        let next = self.next_hop();
        let may_move = retries_spent
            || failure.code == FailureCode::Quota
            || failure.code == FailureCode::RateLimited
            || (next.is_some()
                && matches!(
                    failure.code,
                    FailureCode::Server | FailureCode::Transport | FailureCode::Timeout
                )
                && self.policy.fallback_after > 0
                && self.failures >= self.policy.fallback_after);
        if may_move && let Some(hop) = next {
            if !self.fallback_on.admits(failure) && !self.spent_by_429(now_ms) {
                return Advance::Refused(NOT_ADMITTED);
            }
            // Without this hold the next call returns here: a drop cools none of the step's accounts.
            let left = &self.steps[self.hop];
            if failure.code == FailureCode::Transport && !left.accounts.is_empty() {
                let until = now_ms.saturating_add(self.policy.transient_ms);
                let holder = Holder::of(&left.row, None);
                extend(&mut cooldowns().entry(holder).or_default().until, until);
            }
            self.hop = hop;
            self.moves = 0;
            self.failures = 0;
            self.account = self.start(self.hop);
            return Advance::Moved;
        }
        if may_move {
            self.record_exhausted();
            return Advance::Refused(self.step_refusal());
        }
        Advance::Retry
    }

    /// Whether a 429 leaves the step without walking the rest of its accounts: a later step is open to
    /// it, no account of the step can take a call at `now_ms`, and one is inside a named wait. A walk
    /// would send it a request inside that wait, since `send_wait` does not hold such a call back.
    fn leaves_held_step(&self, failure: &ProviderError, now_ms: u64) -> bool {
        let step = &self.steps[self.hop];
        let model = step.row.model.key().to_string();
        failure.code == FailureCode::RateLimited
            && self.hop + 1 < self.steps.len()
            && self.fallback_on != FallbackOn::UsageLimit
            && self.fallback_on.admits(failure)
            && step
                .accounts
                .iter()
                .all(|row| self.unavailable(self.hop, row, now_ms).is_some())
            && step
                .accounts
                .iter()
                .any(|row| hold_live(&Holder::Account(row.label.clone()), &model, now_ms))
    }

    /// Why a failure that goes straight to the next step stayed.
    fn step_refusal(&self) -> &'static str {
        if self.next_hop().is_some() {
            NOT_ADMITTED
        } else {
            NO_NEXT_STEP
        }
    }

    /// Records the usage of a successful call on `account`, which drew on `row`. A success counts the
    /// account's spend. It ends the holder's window only when that window has already run out, and resets
    /// the quota ladder then. The call may have been sent before a 429 opened the window, so a success never
    /// shortens a window another lane opened. An account-less call (`None`) is held under its row.
    pub fn record_usage(&mut self, usage: &Usage, row: &ModelRow, account: Option<&AccountRow>) {
        if let Some(account) = account {
            let tokens = usage
                .input
                .unwrap_or(0)
                .saturating_add(usage.output.unwrap_or(0));
            let mut spend = self.spend.tokens();
            let spent = spend.entry(account.label.clone()).or_default();
            *spent = spent.saturating_add(tokens);
        }
        let holder = Holder::of(row, account);
        let mut shared = cooldowns();
        let cooldown = shared.entry(holder).or_default();
        if cooldown
            .until
            .is_none_or(|until| until <= frank_types::now_ms())
        {
            clear_window(cooldown);
        }
    }

    /// Starts one model call at the current clock. See `begin_call_at`.
    pub fn begin_call(&mut self) {
        self.begin_call_at(frank_types::now_ms());
    }

    /// Starts one model call at `now_ms`: resets the step walk, applies `revert`, and picks the
    /// account the call uses. See `repick_at` for the pick.
    pub fn begin_call_at(&mut self, now_ms: u64) {
        self.moves = 0;
        self.failures = 0;
        self.refusal_queued = false;
        self.restore_primary(now_ms);
        self.repick_at(now_ms);
    }

    /// Re-picks the account for a retry inside the current call, at the current clock.
    pub fn repick(&mut self) {
        self.repick_at(frank_types::now_ms());
    }

    /// Re-picks the account at `now_ms` without resetting the step walk (`moves`) or applying
    /// `revert`, so a retry inside one call keeps walking the step. The current account is kept while
    /// it is available, so a session stays on its account. Otherwise the walk continues from it in
    /// round-robin order. With usage limits on the step, the available account with the most headroom
    /// wins instead, ties on walk order. When no account is available, the one whose cooldown ends
    /// first is used, or the current account when none is available. A disabled account is never
    /// used: the choice is made among the others. Every unavailable account is recorded in `skips`,
    /// the used one included when it was unavailable.
    pub fn repick_at(&mut self, now_ms: u64) {
        self.skips.clear();
        let count = self.steps[self.hop].accounts.len();
        if count == 0 {
            return;
        }
        let accounts = &self.steps[self.hop].accounts;
        if let Some(label) = self.check_after_spent.clone()
            && let Some(index) = accounts.iter().position(|row| row.label == label)
            && self.unavailable(self.hop, &accounts[index], now_ms).is_none()
        {
            self.account = index;
            self.check_after_spent = None;
        }
        let walk: Vec<(usize, Option<SkipReason>)> = (0..count)
            .map(|offset| {
                let index = (self.account + offset) % count;
                (index, self.unavailable(self.hop, &accounts[index], now_ms))
            })
            .collect();
        // route_for_rows never builds a step whose accounts are all disabled, so `open` is not empty.
        let open: Vec<(usize, Option<SkipReason>)> = walk
            .iter()
            .copied()
            .filter(|(_, reason)| *reason != Some(SkipReason::Disabled))
            .collect();
        let headroom_mode = accounts.iter().any(|row| row.usage_limit_tokens.is_some());
        let chosen = if headroom_mode {
            self.most_headroom(&open, accounts)
        } else {
            open.iter()
                .find(|(_, reason)| reason.is_none())
                .map(|(index, _)| *index)
        }
        .or_else(|| self.soonest_cooling(&open, accounts, now_ms));
        let used = chosen
            .or_else(|| open.first().map(|(index, _)| *index))
            .unwrap_or(self.account);
        self.account = used;
        self.auth_failed.remove(&accounts[used].label);
        for &(index, reason) in &walk {
            if let Some(reason) = reason {
                self.skips.push(SkippedAccount {
                    account: accounts[index].label.clone(),
                    reason,
                });
            }
        }
        if self.keep {
            let (previous, reason) = walk[0];
            self.queue_pick(previous, reason, used);
        }
    }

    /// Settles the queue on a pick that went from account `previous` to `used`. A queued move to
    /// this step takes the account and skips of the pick that serves it, and is dropped when the
    /// pick is back on the account it started from. A pick that changes the account with no such
    /// move queues its own.
    fn queue_pick(&mut self, previous: usize, reason: Option<SkipReason>, used: usize) {
        let step = &self.steps[self.hop];
        let label = &step.accounts[used].label;
        match self.events.last_mut() {
            Some(RouteEvent::Moved { hop, from_account }) if hop.hop == self.hop => {
                if hop.from.model.key() == step.row.model.key()
                    && from_account.as_ref() == Some(label)
                {
                    self.events.pop();
                } else {
                    hop.account = Some(label.clone());
                    hop.skipped = self.skips.clone();
                }
            }
            _ if previous != used => {
                let left = &step.accounts[previous].label;
                let cause = match reason {
                    Some(reason) => format!("{left} passed over: {reason:?}"),
                    None => format!("more headroom left on {label}"),
                };
                self.events.push(RouteEvent::Moved {
                    hop: RouteHop {
                        from: step.row.clone(),
                        cause,
                        to: step.row.clone(),
                        hop: self.hop,
                        account: Some(label.clone()),
                        skipped: self.skips.clone(),
                    },
                    from_account: Some(left.clone()),
                });
            }
            _ => {}
        }
    }

    /// The account a step starts at: the pinned one, else the rotation's, skipping any account the
    /// operator has disabled. Every reader of `current` before a call sees this start, so it cannot
    /// name a disabled account.
    fn start(&self, hop: usize) -> usize {
        let accounts = &self.steps[hop].accounts;
        let now = frank_types::now_ms();
        if let Some(index) = self
            .pin
            .as_deref()
            .and_then(|label| accounts.iter().position(|row| row.label == label))
            .filter(|&index| !accounts[index].is_disabled_at(now))
        {
            return index;
        }
        // A ranked step rotates over its stored logins only (`logins`): a lane starts on a stored login
        // while one exists. The keychain login and the saved key follow them, so the walk reaches them after
        // a refused login; with no stored login, the rotation covers the keychain alone.
        let count = match self.steps[hop].logins {
            0 => accounts.len(),
            logins => logins,
        };
        let base = self.rotation.checked_rem(count).unwrap_or(0);
        (0..count)
            .map(|offset| (base + offset) % count)
            .find(|&index| !accounts[index].is_disabled_at(now))
            .unwrap_or(base)
    }

    fn current_label(&self) -> Option<String> {
        self.steps[self.hop]
            .accounts
            .get(self.account)
            .map(|row| row.label.clone())
    }

    /// The holder the current account, or the current account-less row, cools under.
    fn current_holder(&self) -> Holder {
        let step = &self.steps[self.hop];
        Holder::of(&step.row, step.accounts.get(self.account))
    }

    /// How long a call on the current account waits before it is sent: the rest of the Retry-After hold a
    /// 429 opened for it. A route with a later step moves on at once when `fallbackOn` admits a 429, as
    /// `advance_at` does, so such a call does not sit out a hold while a fallback step is open. A
    /// route that stays on its step waits. `None` when the call may go now, or when the hold is longer
    /// than `max_wait`: the provider is asked, and `settle_limit` ends the call if it still refuses. It is
    /// `None` too when the account is spent past the hold, so waiting sends nothing.
    pub fn send_wait(&self, now_ms: u64) -> Option<Duration> {
        if self.next_hop().is_some() && self.fallback_on != FallbackOn::UsageLimit {
            return None;
        }
        let model = self.steps[self.hop].row.model.key().to_string();
        let held = (*cooldowns().get(&self.current_holder())?.holds.get(&model)?)?;
        let account = self.steps[self.hop].accounts.get(self.account);
        if account.is_some_and(|row| {
            self.spent_until(self.hop, row, now_ms)
                .is_some_and(|until| until > held)
        }) {
            return None;
        }
        (held > now_ms)
            .then(|| Duration::from_millis(held - now_ms))
            .filter(|wait| *wait <= self.max_wait)
    }

    fn spent(&self, label: &str) -> u64 {
        self.spend.tokens().get(label).copied().unwrap_or(0)
    }

    /// Tokens the account can still take. An account with no cap has unlimited headroom.
    fn headroom(&self, row: &AccountRow) -> u64 {
        match row.usage_limit_tokens {
            None => u64::MAX,
            Some(limit) => limit.saturating_sub(self.spent(&row.label)),
        }
    }

    /// Why the account cannot take a call of step `hop` at `now_ms`, or `None` when it can.
    fn unavailable(&self, hop: usize, row: &AccountRow, now_ms: u64) -> Option<SkipReason> {
        if row.is_disabled_at(now_ms) {
            return Some(SkipReason::Disabled);
        }
        if cooling_until(&Holder::Account(row.label.clone())).is_some_and(|until| until > now_ms)
            || self.spent_until(hop, row, now_ms).is_some()
        {
            return Some(SkipReason::Cooling);
        }
        self.barred(row)
    }

    /// Why the account cannot take a call however its cooling window stands: its usage limit is
    /// spent, or its login was refused.
    fn barred(&self, row: &AccountRow) -> Option<SkipReason> {
        if row
            .usage_limit_tokens
            .is_some_and(|limit| self.spent(&row.label) >= limit)
        {
            return Some(SkipReason::QuotaExhausted);
        }
        if self.auth_failed.contains(&row.label) {
            return Some(SkipReason::AuthFailed);
        }
        None
    }

    /// Whether the current step's account at `self.account` can take a call at `now_ms`, or for an
    /// account-less step whether the row holder is not cooling.
    fn current_open(&self, now_ms: u64) -> bool {
        let step = &self.steps[self.hop];
        match step.accounts.get(self.account) {
            Some(row) => self.unavailable(self.hop, row, now_ms).is_none(),
            None => {
                !cooling_until(&Holder::of(&step.row, None)).is_some_and(|until| until > now_ms)
            }
        }
    }

    fn most_headroom(
        &self,
        walk: &[(usize, Option<SkipReason>)],
        accounts: &[AccountRow],
    ) -> Option<usize> {
        let mut best: Option<(u64, usize)> = None;
        for &(index, reason) in walk {
            if reason.is_some() {
                continue;
            }
            let headroom = self.headroom(&accounts[index]);
            match best {
                Some((top, _)) if top >= headroom => {}
                _ => best = Some((headroom, index)),
            }
        }
        best.map(|(_, index)| index)
    }

    /// When every account on the step is cooling, one outside a spent mark is used first, then the one
    /// whose window ends first. Ties keep walk order.
    fn soonest_cooling(
        &self,
        walk: &[(usize, Option<SkipReason>)],
        accounts: &[AccountRow],
        now_ms: u64,
    ) -> Option<usize> {
        if !walk
            .iter()
            .all(|(_, reason)| *reason == Some(SkipReason::Cooling))
        {
            return None;
        }
        walk.iter().map(|&(index, _)| index).min_by_key(|&index| {
            let row = &accounts[index];
            (
                self.spent_until(self.hop, row, now_ms),
                cooling_until(&Holder::Account(row.label.clone())),
            )
        })
    }

    /// With `revert = cooldown-expiry`, a route that fell back returns to the primary step as soon
    /// as one of its accounts can take a call again and no dropped connection holds the step.
    fn restore_primary(&mut self, now_ms: u64) {
        if self.hop == 0 || self.revert != RevertPolicy::CooldownExpiry || !self.allows(0) {
            return;
        }
        let primary = &self.steps[0].accounts;
        let open = if self.policy.retry_primary_each_request {
            // Only a live Retry-After hold or spent mark on step 0's model keeps the route off it.
            // The retry branch intentionally bypasses `unavailable()` (quota/usage/auth), keeping only the Retry-After hold, the spent mark and disabled checks.
            // It runs at `begin_call_at` before `repick_at`, which does not apply `revert`, so intra-call retries keep walking.
            let model = self.steps[0].row.model.key().to_string();
            let held = |holder: Holder| hold_live(&holder, &model, now_ms);
            if primary.is_empty() {
                !held(Holder::of(&self.steps[0].row, None))
            } else {
                primary.iter().any(|row| {
                    !row.is_disabled_at(now_ms)
                        && !held(Holder::Account(row.label.clone()))
                        && self.spent_until(0, row, now_ms).is_none()
                })
            }
        } else {
            // The row's window: an account-less primary's cooldown, else the hold dropped
            // connections put on the step.
            !cooling_until(&Holder::of(&self.steps[0].row, None))
                .is_some_and(|until| until > now_ms)
                && (primary.is_empty()
                    || primary
                        .iter()
                        .any(|row| self.unavailable(0, row, now_ms).is_none()))
        };
        if open {
            let from_hop = self.hop;
            let from_account = self.current_label();
            self.hop = 0;
            self.account = self.start(0);
            self.moves = 0;
            self.failures = 0;
            self.held_queued = false;
            if self.keep {
                let to = self.steps[0].row.clone();
                self.events.push(RouteEvent::Moved {
                    hop: RouteHop {
                        from: self.steps[from_hop].row.clone(),
                        cause: format!("restored: {} cooldown ended", to.model.key()),
                        to,
                        hop: 0,
                        account: self.current_label(),
                        skipped: Vec::new(),
                    },
                    from_account,
                });
            }
        } else if self.keep && !self.held_queued {
            self.held_queued = true;
            self.events.push(RouteEvent::Stayed {
                on: self.steps[self.hop].row.model.key().to_string(),
                cause: self.held_cause(now_ms),
            });
        }
    }

    /// Why `restore_primary` found step 0 not open at `now_ms`.
    fn held_cause(&self, now_ms: u64) -> String {
        let primary = &self.steps[0];
        let hold = self.policy.retry_primary_each_request;
        let model = primary.row.model.key();
        let mut accounts = primary.accounts.iter();
        // An account is free, so only the step's own hold keeps the route off it.
        if !hold && accounts.any(|row| self.unavailable(0, row, now_ms).is_none()) {
            return format!("primary {model} still held: dropped connections");
        }
        let reasons: Vec<String> = primary
            .accounts
            .iter()
            .map(|row| match self.unavailable(0, row, now_ms) {
                Some(SkipReason::Disabled) => format!("{} {:?}", row.label, SkipReason::Disabled),
                _ if hold => format!("{} Retry-After hold", row.label),
                Some(reason) => format!("{} {reason:?}", row.label),
                None => row.label.clone(),
            })
            .collect();
        let reasons = match (reasons.is_empty(), hold) {
            (false, _) => reasons.join(", "),
            (true, true) => "Retry-After hold".to_string(),
            (true, false) => "cooling".to_string(),
        };
        format!("primary {model} still held: {reasons}")
    }

    fn record_failure(&mut self, failure: &ProviderError, now_ms: u64) {
        self.record_failure_on(self.current_holder(), failure, now_ms);
    }

    fn record_failure_on(&mut self, holder: Holder, failure: &ProviderError, now_ms: u64) {
        let policy = self.policy;
        if self.record_spent(&holder, failure, now_ms) {
            return;
        }
        // Set before a quota error inside a still-open window returns early.
        cooldowns()
            .entry(holder.clone())
            .or_default()
            .unstated_quota = failure.code == FailureCode::Quota
            && failure.retry_after.is_none_or(|wait| wait.is_zero());
        if failure.code == FailureCode::Quota {
            let mut shared = cooldowns();
            let cooldown = shared.entry(holder.clone()).or_default();
            // A failure inside a still-open quota window reuses that window and does not escalate.
            if cooldown.until.is_some_and(|until| until > now_ms) {
                return;
            }
            let cap = if failure.retry_after.is_some_and(|wait| wait > self.max_wait) {
                // The spent mark already holds this account; capping the window too lets a top-up
                // be checked within `max_wait` when no revival probe is registered.
                u64::try_from(self.max_wait.as_millis()).unwrap_or(u64::MAX)
            } else {
                policy.quota_max_ms
            };
            let duration = match failure.retry_after.filter(|wait| !wait.is_zero()) {
                Some(wait) => u64::try_from(wait.as_millis())
                    .unwrap_or(u64::MAX)
                    .min(cap),
                None => {
                    let (duration, level) = next_quota_cooldown(cooldown.level, policy);
                    cooldown.level = level;
                    duration
                }
            };
            open_window(&holder, cooldown, now_ms, duration, "a quota error", None);
        } else if failure.code == FailureCode::FirstTokenTimeout {
            // A model that stalled before its first token cools the holder the way any transient
            // provider failure does, and the route record keeps the cause.
            let mut shared = cooldowns();
            open_window(
                &holder,
                shared.entry(holder.clone()).or_default(),
                now_ms,
                policy.transient_ms,
                "first_token_timeout",
                None,
            );
        } else if failure.is_retryable() {
            // A dropped connection says nothing about the account; an account-less row, such as a
            // relayed one, is still held. `step_past` holds a step with accounts when it leaves it.
            if failure.code == FailureCode::Transport && matches!(holder, Holder::Account(_)) {
                return;
            }
            // A 429's Retry-After is how long its model is busy on the account: it holds that model's calls.
            let (duration, cause, held) = match (failure.code, failure.retry_after) {
                (FailureCode::RateLimited, Some(wait)) => (
                    u64::try_from(wait.as_millis())
                        .unwrap_or(u64::MAX)
                        .min(policy.max_ms),
                    "a 429",
                    Some(self.steps[self.hop].row.model.key().to_string()),
                ),
                _ => (policy.transient_ms, "a transient failure", None),
            };
            let mut shared = cooldowns();
            open_window(
                &holder,
                shared.entry(holder.clone()).or_default(),
                now_ms,
                duration,
                cause,
                held,
            );
        } else if let Holder::Account(label) = &holder
            && failure.code != FailureCode::ContextWindowExceeded
            && credential_failure(failure)
        {
            // A request over the window says nothing about the account's credentials. A malformed
            // request (a body-level 400) is not a refused credential, so it does not retire the account.
            self.auth_failed.insert(label.clone());
        }
    }

    /// Records the account the call used as exhausted: nothing is left to try on this step and no
    /// next step is due. This is the only producer of `SkipReason::Exhausted`.
    fn record_exhausted(&mut self) {
        if let Some(account) = self.current_label() {
            self.skips.push(SkippedAccount {
                account,
                reason: SkipReason::Exhausted,
            });
        }
    }
}
