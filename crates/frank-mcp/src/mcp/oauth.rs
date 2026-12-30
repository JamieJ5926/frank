//! OAuth for `url` MCP servers: the authorization-code flow with PKCE, the grant stored under the
//! agent directory, and the bearer token a request carries. Shape from the upstream TypeScript
//! `packages/coding-agent/src/mcp/oauth-flow.ts` and `oauth-discovery.ts` at commit 4a780a40cd,
//! cut to one grant per server: no auth broker, no profile in the credential id, and no `auth`
//! block, because the store file's name is the server. Frank never opens a browser here; the
//! caller shows the authorize URL.

use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use frank_ai::oauth::refresh::{expiry_is_fresh, single_flight};
use frank_ai::oauth::store::{self, StoredLogin};
use frank_ai::oauth::{callback, pkce};
use frank_ai::reqwest::header::{ACCEPT, CONTENT_TYPE};
use frank_ai::reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::Value;

use super::config::{McpServerConfig, McpTransport, OAuthRow};
use frank_config::app::McpConfig;
use frank_settings::mcp::McpSettings;

/// The store's provider name for an MCP grant. The label is the server name, so a server has one
/// stored grant and `frank mcp login <name>` replaces it.
const PROVIDER: &str = "mcp";

/// RFC 6749 §4.1.3 and §6 token request media type.
const FORM: &str = "application/x-www-form-urlencoded";

/// Where one server's grant is stored.
pub fn token_path(agent_dir: &Path, server: &str) -> PathBuf {
    store::path(agent_dir, PROVIDER, server)
}

/// The grant stored for `server`, when the row declares OAuth or a grant is already on disk. `None`
/// means the server carries no OAuth at all, so a 401 is a plain authentication failure. An editor's
/// server picks its own name and url, so it never gets a stored grant.
pub fn token_for(
    cfg: &McpServerConfig,
    agent_dir: &Path,
    server: &str,
    caps: &McpSettings,
) -> Option<Arc<OAuthToken>> {
    let path = token_path(agent_dir, server);
    if cfg.editor || (cfg.oauth.is_none() && !path.exists()) {
        return None;
    }
    Some(Arc::new(OAuthToken {
        path,
        client_secret: cfg.oauth.as_ref().and_then(|row| row.client_secret.clone()),
        refresh_timeout: Duration::from_secs(caps.oauth_refresh_timeout_secs),
        lock_wait: Duration::from_secs(caps.oauth_lock_wait_secs),
    }))
}

/// A server's stored grant: the bearer token for a request, refreshed under a lock when it is
/// stale. A refresh is single-flight inside the process and holds `<store>.lock` across processes,
/// because a provider that rotates refresh tokens would otherwise be given a consumed one.
pub struct OAuthToken {
    path: PathBuf,
    client_secret: Option<String>,
    /// Bounds one refresh request, which runs while the grant's lock is held.
    refresh_timeout: Duration,
    /// Longest a refresh waits for another holder's lock.
    lock_wait: Duration,
}

