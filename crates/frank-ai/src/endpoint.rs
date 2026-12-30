//! What every openai-compatible request to a catalog row shares: the client, the URL of one
//! endpoint under the row's `baseUrl`, and the auth and row headers. The chat provider and the
//! media tool both build their requests here, so one row sends the same credential header from
//! either.

use std::ops::Deref;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use frank_types::Model;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::wire::insert_header;

/// Each client holds one HTTP/2 connection per provider address. The lowest stream limit seen is
/// 100 (api.githubcopilot.com), so 16 clients cover 1440 concurrent replies.
const CLIENTS: usize = 16;
/// Spill at 90, below that 100-stream limit, leaving room for unleased short calls.
const STREAMS_PER_CLIENT: usize = 90;
static POOL: LazyLock<[reqwest::Client; CLIENTS]> =
    LazyLock::new(|| std::array::from_fn(|_| reqwest::Client::new()));
/// Live leases per `POOL` slot.
static OPEN: [AtomicUsize; CLIENTS] = [const { AtomicUsize::new(0) }; CLIENTS];

/// The first client, for short non-streaming calls.
pub fn client() -> &'static reqwest::Client {
    &POOL[0]
}

/// A client counted as carrying one stream until this is dropped.
pub struct Lease(usize);

impl Deref for Lease {
    type Target = reqwest::Client;

    fn deref(&self) -> &reqwest::Client {
        &POOL[self.0]
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        OPEN[self.0].fetch_sub(1, Ordering::Relaxed);
    }
}

/// A client for one streaming reply. Fills the first client before the next, so a quiet session
/// keeps reusing one warm connection instead of letting each of several idle out.
pub fn lease() -> Lease {
    let open = |slot: &usize| OPEN[*slot].load(Ordering::Relaxed);
    let slot = (0..CLIENTS)
        .find(|slot| open(slot) < STREAMS_PER_CLIENT)
        .or_else(|| (0..CLIENTS).min_by_key(open))
        .unwrap_or(0);
    OPEN[slot].fetch_add(1, Ordering::Relaxed);
    Lease(slot)
}

/// `path` under the row's `baseUrl`. A `baseUrl` that already ends in `path` is used as is, and a
/// query on the `baseUrl` stays after the joined path.
pub fn url(model: &Model, path: &str) -> String {
    let (base, query) = model
        .base_url
        .split_once('?')
        .map_or((model.base_url.as_str(), None), |(base, query)| {
            (base, Some(query))
        });
    let base = base.trim_end_matches('/');
    let mut url = if base.ends_with(&format!("/{path}")) {
        base.to_owned()
    } else {
        format!("{base}/{path}")
    };
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// Without `apiKeyHeader` or `apiKeyPrefix` the key is sent as a Bearer token. The key lives in
/// the map (replace semantics), never appended by a second `bearer_auth` call, so a row
/// `headers` entry of the same name cannot duplicate it. When the row names `sessionHeader`,
/// the header is always sent: 16 lowercase hex digits of the conversation digest when the
/// request has one, and the stable fallback `0000000000000000` for session-less calls such as
/// the advisor review's transcript call and media tool requests.
pub fn headers(model: &Model, key: &str, session: Option<u64>) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in &model.headers {
        insert_header(&mut map, name, value)?;
    }
    if let Some(name) = model.session_header.as_deref() {
        let value = match session {
            Some(session) => format!("{:016x}", session),
            None => format!("{:016x}", 0u64),
        };
        insert_header(&mut map, name, &value)?;
    }
    let bearer = model.api_key_header.is_none() && model.api_key_prefix.is_none();
    let (name, value) = if bearer {
        ("Authorization", format!("Bearer {key}"))
    } else {
        let name = model.api_key_header.as_deref().unwrap_or("Authorization");
        let prefix = model.api_key_prefix.as_deref().unwrap_or("");
        (name, format!("{prefix}{key}"))
    };
    let name_bytes = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("apiKeyHeader '{name}' is not a valid HTTP header name"))?;
    let mut header_value =
        HeaderValue::from_str(&value).context("the API key is not a valid HTTP header value")?;
    header_value.set_sensitive(true);
    map.insert(name_bytes, header_value);
    Ok(map)
}
