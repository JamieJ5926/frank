//! Reads a Claude subscription login from a row's credential command. The command prints
//! the login's OAuth object, `{"accessToken": "...", "expiresAt": <Unix ms>}`, bare or wrapped
//! in `{"claudeAiOauth": {...}}`. The parsing reads `accessToken` and `expiresAt`. The refresh token,
//! scopes, keychain access, and RFC 3339 `expiresAt` are not read. The expiry test (`now >=
//! expiresAt` means expired) decides staleness. Frank never refreshes the token
//! and never runs `claude`.

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde::de::Error;

use crate::retry::credential_error;

/// The fields Frank reads from a login. It holds the access token, so it must never derive `Debug`.
#[derive(Deserialize)]
struct Login {
    #[serde(rename = "accessToken")]
    access_token: String,
    /// Unix ms. A missing value counts as 0, which is already expired.
    #[serde(
        rename = "expiresAt",
        default,
        deserialize_with = "deserialize_expires_at"
    )]
    expires_at: i64,
}

#[derive(Deserialize)]
struct Wrapped {
    #[serde(rename = "claudeAiOauth")]
    login: Login,
}

/// Returns the access token from the trimmed stdout of a `claudeAiOauth` credential command, or
/// an error when the login is malformed or `now >= expiresAt`.
pub(super) fn access_token(who: &str, stdout: &str) -> Result<String> {
    let Some(login) = parse(stdout).filter(|login| !login.access_token.trim().is_empty()) else {
        bail!(
            "credential command for {who} did not print a Claude subscription login ({{accessToken, expiresAt}})"
        );
    };
    let now = crate::now_ms_signed()?;
    if now >= login.expires_at {
        return Err(credential_error(anyhow!(
            "credential command for {who} printed a token expired at {}; renew it with the owning tool",
            expiry_text(login.expires_at)?
        )));
    }
    Ok(login.access_token)
}

/// The RFC 3339 text of a Unix ms instant, the form an expiry is shown in.
pub(super) fn expiry_text(expires_at_ms: i64) -> Result<String> {
    let at = chrono::DateTime::from_timestamp_millis(expires_at_ms)
        .ok_or_else(|| anyhow!("expiresAt {expires_at_ms} is outside the range of a date"))?;
    Ok(at.to_rfc3339())
}

/// Parses the wrapped or the bare form. serde's message is dropped on purpose, because it can
/// echo the input.
fn parse(stdout: &str) -> Option<Login> {
    serde_json::from_str::<Wrapped>(stdout)
        .map(|wrapped| wrapped.login)
        .or_else(|_| serde_json::from_str::<Login>(stdout))
        .ok()
}

/// `expiresAt` is a JSON integer or a numeric string. Anything else, such as null, a float, or an
/// RFC 3339 string, is an error.
fn deserialize_expires_at<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| D::Error::custom("expiresAt is not an integer")),
        serde_json::Value::String(text) => text.trim().parse::<i64>().map_err(D::Error::custom),
        _ => Err(D::Error::custom(
            "expiresAt is neither an integer nor a numeric string",
        )),
    }
}
