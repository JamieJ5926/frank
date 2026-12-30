//! Streamable HTTP transport for MCP `url` servers. Each message is one POST. The reply is JSON
//! or an SSE stream, and the session id and negotiated protocol version ride on later requests.
//! Ported from pi `packages/mcp/src/transports/streamable-http.ts`@746d995 (:132-174, :194-340);
//! the reply framing follows Frank's `rpc.rs` and `client.rs`@362917b0.

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use frank_ai::reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
};
use frank_ai::reqwest::{Client, Response, StatusCode};
use frank_ai::sse::SseParser;
use serde::Deserialize;
use serde_json::Value;

use super::config::resolve_value;
use super::lock;
use super::oauth::OAuthToken;
use frank_ext_wire::rpc::Message;
use frank_settings::mcp::McpSettings;

const ACCEPT_VALUE: &str = "application/json, text/event-stream";
const MCP_SESSION_ID: HeaderName = HeaderName::from_static("mcp-session-id");
const MCP_PROTOCOL_VERSION: HeaderName = HeaderName::from_static("mcp-protocol-version");

/// How a request that got no answer starts. The cause follows it and can repeat the url.
pub(super) const REQUEST_FAILED: &str = "MCP server request failed: ";
const UNAUTHORIZED: &str = "MCP server requires authentication (HTTP 401)";
const RETURNED_HTTP: &str = "MCP server returned HTTP ";

/// The 401 text that says where a grant comes from.
fn sign_in_hint(server: &str) -> String {
    format!("{UNAUTHORIZED}; run `frank mcp login {server}` to sign in")
}

/// Whether `message` is one of the status texts Frank writes for `server`, with nothing in it that
/// the server wrote.
pub(super) fn is_status_text(message: &str, server: &str) -> bool {
    message == UNAUTHORIZED
        || message == sign_in_hint(server)
        || message
            .strip_prefix(RETURNED_HTTP)
            .is_some_and(|status| status.parse::<u16>().is_ok())
}

/// A failed exchange. `status` is set when the server answered with a failing HTTP status; a
/// transport or framing failure has none.
#[derive(Debug, Clone)]
pub struct HttpError {
    pub status: Option<u16>,
    pub message: String,
}

impl Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl HttpError {
    fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    /// 408, 429 and 5xx are worth another connect attempt. Everything else is final.
    pub fn is_transient(&self) -> bool {
        matches!(self.status, Some(408 | 429 | 500..=599))
    }
}

/// One streamable HTTP connection to an MCP server.
pub struct HttpTransport {
    client: Client,
    /// The row's name, for the sign-in hint a refused request carries.
    server: String,
    url: String,
    headers: HeaderMap,
    /// The stored OAuth grant this server's requests carry. `None` when the row has none, or when
    /// the row sets its own `Authorization` header, which wins.
    auth: Option<Arc<OAuthToken>>,
    session_id: Mutex<Option<String>>,
    protocol_version: OnceLock<String>,
    close_timeout: Duration,
    max_sse_event_bytes: usize,
    max_body_bytes: usize,
}

