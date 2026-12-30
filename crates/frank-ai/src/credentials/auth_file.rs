//! Reads one cli-proxy login file in an auth directory: the account it names and its access token.
//! Read-only. Nothing here writes, creates, or changes the permissions of a file, and no error
//! message or value carries the token.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};

use crate::retry::credential_error;
use super::imported_login;

/// A login file larger than this is refused. A real login is a few kilobytes.
const MAX_BYTES: u64 = 64 * 1024;

/// One login file's account identity. Holds no secret.
pub struct LoginAccount {
    pub provider: &'static str,
    pub label: Option<String>,
    pub disabled: bool,
}

/// Reads the account identity of the login file at `path`. The file must name a type Frank can
/// serve; the token is not read here.
pub fn login_account(path: &Path) -> Result<LoginAccount> {
    let map = read_object(path)?;
    let provider = provider_of(&map, path)?;
    let label = string_field(&map, "label").or_else(|| string_field(&map, "email"));
    let disabled = map.get("disabled") == Some(&Value::Bool(true));
    Ok(LoginAccount {
        provider,
        label,
        disabled,
    })
}

/// The access token of the login file at `path`: `access_token`, else `token.access_token`,
/// trimmed. The returned string is a secret; callers must not print or store it. Presence only:
/// expiry is not checked here, so account discovery keeps an enabled file that has a token
/// even when it is expired. Request-time resolution uses [`checked_access_token`].
pub fn access_token(path: &Path) -> Result<String> {
    let map = read_object(path)?;
    token_of(&map, path)
}

/// [`access_token`] with expiry enforced, for request-time resolution. When the file carries
/// expiry metadata — `expiresAt` as Unix ms (top-level or under `token`, integer or numeric
/// string; see `imported_login` and the OAuth store), or `expired` as an RFC 3339 string
/// (the CLIProxyAPI Claude/Codex auth-file shape) — and that instant has passed, the token is
/// refused with a `CredentialRefused` error naming the account, the expiry, the file and the
/// owning tool for the file's `type`, since Frank never refreshes an imported login and never
/// writes this read-only file. With no such metadata — or a value in neither shape — the
/// token is returned exactly as read; expiry is never guessed.
pub fn checked_access_token(path: &Path) -> Result<String> {
    let map = read_object(path)?;
    let token = token_of(&map, path)?;
    if let Some(expires_at_ms) = expiry_ms(&map) {
        if let Ok(now) = crate::now_ms_signed() {
            if expires_at_ms <= now {
                return Err(expired_error(&map, path, expires_at_ms));
            }
        }
    }
    Ok(token)
}

fn token_of(map: &Map<String, Value>, path: &Path) -> Result<String> {
    let nested = map
        .get("token")
        .and_then(Value::as_object)
        .and_then(|token| string_field(token, "access_token"));
    string_field(map, "access_token")
        .or(nested)
        .with_context(|| format!("{} has no access token", path.display()))
}

/// The smallest plausible Unix-ms expiry (2001-09-09). A smaller number is not a Unix-ms
/// instant, so it is treated as absent metadata rather than guessed at.
const MIN_EXPIRY_MS: i64 = 1_000_000_000_000;

/// The file's expiry in Unix ms. Shapes tried, top-level then under `token`: `expiresAt`
/// as an integer or numeric string, then `expired` as an RFC 3339 string. A
/// present-but-unusable value (null, non-numeric, not Unix-ms-shaped, or not parseable
/// RFC 3339) does not mask a usable one in another shape or place; only when nothing
/// yields a usable ms value is there no expiry.
fn expiry_ms(map: &Map<String, Value>) -> Option<i64> {
    let token = map.get("token").and_then(Value::as_object);
    map.get("expiresAt")
        .and_then(expiry_value)
        .or_else(|| token.and_then(|t| t.get("expiresAt")).and_then(expiry_value))
        .or_else(|| map.get("expired").and_then(expired_value))
        .or_else(|| token.and_then(|t| t.get("expired")).and_then(expired_value))
}

/// One `expiresAt` value in Unix ms, or `None` when it is not an integer or numeric string
/// at or after [`MIN_EXPIRY_MS`].
fn expiry_value(value: &Value) -> Option<i64> {
    let parsed = match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    (parsed >= MIN_EXPIRY_MS).then_some(parsed)
}

/// One `expired` value: an RFC 3339 string (CLIProxyAPI auth files) read as Unix ms, or
/// `None` when it is not a string or does not parse as RFC 3339. An instant before
/// [`MIN_EXPIRY_MS`] parses fine and is simply already expired.
fn expired_value(value: &Value) -> Option<i64> {
    let text = value.as_str()?.trim();
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// The refusal for an expired login file: it names the account label or email, the file, its
/// `type` verbatim (the owning tool is never guessed beyond what the file states), and the
/// expiry, and it says Frank does not refresh imported logins and never writes the file.
fn expired_error(map: &Map<String, Value>, path: &Path, expires_at_ms: i64) -> anyhow::Error {
    let label = string_field(map, "label")
        .or_else(|| string_field(map, "email"))
        .unwrap_or_else(|| {
            path.file_stem()
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
        });
    let kind = string_field(map, "type").unwrap_or_default();
    let expired = imported_login::expiry_text(expires_at_ms)
        .unwrap_or_else(|_| format!("{expires_at_ms} (Unix ms)"));
    let owner = if kind.is_empty() {
        "renew it with the owning tool".to_owned()
    } else {
        format!("renew it with the owning tool for a '{kind}' login")
    };
    credential_error(anyhow!(
        "account '{label}': login file {} access token expired at {expired}; {owner} — Frank does not refresh imported logins and never writes this read-only file",
        path.display()
    ))
}

fn read_object(path: &Path) -> Result<Map<String, Value>> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if meta.len() > MAX_BYTES {
        bail!("{} is larger than 64 KiB", path.display());
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        bail!("{} is empty", path.display());
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => bail!("{} is not a JSON object", path.display()),
        Err(_) => bail!("{} is not valid JSON", path.display()),
    }
}

fn provider_of(map: &Map<String, Value>, path: &Path) -> Result<&'static str> {
    let Some(kind) = string_field(map, "type") else {
        bail!("{} has no type", path.display());
    };
    match kind.as_str() {
        "claude" => Ok("anthropic"),
        "codex" => Ok("openai"),
        "xai" => Ok("xai"),
        other => bail!(
            "{} has type '{other}', which Frank cannot serve",
            path.display()
        ),
    }
}

/// A non-empty string field, trimmed. A missing, non-string, or blank field is `None`.
fn string_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
