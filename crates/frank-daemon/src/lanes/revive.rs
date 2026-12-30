//! Auto-revive: which failed lanes the daemon revives, and the outage classes that hold a revive.

use frank_lanes::children::ENDED_WITHOUT_YIELD;
use frank_types::FailureCode;

/// Whether a lane's error text names a provider or transport failure. The typed `ProviderError` is
/// not reachable here without a new dependency edge, so the daemon classifies the formatted error
/// chain at this boundary.
pub fn is_provider_failure(message: &str) -> bool {
    const NOT: [&str; 4] = [
        ENDED_WITHOUT_YIELD,
        "report not delivered",
        "lane task dropped",
        "stopped by a daemon restart",
    ];
    !NOT.iter().any(|text| message.contains(text)) && FailureCode::names_provider_failure(message)
}

/// Whether a lane's error text says the provider is out of credit: the HTTP 402 answer itself,
/// or credit wording a provider put in the body of another status. A credit failure is not one
/// lane's fault and no retry of that lane can fix it, so the whole provider waits for a top-up.
/// The daemon reads the formatted error chain, as `is_provider_failure` does.
pub fn is_credit_outage(message: &str) -> bool {
    FailureCode::names_credit_outage(message)
}

/// Whether a provider probe's outcome ends a provider outage. `None` is a probe that got a reply,
/// which always ends it. An error ends it only when the provider answered with an HTTP 4xx that
/// is not a credit or quota answer (`is_credit_outage`) and not a refused login (401, 403), a
/// timeout (408, 424, 425) or a busy provider (429). A 400 about the request's own shape is an
/// answer, because the provider is reachable and the account is accepted. A 5xx, a transport
/// error, a timeout not listed above, and a refused token refresh do not end it.
pub fn probe_answered(error: Option<&str>) -> bool {
    let Some(message) = error else {
        return true;
    };
    if is_credit_outage(message) {
        return false;
    }
    FailureCode::refused_status(message).is_some_and(|code| {
        (400..500).contains(&code) && !matches!(code, 401 | 403 | 408 | 424 | 425 | 429)
    })
}

/// Whether a lane's error text says the provider is at capacity: a busy provider, which waiting can
/// clear. A rate limit is a busy provider too; the HTTP 429 answer carries `request failed (HTTP 429`,
/// as every non-2xx answer does (crates/frank-ai/src/retry.rs:119). The daemon holds such a lane on the
/// provider for `lanes.providerHoldSecs`. A refused token refresh is not held: waiting does not renew a
/// login.
pub fn is_capacity_outage(message: &str) -> bool {
    FailureCode::names_capacity_outage(message) || message.contains("request failed (HTTP 5")
}

/// The model an off refusal names: the first row of the route the switch refused (`{model}: provider {p} is off`
/// or `{model}: providers {list} are off`). The hold keys on that model, not on the lane's admission model:
/// a route built from a playbook or profile can refuse another provider than the one admitted. `None` for
/// any other text.
pub fn off_model(message: &str) -> Option<&str> {
    let end = message
        .find(": provider ")
        .or_else(|| message.find(": providers "))?;
    message[..end].rsplit(": ").next()
}

/// Whether a lane's error text says its provider is switched off (`disabledProviders`; `is off` names one
/// provider, `are off` several) and the seat has no row left on an up provider. The daemon holds such a lane on the provider for `lanes.providerHoldSecs`;
/// the probe revives it once the provider is switched back on and answers.
pub fn is_off_outage(message: &str) -> bool {
    FailureCode::names_providers_off(message)
}

/// Whether a lane's error text says its model call waited out `retry.outageWaitSecs` and its provider never
/// answered a probe. The provider is unreachable from here, so no revive goes to another row of it.
pub fn is_unreachable_outage(message: &str) -> bool {
    message.contains(frank_agent::agent_loop::UNREACHABLE)
}