impl OAuthToken {
    /// The bearer value of the next request. A token near its expiry is refreshed first, so a
    /// request never starts with one that dies mid-flight.
    pub async fn bearer(&self) -> Result<String, String> {
        let login = single_flight(
            self.path.display().to_string(),
            || store::read(&self.path).ok(),
            is_fresh,
            |_| async move { self.refresh(false).await },
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        Ok(login.access_token)
    }

    /// Replaces the stored grant now, whatever its expiry says. A request that the server rejected
    /// with a 401 calls this, so a revoked or rotated access token costs one request.
    pub async fn refresh_now(&self) -> Result<String, String> {
        self.refresh(true)
            .await
            .map(|login| login.access_token)
            .map_err(|error| format!("{error:#}"))
    }

    /// Refreshes under the store's lock. Another process may have refreshed the grant while this
    /// one waited, so the store is read again under the lock unless the refresh was forced.
    async fn refresh(&self, forced: bool) -> anyhow::Result<StoredLogin> {
        let lock = FileLock::acquire(&self.path, self.lock_wait)
            .await
            .map_err(anyhow::Error::msg)?;
        let stored = store::read(&self.path)?;
        if !forced && is_fresh(&stored) {
            drop(lock);
            return Ok(stored);
        }
        let refreshed = refresh_grant(&self.client_secret, &stored, self.refresh_timeout)
            .await
            .map_err(anyhow::Error::msg)?;
        let now = store::now_ms()?;
        let login = StoredLogin {
            access_token: refreshed.access_token,
            refresh_token: refreshed
                .refresh_token
                .or_else(|| stored.refresh_token.clone()),
            expires_at_ms: expiry_of(refreshed.expires_in, now),
            received: false,
            ..stored
        };
        store::write(&self.path, &login)?;
        drop(lock);
        Ok(login)
    }
}

/// What a listing says about one server's grant.
pub enum AuthState {
    /// A grant is stored. `expires_in_secs` is `None` when it claims no expiry.
    SignedIn {
        expires_in_secs: Option<u64>,
        fresh: bool,
    },
    /// The row asks for OAuth and nothing is stored, so `frank mcp login <name>` is the next step.
    NotSignedIn,
}

/// The grant state of `server`, or `None` when the row has no OAuth and nothing is stored.
pub fn auth_state(cfg: &McpServerConfig, agent_dir: &Path, server: &str) -> Option<AuthState> {
    match store::read(&token_path(agent_dir, server)) {
        Ok(login) => Some(AuthState::SignedIn {
            expires_in_secs: expires_in(&login),
            fresh: is_fresh(&login),
        }),
        Err(_) if cfg.oauth.is_some() => Some(AuthState::NotSignedIn),
        Err(_) => None,
    }
}

/// Seconds until the stored grant expires, `None` when it claims no expiry or already expired.
fn expires_in(login: &StoredLogin) -> Option<u64> {
    let now = store::now_ms().ok()?;
    let remaining_ms = login.expires_at_ms.saturating_sub(now);
    if remaining_ms <= 0 {
        return None;
    }
    u64::try_from(remaining_ms / 1000).ok()
}

/// Whether a stored token is still usable after its refresh skew.
fn is_fresh(login: &StoredLogin) -> bool {
    expiry_is_fresh(
        login.expires_at_ms,
        login.refresh_skew_secs,
        store::now_ms().unwrap_or(0),
    )
}

/// Unix milliseconds a grant expires at. A token response with no `expires_in` claims no expiry,
/// so the grant is only replaced when a request is refused.
fn expiry_of(expires_in: Option<u64>, now_ms: i64) -> i64 {
    match expires_in {
        Some(secs) => {
            let millis = i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX);
            now_ms.saturating_add(millis)
        }
        None => i64::MAX,
    }
}

/// The endpoints and client of a login, from the row's `oauth` object where it sets them and from
/// the server's metadata otherwise.
pub struct Login {
    pub store_path: PathBuf,
}

/// Runs one authorization-code login for `cfg`'s URL and stores the grant under `agent_dir`.
/// `on_url` receives the authorize URL, so the caller decides how to show it; the loopback
/// callback is already listening by then. A row that sets no `oauth` object discovers every value
/// from the server.
pub async fn login(
    agent_dir: &Path,
    server: &str,
    cfg: &McpServerConfig,
    app: &McpConfig,
    callback_connection: Duration,
    on_url: &mut (dyn FnMut(&str) + Send),
) -> Result<Login, String> {
    let McpTransport::Http { url, .. } = &cfg.transport else {
        return Err(format!(
            "MCP server \"{server}\" is a command row; OAuth applies to a url row"
        ));
    };
    let client = Client::builder()
        .timeout(Duration::from_secs(app.request_timeout_secs))
        .build()
        .map_err(|error| format!("building the OAuth client: {error}"))?;
    let endpoints = endpoints(&client, url, cfg.oauth.as_ref()).await?;
    let listener = callback::bind(app.oauth_callback_port)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let redirect = redirect_uri(app.oauth_callback_port);
    let client_id = match endpoints.client_id.clone() {
        Some(id) => id,
        None => {
            let register = endpoints.registration.as_deref().ok_or_else(|| {
                format!(
                    "MCP server \"{server}\" advertises no client registration; set `oauth.clientId` in mcp.json"
                )
            })?;
            register_client(&client, register, &redirect, app).await?
        }
    };
    let (verifier, challenge) = pkce::pkce();
    let state = pkce::state();
    let authorize = authorize_url(&endpoints, &client_id, &redirect, &state, &challenge)?;
    on_url(&authorize);
    let callback = callback::wait(
        listener,
        &state,
        "/callback",
        Duration::from_secs(app.oauth_login_timeout_secs),
        callback_connection,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let tokens = post_token(
        &client,
        &endpoints.token,
        &[
            ("grant_type", "authorization_code"),
            ("code", callback.code.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier.as_str()),
            ("state", state.as_str()),
        ],
        cfg.oauth
            .as_ref()
            .and_then(|row| row.client_secret.as_deref()),
        "token exchange",
    )
    .await?;
    let now = store::now_ms().map_err(|error| error.to_string())?;
    let login = StoredLogin {
        provider: PROVIDER.to_owned(),
        label: server.to_owned(),
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at_ms: expiry_of(tokens.expires_in, now),
        scopes: endpoints.scope.clone().unwrap_or_default(),
        token_url: endpoints.token.clone(),
        client_id,
        refresh_skew_secs: app.oauth_refresh_skew_secs,
        account_email: None,
        account_uuid: None,
        account_id: None,
        received: false,
    };
    let store_path = token_path(agent_dir, server);
    store::write(&store_path, &login)
        .map_err(|error| format!("writing {}: {error:#}", store_path.display()))?;
    Ok(Login { store_path })
}

/// The loopback redirect the login listens on.
fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}/callback")
}

