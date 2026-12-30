//! The pause after a refusal that named a wait too long to sit out: nothing is sent to that model on
//! the account until `retry.maxAgentDelayMs` has passed, then a call may ask again.

use std::time::Duration;

use frank_types::FailureCode;

use crate::catalog::ModelRow;
use crate::retry::ProviderError;

use super::{AccountRow, Holder, Route, cooldowns};

/// One open pause, and what the refusal that opened it said.
#[derive(Debug, Clone)]
pub(super) struct Pause {
    /// Unix ms until which nothing is sent.
    until: u64,
    /// Unix ms the provider named.
    stated: u64,
    code: FailureCode,
    message: String,
}

/// The key `row`'s pause is kept under on its holder. A relayed row and this machine's own row of the
/// same model send with different credentials, so a refusal of one does not pause the other.
fn pause_key(row: &ModelRow) -> String {
    let via = if row.relay.is_some() { " relayed" } else { "" };
    format!("{}{via}", row.model.key())
}

/// The pause that covers `model` on the holder at `now_ms`.
fn live(holder: &Holder, model: &str, now_ms: u64) -> Option<Pause> {
    let shared = cooldowns();
    let pause = shared.get(holder)?.pauses.get(model)?;
    (pause.until > now_ms).then(|| pause.clone())
}

/// The failure a call inside a pause ends with in place of being sent. It repeats the provider's own
/// words and code, so whatever reads a refusal reads this one the same way.
pub(crate) fn refusal(row: &ModelRow, account: Option<&AccountRow>) -> Option<ProviderError> {
    let now_ms = frank_types::now_ms();
    let holder = Holder::of(row, account);
    let pause = live(&holder, &pause_key(row), now_ms)?;
    let named = i64::try_from(pause.stated)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(
            || "a later time".to_owned(),
            |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
        );
    Some(ProviderError {
        code: pause.code,
        message: format!(
            "{} (no request was sent: {} was refused until {named})",
            pause.message,
            holder.describe()
        ),
        retry_after: Some(Duration::from_millis(pause.stated.saturating_sub(now_ms))),
        no_retry: false,
    })
}

impl Route {
    /// Opens the pause for a quota error or 429 that names a wait longer than the route waits. Returns
    /// `true` when such a pause was already open: the failure then records nothing, since it is the
    /// local refusal, or a call that left before the pause opened.
    pub(super) fn pause_on(&self, holder: &Holder, failure: &ProviderError, now_ms: u64) -> bool {
        if !matches!(failure.code, FailureCode::Quota | FailureCode::RateLimited) {
            return false;
        }
        let model = pause_key(&self.steps[self.hop].row);
        let mut shared = cooldowns();
        let open = shared
            .get(holder)
            .and_then(|cooldown| cooldown.pauses.get(&model))
            .is_some_and(|pause| pause.until > now_ms);
        if open {
            return true;
        }
        let Some(wait) = failure.retry_after.filter(|wait| *wait > self.max_wait) else {
            return false;
        };
        let millis = |wait: Duration| u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        shared.entry(holder.clone()).or_default().pauses.insert(
            model,
            Pause {
                until: now_ms.saturating_add(millis(self.max_wait)),
                stated: now_ms.saturating_add(millis(wait)),
                code: failure.code,
                message: failure.message.clone(),
            },
        );
        false
    }

    /// When the pause on the current step's model and `row`'s account ends, if one is open.
    pub(super) fn paused_until(&self, row: &AccountRow, now_ms: u64) -> Option<u64> {
        let model = pause_key(&self.steps[self.hop].row);
        live(&Holder::Account(row.label.clone()), &model, now_ms).map(|pause| pause.until)
    }
}