/// Whether a lane's error text says its machine stopped answering: the daemon settles a placed lane
/// with it when its machine did not answer for the grace. The text is written in `lanes/runtime/remote.rs`.
pub fn is_lost_machine(message: &str) -> bool {
    message.starts_with("unreachable: ") && message.contains(" did not answer for ")
}

/// Whether a lane's error text says a daemon restart ended it, not the lane: a restart stopped it, could
/// not resume it, or stopped its spawn before the machine accepted it.
pub fn is_restart_end(message: &str) -> bool {
    message.starts_with(frank_rpc::protocol::RESTART_STOP)
        || message.starts_with(frank_rpc::protocol::NOT_RESUMED)
        || message.starts_with("interrupted: the daemon restarted before ")
}

/// The text a lane's error carries while a provider outage holds it: a capacity hold, and a pause until
/// the provider answers. The daemon writes these, and a placed lane's mirror reads them.
pub const LANE_HELD: &str = "at capacity: lane held";
pub const LANE_PAUSED: &str = "lane paused until it answers";
/// The text of a lane held on a provider that is switched off (`disabledProviders`), after `provider <p> `.
pub const LANE_OFF_HELD: &str = "is off: lane held";
/// The action a lane carries while a refused revive waits in the queue for `lanes.reviveRetryMs`.
pub const REVIVE_QUEUED: &str = "revive queued";

/// The error prefix a lane carries while its provider's credit is out (`provider out of credit: <p>`).
pub const CREDIT_WAIT: &str = "provider out of credit:";

/// The error a queued lane takes when its revive never ran, so the outage no longer holds it. It says
/// where the reason is, because the reason was logged when the revive was refused or dropped.
pub const NOT_REVIVED: &str =
    "its revive after the provider outage did not run (see the daemon log for the reason)";

/// Whether a lane's error says its provider's credit is out. A credit pause lasts as long as the credit
/// does, so a mirror follows it without a bound, as a lane here waits on it.
pub fn is_credit_wait(error: Option<&str>) -> bool {
    error.is_some_and(|text| text.starts_with(CREDIT_WAIT))
}

/// Whether a lane that settled failed is waiting on its machine for a revive: a capacity hold, a pause
/// until the provider answers, a credit pause, or a refused revive queued. Such a lane's revive comes
/// when its outage clears, so a placed lane's mirror keeps following it, up to `remote.followWaitSecs`
/// unless the wait is a credit pause.
pub fn is_waiting_on_outage(error: Option<&str>, action: &str) -> bool {
    action == REVIVE_QUEUED
        || error.is_some_and(|text| {
            text.contains(LANE_HELD) || text.contains(LANE_OFF_HELD) || text.contains(LANE_PAUSED)
        })
        || is_credit_wait(error)
}

/// The error a queued lane takes when its revive comes back unrevivable: the waiting text goes, so the
/// lane no longer waits on the outage. `None` when its error did not name an outage it waits on.
pub fn unrevived_error(error: Option<&str>) -> Option<&'static str> {
    is_waiting_on_outage(error, "").then_some(NOT_REVIVED)
}

/// Whether a mirror has followed a waiting lane for at least `bound_secs` since it first saw the wait.
pub fn follow_expired(since_ms: u64, now_ms: u64, bound_secs: u64) -> bool {
    now_ms.saturating_sub(since_ms) >= bound_secs.saturating_mul(1000)
}

/// How many queued lanes the next revive batch takes. A batch is at most `cap` lanes, and no new
/// batch starts while a lane of the last batch still runs (`in_flight > 0`).
pub fn next_batch_len(queued: usize, cap: usize, in_flight: usize) -> usize {
    if queued == 0 || cap == 0 || in_flight > 0 {
        0
    } else {
        queued.min(cap)
    }
}

pub(super) fn same_model(a: &str, b: &str) -> bool {
    a == b || a == tail(b) || tail(a) == b
}

fn tail(model: &str) -> &str {
    model.rsplit_once('/').map_or(model, |(_, tail)| tail)
}

