//! The Claude OAuth wire: PKCE, the authorize URL, the code exchange and the refresh grant. Error messages carry the HTTP status and never the response body, because a body can
//! hold a token.

use anyhow::{Context, Result, anyhow};
use reqwest::Url;
use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};

use super::config::LoginConfig;
use super::store::StoredLogin;

pub use super::pkce::{pkce, state};

/// Holds tokens, so it has no `Debug`.
pub struct Exchanged {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub account_email: Option<String>,
    pub account_uuid: Option<String>,
    pub account_id: Option<String>,
}

/// Holds tokens, so it has no `Debug`.
pub struct Refreshed {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub account_id: Option<String>,
}

pub fn redirect_uri(port: u16, path: &str) -> String {
    format!("http://localhost:{port}{path}")
}

/// The URL the user opens. `parse_with_params` percent-encodes each value.
pub fn authorize_url(config: &LoginConfig, state: &str, challenge: &str) -> Result<String> {
    let (authorize_url, callback_port) = config.browser()?;
    let redirect = redirect_uri(callback_port, config.callback_path()?);
    let mut params: Vec<(&str, &str)> = vec![
        ("code", "true"),
        ("client_id", config.client_id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", redirect.as_str()),
        ("scope", config.scope.as_str()),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
    ];
    params.extend(
        config
            .extra_query
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    let url = Url::parse_with_params(authorize_url, params)
    .with_context(|| format!("authorizeUrl {authorize_url:?} is not a URL"))?;
    Ok(url.to_string())
}

#[derive(Serialize)]
struct ExchangeBody<'a> {
    grant_type: &'static str,
    code: &'a str,
    redirect_uri: &'a str,
    client_id: &'a str,
    code_verifier: &'a str,
    state: &'a str,
}

#[derive(Serialize)]
struct RefreshBody<'a> {
    client_id: &'a str,
    grant_type: &'static str,
    refresh_token: &'a str,
    scope: &'a str,
}

/// Both grants answer with this shape. `account` appears on the exchange only.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    account: Option<Account>,
}

#[derive(Deserialize)]
struct Account {
    email_address: Option<String>,
    uuid: Option<String>,
}

/// Trades the callback `code` for tokens. `verifier` is the PKCE verifier `pkce` returned.
pub async fn exchange(
    client: &reqwest::Client,
    config: &LoginConfig,
    code: &str,
    verifier: &str,
    state: &str,
) -> Result<Exchanged> {
    let (_, callback_port) = config.browser()?;
    let redirect = redirect_uri(callback_port, config.callback_path()?);
    let body = ExchangeBody {
        grant_type: "authorization_code",
        code,
        redirect_uri: &redirect,
        client_id: &config.client_id,
        code_verifier: verifier,
        state,
    };
    let token = post(client, &config.token_url, &body, "token exchange").await?;
    let (account_email, account_uuid) = match token.account {
        Some(account) => (account.email_address, account.uuid),
        None => (None, None),
    };
    Ok(Exchanged {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_in: token.expires_in,
        account_email,
        account_uuid,
        account_id: None,
    })
}

/// Runs the refresh grant against the endpoints and scope the login was stored with.
pub async fn refresh(client: &reqwest::Client, login: &StoredLogin) -> Result<Refreshed> {
    let refresh_token = login
        .refresh_token
        .as_deref()
        .with_context(|| format!("the login for {} has no refresh token", login.label))?;
    let body = RefreshBody {
        client_id: &login.client_id,
        grant_type: "refresh_token",
        refresh_token,
        scope: &login.scopes,
    };
    let what = format!("token refresh for {}", login.label);
    let token = post(client, &login.token_url, &body, &what).await?;
    Ok(Refreshed {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_in: token.expires_in,
        account_id: None,
    })
}

async fn post<B: Serialize>(
    client: &reqwest::Client,
    token_url: &str,
    body: &B,
    what: &str,
) -> Result<TokenResponse> {
    let response = client
        .post(token_url)
        .header(ACCEPT, "application/json")
        .json(body)
        .send()
        .await
        .map_err(crate::retry::transport_error)
        .with_context(|| format!("{what} request failed"))?;
    let status = response.status();
    if !status.is_success() {
        let error = anyhow!("{what} failed: HTTP {status}");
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
    serde_json::from_str(&text).map_err(|_| anyhow!("{what} response was not the expected JSON"))
}
