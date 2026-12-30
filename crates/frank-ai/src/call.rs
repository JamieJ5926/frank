//! The one `Call` builder both wire protocols fill. A provider calls `begin` before its send, fills
//! the record through the send with `replied` or `failed`, and pushes it to its ledger.

use frank_types::{
    AssistantMessage, BillingBasis, Call, ContextFill, CostSource, ErrorClass, FailureCode, Model,
    Outcome, Purpose, Rates, StopReason, Timing, Usage,
};

use crate::accounts::{AccountCredential, AccountRow};
use crate::catalog::{CredentialFormat, ModelRow, ProviderKind, shipped_provider_kinds};
use crate::credentials::is_own_key;
use crate::retry::ProviderError;
use frank_types::now_ms;

/// How one resolved call is billed (`BillingBasis::Metered` or `BillingBasis::NotMetered`),
/// or `None` when it cannot be classified. A catalog parse error is returned separately.
pub fn billed(
    row: &ModelRow,
    account: Option<&AccountRow>,
    subscription_login: bool,
) -> anyhow::Result<Option<BillingBasis>> {
    let provider = row.model.provider.as_str();
    let Some(kind) = shipped_provider_kinds()?.get(provider) else {
        return Ok(None);
    };
    Ok(match kind {
        ProviderKind::Paid => Some(BillingBasis::Metered),
        ProviderKind::Local => Some(BillingBasis::NotMetered),
        ProviderKind::Account if provider == "opencode" => match account.map(|a| &a.credential) {
            Some(AccountCredential::Command {
                format: CredentialFormat::Key,
                ..
            }) => Some(BillingBasis::NotMetered),
            _ => None,
        },
        ProviderKind::Account => match subscription_login {
            true => Some(BillingBasis::NotMetered),
            false => Some(BillingBasis::Metered),
        },
        ProviderKind::Unknown => None,
    })
}

/// Whether this request uses a subscription login. On a row with a `systemIdentity` the key is an API
/// key when the account stores it (`storedKey`), when the account's command yields a key
/// (`format = key`), or when the key is the provider's own (`is_own_key`); any other credential there
/// is a subscription login. Other rows treat a login-file account or a command credential with
/// `CredentialFormat::ClaudeCodeOauth` as a subscription login, and otherwise keep the row's own rule.
pub fn subscription_login(row: &ModelRow, account: Option<&AccountRow>, key: &str) -> bool {
    if is_own_key(&row.model.provider, key) {
        return false;
    }
    if row.model.system_identity.is_none() {
        return match account {
            Some(AccountRow {
                credential:
                    AccountCredential::LoginFile { .. }
                    | AccountCredential::Command {
                        format: CredentialFormat::ClaudeCodeOauth,
                        ..
                    },
                ..
            }) => true,
            _ => row.subscription_login(account),
        };
    }
    match account {
        Some(AccountRow {
            credential:
                AccountCredential::Stored { .. }
                | AccountCredential::Env { .. }
                | AccountCredential::Command {
                    format: CredentialFormat::Key,
                    ..
                },
            ..
        }) => false,
        _ => !is_own_key(&row.model.provider, key),
    }
}

/// The record of one attempt, before its send.
pub fn begin(
    model: &Model,
    account: Option<&AccountRow>,
    purpose: Purpose,
    attempt: u16,
    context: &frank_types::Context,
) -> Call {
    Call {
        purpose,
        provider: model.provider.clone(),
        api: model.api.clone(),
        account: account.map(|account| account.label.clone()),
        model_requested: model.id.clone(),
        attempt,
        timing: Timing {
            request_start_ms: Some(now_ms()),
            ..Timing::default()
        },
        context: ContextFill {
            used: None,
            limit: model.context_window,
        },
        prompt_fingerprint: Some(frank_types::prompt_fingerprint(
            context.system_prompt.as_deref().unwrap_or(""),
            context.tools.iter().flatten(),
        )),
        ..Call::default()
    }
}

/// Stamps an attempt that got a reply: usage, cost and its source, context fill, the status it
/// answered with, the model the provider served, and the stop reason it ended on.
pub fn replied(call: &mut Call, model: &Model, message: &AssistantMessage, status: u16) {
    call.usage = message.usage.clone();
    call.cost = message.usage.cost.total();
    call.cost_source = cost_source(model, &message.usage);
    call.context.used = message.usage.total_tokens;
    call.http_status = Some(status);
    // Only a failed call keeps its rate-limit headers.
    call.rate_limit = None;
    call.model_served = message.response_model.clone();
    call.stop_reason = Some(message.stop_reason);
    match message.stop_reason {
        StopReason::Aborted => call.outcome = Outcome::Aborted,
        StopReason::Error => {
            call.outcome = Outcome::Error;
            call.error_class = Some(ErrorClass::Provider);
        }
        _ => call.outcome = Outcome::Ok,
    }
}

/// Stamps an attempt that never started a reply, from the error its send returned. `cancelled` is
/// the caller's cancel state, and the call's recorded `http_status`, if any, decides the class.
pub fn failed(call: &mut Call, cancelled: bool, error: &anyhow::Error) {
    call.timing.done_ms.get_or_insert_with(now_ms);
    if cancelled {
        call.outcome = Outcome::Aborted;
    } else {
        let quota = error
            .downcast_ref::<ProviderError>()
            .is_some_and(|provider| provider.code == FailureCode::Quota);
        call.outcome = Outcome::Error;
        call.error_class = Some(error_class(call.http_status, quota));
    }
    // A 2xx is the stream that opened, not this failure's status. The failure keeps the status an HTTP
    // error or an error frame named; a stream failure that named none keeps none.
    if call
        .http_status
        .is_some_and(|status| (200..300).contains(&status))
    {
        call.http_status = None;
    }
}

/// The class of a failure: a body naming a spent quota or budget is `Limit`, else the status decides.
pub fn error_class(status: Option<u16>, quota: bool) -> ErrorClass {
    if quota {
        return ErrorClass::Limit;
    }
    match status {
        None => ErrorClass::Transport,
        Some(401) => ErrorClass::Unauthorized,
        Some(429) => ErrorClass::RateLimited,
        Some(400..=499) => ErrorClass::Client,
        Some(500..=599) => ErrorClass::Server,
        Some(_) => ErrorClass::Provider,
    }
}

/// The source label for a usage's cost: `Catalog` when the total is known, `Unpriced` when the model
/// carries no rate at all, else `Unknown`.
pub fn cost_source(model: &Model, usage: &Usage) -> CostSource {
    if usage.cost.total().is_some() {
        CostSource::Catalog
    } else if model.cost.tiers.is_empty() && model.cost.rates == Rates::default() {
        CostSource::Unpriced
    } else {
        CostSource::Unknown
    }
}