/// Everything a login needs from the server and the row.
struct Endpoints {
    authorize: String,
    token: String,
    registration: Option<String>,
    client_id: Option<String>,
    scope: Option<String>,
    /// RFC 8707 resource indicator, when the server advertises one.
    resource: Option<String>,
}

/// The row's own endpoints win; anything it leaves unset is discovered from the server.
async fn endpoints(
    client: &Client,
    server_url: &str,
    declared: Option<&OAuthRow>,
) -> Result<Endpoints, String> {
    let declared = declared.cloned().unwrap_or_default();
    let (Some(authorize), Some(token)) = (
        declared.authorization_url.clone(),
        declared.token_url.clone(),
    ) else {
        let mut discovered = discover(client, server_url).await.map_err(|error| {
            format!("{error}; set `oauth.authorizationUrl` and `oauth.tokenUrl` in mcp.json")
        })?;
        discovered.authorize = declared
            .authorization_url
            .clone()
            .unwrap_or(discovered.authorize);
        discovered.token = declared.token_url.clone().unwrap_or(discovered.token);
        discovered.client_id = declared.client_id.clone().or(discovered.client_id);
        discovered.scope = declared.scope.clone().or(discovered.scope);
        return Ok(discovered);
    };
    Ok(Endpoints {
        authorize,
        token,
        registration: None,
        client_id: declared.client_id.clone(),
        scope: declared.scope.clone(),
        resource: None,
    })
}

