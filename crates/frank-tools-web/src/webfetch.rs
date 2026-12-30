//! The `webfetch` tool: fetches one http or https URL and returns its text, with HTML converted to
//! markdown. The raw body reads up to `webfetch.maxBodyBytes` and the text is cut at
//! `webfetch.maxBytes`. Loopback, link-local, private and cloud
//! metadata targets are refused, both on the URL and on every resolved address and redirect hop.
//! The page text is returned inside an untrusted-content block naming the final host, with Frank's
//! cut notices after it.
//!
//! Source: the target guard is lifted from old Frank 362917b0, crates/frank_natives/src/fetch.rs
//! (`ipv4_is_blocked`, `ip_is_blocked`, `METADATA_HOSTS`), reshaped onto reqwest's resolver and
//! redirect hooks. The tool itself is new in earlier Frank.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use frank_ai::reqwest::dns::{Addrs, Name, Resolve, Resolving};
use frank_ai::reqwest::header::CONTENT_TYPE;
use frank_ai::reqwest::redirect::Policy;
use frank_ai::reqwest::{self, Response};
use frank_settings::web::WebfetchSettings;
use frank_tool_api::output::text_result;
use frank_tool_api::spill::{Spill, SpillConfig, artifact_url};
use frank_tool_api::untrusted;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::html::html_to_markdown;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("webfetch");

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn entry<C: AsRef<WebfetchSettings> + AsRef<SpillConfig>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<WebfetchSettings> + AsRef<SpillConfig>, H>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let spill_config: &SpillConfig = env.config.as_ref();
    Ok(Some(ToolDefinition {
        tool: Box::new(
            WebfetchTool::new(env.config.as_ref(), env.text.common.aborted.clone()).with_spill(
                Spill::new(&env.limits, spill_config, env.scratch_dir),
                spill_config.spill_max_bytes,
            ),
        ),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str = "Fetch a URL and return its text";

pub struct WebfetchTool {
    max_bytes: usize,
    max_body_bytes: usize,
    allow_private: bool,
    /// The settings `guarded_client` builds the client from, kept until the first fetch.
    settings: WebfetchSettings,
    /// Built on the first fetch, so a turn that never calls webfetch builds no client. Once built,
    /// the connection pool and the guarded resolver live across calls.
    client: OnceLock<reqwest::Client>,
    /// Built once: the description carries the configured byte limit, and `definition` returns a
    /// reference.
    definition: Tool,
    /// The text a cancelled fetch fails with, from the text table.
    aborted: String,
    /// Where a cut result's full text is saved, so the notice can name the handle to read the rest
    /// from. `None` keeps the plain notice.
    spill: Option<Spill>,
    /// The most converted bytes the spill takes whole, from `[bash] spillMaxBytes`.
    spill_cap: usize,
}

/// The one client the URL guards live in: the resolver that refuses a blocked address, the
/// redirect policy that re-checks each hop, and the configured timeout.
pub(crate) fn guarded_client(settings: &WebfetchSettings) -> Result<reqwest::Client> {
    let allow_private = settings.allow_private_hosts;
    reqwest::Client::builder()
        .dns_resolver(Arc::new(GuardedResolver { allow_private }))
        .redirect(redirect_policy(settings.max_redirects, allow_private))
        .timeout(Duration::from_secs(settings.timeout_secs.max(1)))
        // A proxy resolves the target itself, so the resolver guard would never see the address.
        .no_proxy()
        .user_agent(concat!("frank/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| error_chain(&error))
}

impl WebfetchTool {
    pub fn new(config: &WebfetchSettings, aborted: String) -> Self {
        let allow_private = config.allow_private_hosts;
        let max_bytes = config.max_bytes.max(1);
        Self {
            max_bytes,
            max_body_bytes: config.max_body_bytes.max(1),
            allow_private,
            settings: config.clone(),
            client: OnceLock::new(),
            definition: definition(max_bytes, allow_private),
            aborted,
            spill: None,
            spill_cap: 0,
        }
    }

    /// The guarded client, built from the stored settings on first use.
    fn client(&self) -> Result<&reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let built = guarded_client(&self.settings)?;
        Ok(self.client.get_or_init(|| built))
    }

    /// Attaches the spill. `cap` is `[bash] spillMaxBytes`: a converted text longer than it is not
    /// spilled, because the spill file would hold only its head and tail.
    pub fn with_spill(mut self, spill: Spill, cap: usize) -> Self {
        self.spill = Some(spill);
        self.spill_cap = cap;
        self
    }

    async fn fetch(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let raw = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("webfetch needs a url"))?;
        let url = parse_url(raw)?;
        if !self.allow_private && target_is_blocked(&url) {
            bail!(blocked_target(&url));
        }

        let client = self.client()?;
        let request = client.get(url).send();
        let mut response = tokio::select! {
            () = cancel.cancelled() => bail!(self.aborted.clone()),
            result = request => result.map_err(|error| error_chain(&error))?,
        };
        let status = response.status();
        if !status.is_success() {
            let url = response.url();
            if matches!(status.as_u16(), 401 | 403 | 429) && agent_reach_on_path() {
                bail!("Failed to fetch {url}: HTTP {status}; use agent-reach read {url}");
            }
            bail!("Failed to fetch {url}: HTTP {status}");
        }
        // The host only: a redirect lets the page choose the rest of the URL.
        let host = response.url().host_str().unwrap_or_default().to_owned();
        let is_html = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("html"));

        let (body, body_cut) =
            read_capped(&mut response, self.max_body_bytes, cancel, &self.aborted).await?;
        if body.is_empty() {
            return Ok(text_result("(empty response)".to_owned()));
        }
        // Text never holds a NUL byte; a binary file (an image, an archive, a PDF) does, and would
        // reach the model as raw bytes with no word that it is not text.
        if body.contains(&0) {
            let url = response.url();
            bail!("Failed to fetch {url}: the response is binary, not text; webfetch returns text pages only");
        }

        let decoded = match String::from_utf8(body) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        };
        let block_in_body = is_block_page(&decoded);
        let mut text = if is_html {
            html_to_markdown(&decoded)
        } else {
            decoded
        };
        let block_page = block_in_body || is_block_page(&text);
        let notice = if text.len() > self.max_bytes {
            let saved = self
                .spill
                .as_ref()
                .filter(|spill| spill.is_enabled() && text.len() <= self.spill_cap)
                .and_then(|spill| spill.save_result(&text).ok());
            let mut end = self.max_bytes;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            Some(match saved {
                Some(handle) => {
                    let url = artifact_url(&handle);
                    format!(
                        "\n\n[Output exceeded the {} byte limit and was cut; the converted text is saved as {url}. Read the rest with `read {url}:<start>-<end>` using line numbers; content is incomplete]",
                        self.max_bytes
                    )
                }
                None => format!(
                    "\n\n[Output exceeded the {} byte limit and was cut; content is incomplete]",
                    self.max_bytes
                ),
            })
        } else if body_cut {
            Some(format!(
                "\n\n[Response body exceeded the {} byte limit and was cut; content is incomplete]",
                self.max_body_bytes
            ))
        } else {
            None
        };
        let mut result = untrusted::wrap(&host, &text);
        if let Some(notice) = notice {
            result.push_str(&notice);
        }
        if block_page && agent_reach_on_path() {
            let url = response.url();
            result.push_str(&format!("\n\n[This page returned a block or challenge page instead of its content; use agent-reach read {url} to fetch it through agent-reach, and check the text it returns]"));
        }
        Ok(text_result(result))
    }
}

impl AgentTool for WebfetchTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.fetch(args, cancel))
    }
}

