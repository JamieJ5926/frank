//! The accounts a provider said are spent until a stated time. No call is sent to one: every send
//! asks [`refusal`] first, whichever route or caller picked the account. The one exception is
//! `stream::probe`, which asks whether the account works again.

use std::time::{Duration, SystemTime};

use frank_types::FailureCode;

use crate::catalog::ModelRow;
use crate::credentials;
use crate::retry::ProviderError;

use super::{AccountCredential, AccountRow, FallbackOn, Holder, Route, cooldowns};

/// One stated wait that is too long to sit out.
#[derive(Debug, Clone)]
pub(super) struct Spent {
    /// Unix ms until which nothing is sent: the stated time, capped at `retry.maxAgentDelayMs`.
    until: u64,
    /// Unix ms the provider named, for the message the user reads.
    stated: u64,
    code: FailureCode,
    /// The credential the refused call used. A new sign-in or key ends the mark.
    login: LoginStamp,
    message: String,
}

/// The write time of the account's login file, or the digest of the key its credential last gave.
type LoginStamp = (Option<SystemTime>, Option<[u8; 32]>);

/// What tells the holder's credential from the one before it.
fn login_stamp(holder: &Holder, account: Option<&AccountRow>) -> LoginStamp {
    let path = match account.map(|row| &row.credential) {
        Some(AccountCredential::Oauth { store }) => store,
        Some(AccountCredential::LoginFile { path }) => path,
        Some(
            AccountCredential::Command { .. }
            | AccountCredential::Stored { .. }
            | AccountCredential::Env { .. },
        )
        | None => {
            let name = match holder {
                Holder::Account(name) | Holder::Row(name) => name,
            };
            return (None, credentials::key_digest(name));
        }
    };
    let written = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok();
    (written, None)
}

/// The key `row`'s mark is kept under on its holder. A relayed row and this machine's own row of the
/// same model send with different credentials, so a refusal of one does not mark the other.
fn spent_key(row: &ModelRow) -> String {
    let via = if row.relay.is_some() { " relayed" } else { "" };
    format!("{}{via}", row.model.key())
}

/// The live mark that covers `model` on the holder: the account's (a quota error) or the model's (a 429).
fn live(holder: &Holder, account: Option<&AccountRow>, model: &str, now_ms: u64) -> Option<Spent> {
    let keys = [None, Some(model.to_owned())];
    let found = {
        let shared = cooldowns();
        let marks = &shared.get(holder)?.spent;
        keys.iter()
            .filter_map(|key| marks.get(key))
            .filter(|mark| mark.until > now_ms)
            .max_by_key(|mark| mark.until)
            .cloned()
    };
    let mark = found?;
    (mark.login == login_stamp(holder, account)).then_some(mark)
}

/// The failure a call to a spent account ends with in place of being sent. It reads as a quota error,
/// so a route moves past it and nothing retries it.
pub(crate) fn refusal(row: &ModelRow, account: Option<&AccountRow>) -> Option<ProviderError> {
    let now_ms = frank_types::now_ms();
    let holder = Holder::of(row, account);
    let mark = live(&holder, account, &spent_key(row), now_ms)?;
    let back = i64::try_from(mark.stated)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(
            || "a later time".to_owned(),
            |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
        );
    Some(ProviderError {
        code: FailureCode::Quota,
        message: format!(
            "{} is spent until {back}, so no request was sent: {}",
            holder.describe(),
            mark.message
        ),
        retry_after: Some(Duration::from_millis(mark.until - now_ms)),
        no_retry: false,
    })
}

/// The failure a revival probe ends with when a 429 hold is still live: probes wait out a rate
/// limit, while a payment-error mark may be probed past to see whether the account works again.
pub(crate) fn probe_refusal(row: &ModelRow, account: Option<&AccountRow>) -> Option<ProviderError> {
    let now_ms = frank_types::now_ms();
    let holder = Holder::of(row, account);
    let keys = [None, Some(spent_key(row))];
    let held = {
        let shared = cooldowns();
        let marks = &shared.get(&holder)?.spent;
        keys.iter().any(|key| {
            marks
                .get(key)
                .is_some_and(|mark| mark.until > now_ms && mark.code == FailureCode::RateLimited)
        })
    };
    held.then(|| refusal(row, account)).flatten()
}

