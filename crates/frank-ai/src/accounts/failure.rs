//! Whether a provider failure says the account's credential was refused.

use frank_types::FailureCode;

use crate::retry::ProviderError;

/// Whether the failure says the account's credential was refused. A malformed 400 carries no such
/// signal, so only a refused login, a 401 or 403, or a provider's auth error text matches.
pub fn credential_failure(failure: &ProviderError) -> bool {
    if failure.code == FailureCode::CredentialRefused {
        return true;
    }
    let message = failure.message.to_ascii_lowercase();
    // The status slot only. A 400 body that quotes another status, including the reason word
    // `Unauthorized`, is not a 401. status_error writes `request failed (HTTP 401 Unauthorized):`.
    // An in-stream frame writes `provider error: (HTTP 401) {detail}`, which still starts with the
    // `provider error:` prefix the daemon's failure classifier matches.
    let request_slot = "request failed (http ";
    let stream_slot = "provider error: (http ";
    let auth_status = message
        .find(request_slot)
        .and_then(|at| message.get(at + request_slot.len()..at + request_slot.len() + 3))
        .is_some_and(|digits| digits == "401" || digits == "403")
        || message
            .strip_prefix(stream_slot)
            .and_then(|rest| rest.get(..3))
            .is_some_and(|digits| digits == "401" || digits == "403");
    auth_status
        || [
            "authentication_error",
            "permission_error",
            "invalid_api_key",
            "invalid x-api-key",
            "incorrect api key",
            "invalid api key",
            "api key not valid",
        ]
        .iter()
        .any(|text| message.contains(text))
}