fn definition(max_bytes: usize, allow_private: bool) -> Tool {
    let guard = if allow_private {
        ""
    } else {
        " Loopback, link-local, private and cloud metadata targets are refused, including through a redirect."
    };
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "Fetch one http or https URL and return its text. HTML pages are converted to markdown. Output is cut at {max_bytes} bytes; a cut result ends with a notice that the content is incomplete.{guard}",
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Absolute http or https URL to fetch.",
                },
            },
            "required": ["url"],
        }),
    }
}

/// The executable the block-page hint names.
const AGENT_REACH: &str = "agent-reach";

/// Markers of a block or challenge page, matched case-insensitively in the body or the text.
const BLOCK_MARKERS: [&str; 5] = [
    "blocked by network security",
    "prove your humanity",
    "blocked due to a network policy",
    "verifying your browser",
    "js_challenge",
];

/// True when `text` holds a block or challenge marker.
fn is_block_page(text: &str) -> bool {
    BLOCK_MARKERS.iter().any(|marker| {
        text.as_bytes()
            .windows(marker.len())
            .any(|window| window.eq_ignore_ascii_case(marker.as_bytes()))
    })
}

/// True when an `agent-reach` executable is on a `PATH` directory. Checked by a stat, so no child
/// process starts.
fn agent_reach_on_path() -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| is_executable(&dir.join(AGENT_REACH)))
    })
}

/// True when `path` is a file a process can run: a regular file with an execute bit set.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn parse_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|error| anyhow!("Invalid url: {raw}: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("Invalid url: {raw}: only http and https are supported");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Invalid url: {raw}: credentials in the url are not allowed");
    }
    if url.host().is_none() {
        bail!("Invalid url: {raw}: missing host");
    }
    Ok(url)
}

/// Opens every refusal message. `error_chain` looks for it to surface a refusal raised inside a
/// redirect or the resolver.
const BLOCKED_PREFIX: &str = "Blocked target:";

pub(crate) fn blocked_target(url: &Url) -> String {
    format!("{BLOCKED_PREFIX} {url} is a loopback, link-local, private or metadata address")
}

/// Hostnames that resolve to the cloud metadata service. The literal IP is covered by the
/// link-local check in [`ip_is_blocked`].
const METADATA_HOSTS: [&str; 2] = ["metadata.google.internal", "metadata.goog"];