/// Reads the server's metadata: the protected-resource document names its authorization server,
/// and that server's metadata names the endpoints. RFC 9728 and RFC 8414.
async fn discover(client: &Client, server_url: &str) -> Result<Endpoints, String> {
    let url = Url::parse(server_url)
        .map_err(|error| format!("server url {server_url:?} is not a URL: {error}"))?;
    let mut resource = None;
    let mut scope = None;
    let mut issuers = Vec::new();
    for candidate in protected_resource_urls(&url) {
        let Some(document) = get_json(client, &candidate).await else {
            continue;
        };
        resource = document
            .get("resource")
            .and_then(Value::as_str)
            .map(str::to_owned);
        scope = read_scopes(&document);
        issuers = strings(&document, "authorization_servers");
        break;
    }
    if issuers.is_empty() {
        issuers.push(url.origin().ascii_serialization());
    }
    for issuer in issuers {
        for candidate in authorization_server_urls(&issuer) {
            let Some(document) = get_json(client, &candidate).await else {
                continue;
            };
            let (Some(authorize), Some(token)) = (
                document
                    .get("authorization_endpoint")
                    .and_then(Value::as_str),
                document.get("token_endpoint").and_then(Value::as_str),
            ) else {
                continue;
            };
            return Ok(Endpoints {
                authorize: authorize.to_owned(),
                token: token.to_owned(),
                registration: document
                    .get("registration_endpoint")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                client_id: document
                    .get("client_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                scope,
                resource,
            });
        }
    }
    Err(format!(
        "MCP server \"{server_url}\" advertises no OAuth metadata"
    ))
}

/// RFC 9728: the protected-resource document sits between the origin and the resource path, then
/// at the origin root. The path form is tried first because an origin-root document on a shared
/// gateway often describes a different issuer.
fn protected_resource_urls(url: &Url) -> Vec<String> {
    let path = url.path().trim_end_matches('/');
    let origin = url.origin().ascii_serialization();
    vec![
        format!("{origin}/.well-known/oauth-protected-resource{path}"),
        format!("{origin}/.well-known/oauth-protected-resource"),
    ]
}

/// RFC 8414 §3.1 and OIDC Discovery §4, in the order the donor tries them: the issuer's own
/// well-known document first, then the origin root.
fn authorization_server_urls(issuer: &str) -> Vec<String> {
    let Ok(issuer) = Url::parse(issuer) else {
        return Vec::new();
    };
    let path = issuer.path().trim_end_matches('/');
    let origin = issuer.origin().ascii_serialization();
    vec![
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
        format!("{origin}{path}/.well-known/openid-configuration"),
        format!("{origin}/.well-known/oauth-authorization-server"),
    ]
}

/// Reads a metadata document. Any failure is `None`, so the next candidate is tried.
async fn get_json(client: &Client, url: &str) -> Option<Value> {
    let response = client
        .get(url)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

/// The space-separated required scopes a protected-resource document advertises.
fn read_scopes(document: &Value) -> Option<String> {
    if let Some(scopes) = document.get("scopes_supported").and_then(Value::as_array) {
        let joined = scopes
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    document
        .get("scope")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn strings(document: &Value, key: &str) -> Vec<String> {
    document
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Registers a public client for `redirect` at the server's registration endpoint (RFC 7591), so a
/// row that names no `clientId` can still log in.
async fn register_client(
    client: &Client,
    endpoint: &str,
    redirect: &str,
    app: &McpConfig,
) -> Result<String, String> {
    let body = serde_json::json!({
        "client_name": app.client_name,
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let response = client
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("client registration request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("client registration failed: HTTP {status}"));
    }
    let document: Value = response
        .json()
        .await
        .map_err(|error| format!("client registration reply is not JSON: {error}"))?;
    document
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "client registration reply carried no client_id".to_owned())
}

/// The URL the user opens. `parse_with_params` percent-encodes each value.
fn authorize_url(
    endpoints: &Endpoints,
    client_id: &str,
    redirect: &str,
    state: &str,
    challenge: &str,
) -> Result<String, String> {
    let mut params = vec![
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ];
    if let Some(scope) = &endpoints.scope {
        params.push(("scope", scope.as_str()));
    }
    if let Some(resource) = &endpoints.resource {
        params.push(("resource", resource.as_str()));
    }
    Url::parse_with_params(&endpoints.authorize, params)
        .map(|url| url.to_string())
        .map_err(|error| {
            format!(
                "authorizeUrl {:?} is not a URL: {error}",
                endpoints.authorize
            )
        })
}

/// A token endpoint reply. It holds tokens, so it has no `Debug`.
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Posts one RFC 6749 form to the token endpoint. A failure carries the status, never the body,
/// because a body can hold a token.
async fn post_token(
    client: &Client,
    token_url: &str,
    params: &[(&str, &str)],
    client_secret: Option<&str>,
    what: &str,
) -> Result<Tokens, String> {
    let body = form(params, client_secret);
    let response = client
        .post(token_url)
        .header(ACCEPT, "application/json")
        .header(CONTENT_TYPE, FORM)
        .body(body)
        .send()
        .await
        .map_err(|error| format!("{what} request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("{what} failed: HTTP {status}"));
    }
    let reply: TokenReply = response
        .json()
        .await
        .map_err(|_| format!("{what} reply is not the expected JSON"))?;
    Ok(Tokens {
        access_token: reply.access_token,
        refresh_token: reply.refresh_token,
        expires_in: reply.expires_in,
    })
}

/// The form body of a token request. A `client_secret`, when the row sets one, rides in the body,
/// which is RFC 6749 §2.3.1's `client_secret_post` method.
fn form(params: &[(&str, &str)], client_secret: Option<&str>) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in params {
        serializer.append_pair(key, value);
    }
    if let Some(secret) = client_secret {
        serializer.append_pair("client_secret", secret);
    }
    serializer.finish()
}

/// Refreshes a stored grant (RFC 6749 §6). A rotating refresh token replaces the stored one.
async fn refresh_grant(
    client_secret: &Option<String>,
    login: &StoredLogin,
    timeout: Duration,
) -> Result<Tokens, String> {
    let refresh_token = login.refresh_token.as_deref().ok_or_else(|| {
        format!(
            "the MCP grant for {} has no refresh token; run `frank mcp login {}`",
            login.label, login.label
        )
    })?;
    let mut params = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", login.client_id.as_str()),
    ];
    if !login.scopes.is_empty() {
        params.push(("scope", login.scopes.as_str()));
    }
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| format!("building the refresh client: {error}"))?;
    let what = format!("token refresh for {}", login.label);
    post_token(
        &client,
        &login.token_url,
        &params,
        client_secret.as_deref(),
        &what,
    )
    .await
}

/// The exclusive `<store>.lock` file, taken with `flock`. A lock a dead process held is released by
/// the kernel, so there is no stale-lock window to wait out.
struct FileLock {
    _file: File,
}

impl FileLock {
    async fn acquire(store_path: &Path, wait: Duration) -> Result<Self, String> {
        let path = lock_path(store_path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|error| format!("creating {}: {error}", dir.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("creating {}: {error}", path.display()))?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { _file: file });
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != ErrorKind::WouldBlock {
                return Err(format!("locking {}: {error}", path.display()));
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "timed out after {}s waiting for {}",
                    wait.as_secs(),
                    path.display()
                ));
            }
            tokio::time::sleep(LOCK_POLL).await;
        }
    }
}

/// How often a refresh retries a lock another holder keeps.
const LOCK_POLL: Duration = Duration::from_millis(25);

fn lock_path(store_path: &Path) -> PathBuf {
    let mut name = store_path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}