impl HttpTransport {
    /// Resolves each configured header (`${VAR}` or `!cmd`). A header that does not resolve, or
    /// is not a legal HTTP header, fails here before any request is sent.
    pub async fn new(
        server: &str,
        url: &str,
        headers: &BTreeMap<String, String>,
        app: &frank_config::app::McpConfig,
        auth: Option<Arc<OAuthToken>>,
        caps: &McpSettings,
    ) -> Result<Self, String> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            let description = format!("MCP server \"{server}\" header \"{name}\"");
            let resolved = resolve_value(value, &description, None, app, caps).await?;
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|e| format!("{description} is not a valid header name: {e}"))?;
            let header_value = HeaderValue::from_str(&resolved)
                .map_err(|e| format!("{description} is not a valid header value: {e}"))?;
            map.insert(header_name, header_value);
        }
        Ok(Self {
            client: Client::new(),
            server: server.to_owned(),
            url: url.to_owned(),
            // A configured `Authorization` header is the row's own credential and wins over a
            // stored grant, as the managed OAuth docs of the reference harnesses say.
            auth: auth.filter(|_| !map.contains_key(AUTHORIZATION)),
            headers: map,
            session_id: Mutex::new(None),
            protocol_version: OnceLock::new(),
            close_timeout: Duration::from_millis(app.http_close_timeout_ms),
            max_sse_event_bytes: app.http_max_sse_event_bytes,
            max_body_bytes: caps.max_body_bytes,
        })
    }

    /// Sends a JSON-RPC request and waits for its reply. The outer error is a transport or HTTP
    /// failure. The inner `Err` is the server's JSON-RPC error message.
    pub async fn request(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<Result<Value, String>, HttpError> {
        let mut response = self.post(&Message::request(id, method, params)).await?;
        let status = response.status();
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Err(HttpError::new(
                Some(status.as_u16()),
                format!("MCP server accepted request {method} without a response"),
            ));
        }
        match media_type(&response).as_deref() {
            Some("application/json") => {
                let body = self.read_body(&mut response).await?;
                let value: Value = serde_json::from_slice(&body).map_err(malformed)?;
                reply_in(&value, id).ok_or_else(|| no_reply(id))
            }
            Some("text/event-stream") => {
                read_sse_reply(&mut response, id, self.max_sse_event_bytes).await
            }
            other => Err(HttpError::new(
                Some(status.as_u16()),
                format!(
                    "Unsupported MCP response content type: {}",
                    other.unwrap_or("missing")
                ),
            )),
        }
    }

    /// Reads a JSON reply body of at most `max_body_bytes`. A declared length over the cap fails
    /// before any byte is read, and a body that grows past it fails while it is read.
    async fn read_body(&self, response: &mut Response) -> Result<Vec<u8>, HttpError> {
        let status = response.status().as_u16();
        let too_large = || {
            HttpError::new(
                Some(status),
                format!(
                    "MCP server \"{}\" response body exceeds mcp.responseMaxBytes ({} bytes)",
                    self.server, self.max_body_bytes
                ),
            )
        };
        if response
            .content_length()
            .is_some_and(|len| len > self.max_body_bytes as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if body.len() + chunk.len() > self.max_body_bytes {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Sends a notification. The server acknowledges it without a reply, and any body is discarded.
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), HttpError> {
        self.post(&Message::notification(method, params)).await?;
        Ok(())
    }

    /// Records the version negotiated by `initialize` and sends it on every later request. It is
    /// set once: a later call keeps the first version.
    pub fn set_protocol_version(&self, version: &str) {
        let _ = self.protocol_version.set(version.to_owned());
    }

    /// Ends the session with DELETE when the server issued a session id. Best effort: errors are
    /// dropped, and a slow server is abandoned after `httpCloseTimeoutMs`.
    pub async fn close(&self) {
        if lock(&self.session_id).is_none() {
            return;
        }
        let Ok(mut headers) = self.session_headers() else {
            return;
        };
        // A server that issued a grant expects it on the closing DELETE too. A grant that cannot
        // be read does not stop the close: the DELETE is best effort either way.
        if let Some(auth) = &self.auth
            && let Ok(token) = auth.bearer().await
            && let Ok(value) = header_value(&format!("Bearer {token}"))
        {
            headers.insert(AUTHORIZATION, value);
        }
        let delete = self
            .client
            .delete(self.url.as_str())
            .headers(headers)
            .send();
        let _ = tokio::time::timeout(self.close_timeout, delete).await;
    }

    async fn post(&self, message: &Message) -> Result<Response, HttpError> {
        let response = self.send(message).await?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            // A grant the server no longer accepts is replaced once, so a revoked or rotated
            // access token costs one request rather than the whole run.
            if let Some(auth) = &self.auth {
                let token = auth.refresh_now().await.map_err(|error| {
                    HttpError::new(Some(status.as_u16()), format!("MCP server OAuth: {error}"))
                })?;
                let response = self.send_with(message, &token).await?;
                if response.status() == StatusCode::UNAUTHORIZED {
                    return Err(HttpError::new(
                        Some(StatusCode::UNAUTHORIZED.as_u16()),
                        self.unauthorized(),
                    ));
                }
                return self.accept(response).await;
            }
            return Err(HttpError::new(Some(status.as_u16()), self.unauthorized()));
        }
        self.accept(response).await
    }

    /// The 401 message. A row with no credential of its own is told where a grant comes from, so
    /// the failure is actionable; a row with a configured header names no command, because no
    /// command would fix it.
    fn unauthorized(&self) -> String {
        if self.auth.is_some() || self.headers.contains_key(AUTHORIZATION) {
            return UNAUTHORIZED.to_owned();
        }
        sign_in_hint(&self.server)
    }

    /// POSTs once with the row's headers, and with the stored grant's bearer token when the row
    /// has one. A grant that cannot be read or refreshed fails the request before it is sent.
    async fn send(&self, message: &Message) -> Result<Response, HttpError> {
        let Some(auth) = &self.auth else {
            return self.send_plain(message).await;
        };
        let token = auth
            .bearer()
            .await
            .map_err(|error| HttpError::new(None, format!("MCP server OAuth: {error}")))?;
        self.send_with(message, &token).await
    }

    async fn send_with(&self, message: &Message, token: &str) -> Result<Response, HttpError> {
        let mut headers = self.request_headers()?;
        headers.insert(AUTHORIZATION, header_value(&format!("Bearer {token}"))?);
        self.post_message(message, headers).await
    }

    async fn send_plain(&self, message: &Message) -> Result<Response, HttpError> {
        self.post_message(message, self.request_headers()?).await
    }

    async fn post_message(
        &self,
        message: &Message,
        headers: HeaderMap,
    ) -> Result<Response, HttpError> {
        self.client
            .post(self.url.as_str())
            .headers(headers)
            .json(message)
            .send()
            .await
            .map_err(transport_error)
    }

    /// The reply of a successful POST: its session id is kept, and a non-success status is the
    /// error.
    async fn accept(&self, response: Response) -> Result<Response, HttpError> {
        let status = response.status();
        if !status.is_success() {
            return Err(HttpError::new(
                Some(status.as_u16()),
                format!("{RETURNED_HTTP}{}", status.as_u16()),
            ));
        }
        if let Some(session) = response
            .headers()
            .get(MCP_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
        {
            *lock(&self.session_id) = Some(session.to_owned());
        }
        Ok(response)
    }

    /// The configured headers, with the session id and protocol version layered over them once
    /// they are known. DELETE sends these alone, as pi's `buildHeaders({})` does.
    fn session_headers(&self) -> Result<HeaderMap, HttpError> {
        let mut headers = self.headers.clone();
        if let Some(session) = lock(&self.session_id).clone() {
            headers.insert(MCP_SESSION_ID, header_value(&session)?);
        }
        if let Some(version) = self.protocol_version.get() {
            headers.insert(MCP_PROTOCOL_VERSION, header_value(version)?);
        }
        Ok(headers)
    }

    /// The headers of a POST: the session headers, with `Accept` and `Content-Type` added.
    fn request_headers(&self) -> Result<HeaderMap, HttpError> {
        let mut headers = self.session_headers()?;
        headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_VALUE));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Ok(headers)
    }
}

