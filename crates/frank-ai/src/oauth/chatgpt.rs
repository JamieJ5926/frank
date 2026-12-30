//! The ChatGPT (OpenAI) OAuth wire: the browser code exchange and the refresh grant. Both post
//! form-encoded, as OpenAI's token endpoint expects. The account id rides in the `id_token`'s
//! claims, never in a token response field of its own. Error messages carry the HTTP status and
//! never the response body, because a body can hold a token.

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::ACCEPT;
use serde::Serialize;
use serde_json::Value;

use super::claude::{self, Exchanged, Refreshed};
use super::config::LoginConfig;
use super::store::StoredLogin;

/// The `id_token` claim namespace OpenAI puts its account claims under.
const AUTH_CLAIM: &str = "https://api.openai.com/auth";
/// The access-token claim namespace OpenAI puts the account's profile under, email included.
const PROFILE_CLAIM: &str = "https://api.openai.com/profile";
/// A token lives this long when its response carries no `expires_in`.
const DEFAULT_EXPIRES_IN: u64 = 3600;

/// The claims of a JWT: its second segment, base64url-decoded and read as JSON. Any failure is
/// `None`, so an unusable token never fails the caller.
fn jwt_claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

/// The ChatGPT account id from an `id_token`'s claims. Any failure is `None`: an unusable `id_token`
/// must not fail a login that already holds its tokens.
fn account_id(id_token: &str) -> Option<String> {
    let claims = jwt_claims(id_token)?;
    claims
        .get(AUTH_CLAIM)?
        .get("chatgpt_account_id")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The account email from an access token's `https://api.openai.com/profile` claim. The token is
/// decoded, never verified, and neither the token nor the email is printed or logged. `None` when
/// the token is not a JWT or carries no email.
pub fn token_email(access_token: &str) -> Option<String> {
    jwt_claims(access_token)?
        .get(PROFILE_CLAIM)?
        .get("email")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Serialize)]
struct ExchangeBody<'a> {
    grant_type: &'static str,
    client_id: &'a str,
    code: &'a str,
    code_verifier: &'a str,
    redirect_uri: &'a str,
}

#[derive(Serialize)]
struct RefreshBody<'a> {
    client_id: &'a str,
    grant_type: &'static str,
    refresh_token: &'a str,
}

/// Both grants answer with this shape. `id_token` appears on either; the refresh token only when
/// the provider rotated it.
#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    id_token: Option<String>,
}

/// Trades the callback `code` for tokens. `verifier` is the PKCE verifier `claude::pkce` returned;
/// `state` is accepted to match `claude::exchange`'s signature, but OpenAI's form takes none.
pub async fn exchange(
    client: &reqwest::Client,
    config: &LoginConfig,
    code: &str,
    verifier: &str,
    _state: &str,
) -> Result<Exchanged> {
    let (_, callback_port) = config.browser()?;
    let redirect = claude::redirect_uri(callback_port, config.callback_path()?);
    let body = ExchangeBody {
        grant_type: "authorization_code",
        client_id: &config.client_id,
        code,
        code_verifier: verifier,
        redirect_uri: &redirect,
    };
    let token = post_form(client, &config.token_url, &body, "token exchange").await?;
    Ok(Exchanged {
        account_id: token.id_token.as_deref().and_then(account_id),
        access_token: token.access_token,
        refresh_token: token.refresh_token.filter(|t| !t.is_empty()),
        expires_in: token.expires_in.unwrap_or(DEFAULT_EXPIRES_IN),
        account_email: None,
        account_uuid: None,
    })
}

/// Runs the refresh grant against the endpoint and scope the login was stored with. A response
/// that omits the refresh token keeps the stored one, and the `id_token`, when one rides along,
/// refreshes the stored account id.
pub async fn refresh(client: &reqwest::Client, login: &StoredLogin) -> Result<Refreshed> {
    let refresh_token = login
        .refresh_token
        .as_deref()
        .with_context(|| format!("the login for {} has no refresh token", login.label))?;
    let body = RefreshBody {
        client_id: &login.client_id,
        grant_type: "refresh_token",
        refresh_token,
    };
    let what = format!("token refresh for {}", login.label);
    let token = post_form(client, &login.token_url, &body, &what).await?;
    Ok(Refreshed {
        account_id: token.id_token.as_deref().and_then(account_id),
        access_token: token.access_token,
        refresh_token: token.refresh_token.filter(|t| !t.is_empty()),
        expires_in: token.expires_in.unwrap_or(DEFAULT_EXPIRES_IN),
    })
}

async fn post_form<B: Serialize>(
    client: &reqwest::Client,
    token_url: &str,
    body: &B,
    what: &str,
) -> Result<TokenResponse> {
    let response = client
        .post(token_url)
        .header(ACCEPT, "application/json")
        .form(body)
        .send()
        .await
        .map_err(crate::retry::transport_error)
        .with_context(|| format!("{what} request failed"))?;
    let status = response.status();
    if !status.is_success() {
        let error = anyhow!("chatgpt {what} failed: HTTP {status}");
        // The endpoint refused the login: the account is unusable until it signs in again. Any
        // other failure stays a plain error, so the call does not spend the account on it.
        return Err(match status.as_u16() {
            400 | 401 | 403 => crate::retry::credential_error(error),
            _ => error,
        });
    }
    let text = response
        .text()
        .await
        .with_context(|| format!("{what} response could not be read"))?;
    let parsed = serde_json::from_str(&text);
    parsed.map_err(|_| anyhow!("chatgpt {what} response was not the expected JSON"))
}