/// True for a URL whose host is a metadata name or a blocked IP literal. Hostnames that are not
/// metadata names pass here; their resolved addresses are checked by [`GuardedResolver`].
pub(crate) fn target_is_blocked(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => METADATA_HOSTS
            .iter()
            .any(|host| name.eq_ignore_ascii_case(host)),
        Some(Host::Ipv4(v4)) => ip_is_blocked(IpAddr::V4(v4)),
        Some(Host::Ipv6(v6)) => ip_is_blocked(IpAddr::V6(v6)),
        None => false,
    }
}

/// True for IPv4 addresses that must never be fetched: loopback, RFC1918 private, link-local,
/// unspecified, broadcast, multicast, and the 100.64.0.0/10 carrier-grade NAT range (which
/// `is_private` does not cover).
fn ipv4_is_blocked(v4: Ipv4Addr) -> bool {
    let [first, second, ..] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        // 0.0.0.0/8 "this network" and 100.64.0.0/10 CGNAT are unroutable and
        // not covered by `is_unspecified` / `is_private`.
        || first == 0
        || (first == 100 && (second & 0xc0) == 64)
}

/// True for IPs that must never be fetched.
///
/// IPv6 needs more than the std predicates: an IPv4-mapped address
/// (`::ffff:127.0.0.1`), the deprecated IPv4-compatible form (`::127.0.0.1`)
/// and a NAT64 translation (`64:ff9b::7f00:1`) all reach the IPv4 stack or a
/// private IPv4 host, so each is unwrapped to its IPv4 address first.
fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_blocked(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ipv4_is_blocked(v4);
            }
            // `::1` and `::` must answer here: the IPv4-compatible unwrap below
            // would read `::1` as 0.0.0.1 and let loopback through.
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            let seg = v6.segments();
            // `::a.b.c.d`: all-zero prefix except the embedded IPv4 tail.
            if seg[..6].iter().all(|s| *s == 0) && (seg[6] != 0 || seg[7] != 0) {
                return ipv4_is_blocked(embedded_ipv4(seg[6], seg[7]));
            }
            // `64:ff9b::/96` (well-known NAT64 prefix) embeds an IPv4 target.
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6].iter().all(|s| *s == 0) {
                return ipv4_is_blocked(embedded_ipv4(seg[6], seg[7]));
            }
            v6.is_unique_local() || v6.is_multicast() || v6.is_unicast_link_local()
        }
    }
}

fn embedded_ipv4(high: u16, low: u16) -> Ipv4Addr {
    let [a, b] = high.to_be_bytes();
    let [c, d] = low.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

fn redirect_policy(max_redirects: u32, allow_private: bool) -> Policy {
    Policy::custom(move |attempt| {
        // `previous` starts with the original URL, so `>` allows exactly `max_redirects` hops.
        if attempt.previous().len() > max_redirects as usize {
            return attempt.error(format!(
                "Too many redirects: maxRedirects = {max_redirects}"
            ));
        }
        if !allow_private && target_is_blocked(attempt.url()) {
            let message = blocked_target(attempt.url());
            return attempt.error(message);
        }
        attempt.follow()
    })
}

/// Resolves names for reqwest and refuses any answer in a blocked range. Reqwest connects to the
/// addresses returned here, so the check and the connection see the same addresses and a DNS
/// rebind between them cannot slip through.
struct GuardedResolver {
    allow_private: bool,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(lookup(name.as_str().to_owned(), self.allow_private))
    }
}

async fn lookup(
    host: String,
    allow_private: bool,
) -> std::result::Result<Addrs, Box<dyn std::error::Error + Send + Sync>> {
    let lookup_host = host.clone();
    let addrs: Vec<SocketAddr> = tokio::task::spawn_blocking(move || {
        (lookup_host.as_str(), 0)
            .to_socket_addrs()
            .map(|addrs| addrs.collect::<Vec<_>>())
    })
    .await
    .map_err(io::Error::other)??;
    let blocked = addrs
        .iter()
        .find(|addr| !allow_private && ip_is_blocked(addr.ip()));
    if let Some(addr) = blocked {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{BLOCKED_PREFIX} {host} resolves to {}, a loopback, link-local, private or metadata address",
                addr.ip()
            ),
        )
        .into());
    }
    let addrs: Addrs = Box::new(addrs.into_iter());
    Ok(addrs)
}

/// Reads the body until it ends or reaches `max_bytes`. The flag is true when bytes were left
/// unread.
async fn read_capped(
    response: &mut Response,
    max_bytes: usize,
    cancel: &CancellationToken,
    aborted: &str,
) -> Result<(Vec<u8>, bool)> {
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => bail!(aborted.to_owned()),
            result = response.chunk() => result.map_err(|error| error_chain(&error))?,
        };
        let Some(chunk) = chunk else {
            return Ok((body, false));
        };
        let room = max_bytes - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
}

/// reqwest's Display omits its source chain, and the resolver and redirect refusals sit in that
/// chain. A refusal is returned on its own so the message starts `Blocked target:`; any other
/// error has its chain joined into the message.
fn error_chain(error: &reqwest::Error) -> anyhow::Error {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if cause_text.starts_with(BLOCKED_PREFIX) {
            return anyhow!(cause_text);
        }
        text.push_str(": ");
        text.push_str(&cause_text);
        source = cause.source();
    }
    anyhow!(text)
}