async fn read_sse_reply(
    response: &mut Response,
    id: u64,
    max_event_bytes: usize,
) -> Result<Result<Value, String>, HttpError> {
    let mut parser = SseParser::message_events(max_event_bytes);
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        let events = parser.push(&chunk).map_err(malformed_stream)?;
        if let Some(reply) = first_reply(&events, id) {
            return Ok(reply);
        }
    }
    let events = parser.finish().map_err(malformed_stream)?;
    first_reply(&events, id).ok_or_else(|| {
        HttpError::new(
            None,
            "MCP response stream failed: stream ended without a response".to_string(),
        )
    })
}

/// The reply to request `id` in the first event that carries one. Events that are not JSON, such
/// as the empty-data priming events MCP servers send, are not replies and are skipped.
fn first_reply(events: &[String], id: u64) -> Option<Result<Value, String>> {
    events.iter().find_map(|event| {
        let value: Value = serde_json::from_str(event).ok()?;
        reply_in(&value, id)
    })
}

/// The reply to request `id` in one decoded payload, which is a message or a batch. Requests
/// and notifications carry a `method` and are never replies.
fn reply_in(value: &Value, id: u64) -> Option<Result<Value, String>> {
    if let Value::Array(items) = value {
        return items.iter().find_map(|item| reply_in(item, id));
    }
    let message = Message::deserialize(value).ok()?;
    if message.method.is_some() || message.id != Some(Value::from(id)) {
        return None;
    }
    Some(match message.error {
        Some(error) => Err(error.message),
        None => Ok(message.result.unwrap_or(Value::Null)),
    })
}

/// The media type of a reply, lowercased, without parameters.
fn media_type(response: &Response) -> Option<String> {
    let value = response.headers().get(CONTENT_TYPE)?.to_str().ok()?;
    Some(value.split(';').next()?.trim().to_ascii_lowercase())
}

fn header_value(value: &str) -> Result<HeaderValue, HttpError> {
    HeaderValue::from_str(value).map_err(malformed)
}

fn transport_error(error: frank_ai::reqwest::Error) -> HttpError {
    // reqwest's Display leaves out the cause, such as a refused connection.
    let mut message = format!("{REQUEST_FAILED}{error}");
    let mut cause = std::error::Error::source(&error);
    while let Some(source) = cause {
        message.push_str(": ");
        message.push_str(&source.to_string());
        cause = source.source();
    }
    HttpError::new(None, message)
}

fn malformed(detail: impl Display) -> HttpError {
    HttpError::new(None, format!("MCP server reply is malformed: {detail}"))
}

/// A stream the SSE parser rejects: bytes that are not UTF-8, or an event over the cap.
fn malformed_stream(error: anyhow::Error) -> HttpError {
    HttpError::new(None, format!("MCP response stream failed: {error}"))
}

fn no_reply(id: u64) -> HttpError {
    malformed(format!("no response to request {id}"))
}