/// Ends the marks that cover `row` on the holder: a call to it was just answered.
pub(crate) fn answered(row: &ModelRow, account: Option<&AccountRow>) {
    if let Some(cooldown) = cooldowns().get_mut(&Holder::of(row, account)) {
        cooldown.spent.remove(&None);
        cooldown.spent.remove(&Some(spent_key(row)));
    }
}

impl Route {
    /// Marks the holder spent when a quota error or a 429 names a wait longer than the route waits.
    /// Returns `true` when the holder was already spent: the failure then records nothing.
    pub(super) fn record_spent(
        &mut self,
        holder: &Holder,
        failure: &ProviderError,
        now_ms: u64,
    ) -> bool {
        let step = &self.steps[self.hop];
        let account = match holder {
            Holder::Account(label) => self
                .steps
                .iter()
                .flat_map(|step| &step.accounts)
                .find(|row| &row.label == label),
            Holder::Row(_) => None,
        };
        let model = spent_key(&step.row);
        let key = match failure.code {
            FailureCode::Quota
                if matches!(holder, Holder::Account(_)) && step.row.relay.is_none() =>
            {
                None
            }
            FailureCode::Quota | FailureCode::RateLimited => Some(model.clone()),
            _ => return false,
        };
        if live(holder, account, &model, now_ms).is_some() {
            return true;
        }
        let Some(wait) = failure.retry_after.filter(|wait| *wait > self.max_wait) else {
            return false;
        };
        let wait = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        // A payment error gets one check per `max_wait` (60 s), the same interval the daemon's
        // revival probe uses, so a top-up is noticed within a minute even with no outage probe; a
        // 429 keeps its spent mark for the whole hold so no call sends inside its Retry-After.
        let cap = match failure.code {
            FailureCode::Quota => u64::try_from(self.max_wait.as_millis()).unwrap_or(u64::MAX),
            FailureCode::RateLimited => self.policy.quota_max_ms,
            _ => return false,
        };
        let mark = Spent {
            until: now_ms.saturating_add(wait.min(cap)),
            stated: now_ms.saturating_add(wait),
            code: failure.code,
            login: login_stamp(holder, account),
            message: failure.message.clone(),
        };
        // Drop the cached key so the check when the mark ends reads a replaced key even in a new
        // session or after a restart, where no route keeps the mark's history.
        credentials::drop_cached(&step.row, account);
        if failure.code == FailureCode::Quota
            && let Holder::Account(label) = holder
        {
            self.check_after_spent = Some(label.clone());
        }
        cooldowns()
            .entry(holder.clone())
            .or_default()
            .spent
            .insert(key, mark);
        false
    }

    /// Until when the step `hop` sends nothing to `row`'s account, when it is spent at `now_ms`.
    pub(super) fn spent_until(&self, hop: usize, row: &AccountRow, now_ms: u64) -> Option<u64> {
        let model = spent_key(&self.steps[hop].row);
        live(
            &Holder::Account(row.label.clone()),
            Some(row),
            &model,
            now_ms,
        )
        .map(|mark| mark.until)
    }

    /// Whether every account of the current step is spent, so a walk over them has nowhere to send.
    pub(super) fn step_spent(&self, now_ms: u64) -> bool {
        let accounts = &self.steps[self.hop].accounts;
        !accounts.is_empty()
            && accounts.iter().all(|row| {
                row.is_disabled_at(now_ms) || self.spent_until(self.hop, row, now_ms).is_some()
            })
    }

    /// Whether `fallbackOn = "except-usage-limit"` still moves off the current holder: its mark is a
    /// 429's, though its refusal reads as a quota error.
    pub(super) fn spent_by_429(&self, now_ms: u64) -> bool {
        let step = &self.steps[self.hop];
        self.fallback_on == FallbackOn::ExceptUsageLimit
            && live(
                &self.current_holder(),
                step.accounts.get(self.account),
                &spent_key(&step.row),
                now_ms,
            )
            .is_some_and(|mark| mark.code == FailureCode::RateLimited)
    }
}
