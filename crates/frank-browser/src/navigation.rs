//! Navigation guard shared by the CDP page path: a [`NavigationPolicy`] the browser session
//! consults before it ever hands a URL to Chromium, and on every hop Chromium pauses.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/navigation.rs. The guard used to defer
//! its address decision to `frank_natives::fetch::preflight`, which does not exist in the v2 tree,
//! so the classification is lifted from crates/frank_natives/src/fetch.rs (`ipv4_is_blocked`,
//! `ip_is_blocked`, `METADATA_HOSTS`, `check_host_with`) onto this module.
//!
//! The default policy: http(s) only, no userinfo, and every address must be routable. RFC1918,
//! link-local, CGNAT, documentation, multicast and the cloud metadata hosts all fail closed.
//! Loopback (127.0.0.0/8, ::1 and their IPv4-mapped forms) fails closed unless the caller passes
//! `allow_loopback`. Only two callers pass it: a tool call that names the address, and a request a
//! page on loopback makes or is redirected to from loopback (see [`LoopbackContext`]).
//! Loopback named by a tool call (and the names that resolve to them) is allowed, so a page on this machine opens.
//! A public page that redirects, navigates, scripts, fetches or embeds a loopback target is refused;
//! WebSocket connections are not checked. A custom
//! hosts-file name that points to loopback loads only the document the tool asked for, not its
//! own assets, because those come from a page whose address is not a loopback literal. Nothing in
//! the process environment or in a session call relaxes the policy.
//!
//! A DNS name is resolved twice before the hop is allowed. A second answer that is blocked, or
//! that the first lookup did not return, is refused. Rewriting the continued URL to the pinned
//! address makes Chromium check the certificate against that address, so a public name fails to
//! load; the second lookup is the refusal instead. The guard never fails open.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::time::Duration;

use serde_json::Value;

/// A parsed host: an IPv4 literal, an IPv6 literal (brackets stripped), or a lowercased DNS
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    V4(Ipv4Addr),
    V6(Ipv6Addr),
    Name(String),
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(v4) => write!(f, "{v4}"),
            Self::V6(v6) => write!(f, "[{v6}]"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

/// Navigation gate for CDP page sessions. [`Clone`] is derived so each page can hold its own
/// copy.
#[derive(Debug, Clone, Default)]
pub struct NavigationPolicy {}

impl NavigationPolicy {
    /// Gate one navigation hop. Its host is classified, with DNS resolution on a blocking thread
    /// so the async worker never stalls on `getaddrinfo`. Every failure is returned to the caller;
    /// the guard never suppresses a block and never fails open.
    /// `limit` bounds the DNS lookups; a lookup still running at the limit is refused.
    /// `allow_loopback` admits 127.0.0.0/8 and ::1; the caller decides whether that is allowed.
    pub async fn check(
        &self,
        url: &str,
        limit: Duration,
        allow_loopback: bool,
    ) -> Result<(), String> {
        self.check_resolving(url, limit, allow_loopback, system_resolve)
            .await
    }

    /// [`check`](Self::check) with the resolver passed in, so a test can script a slow lookup.
    ///
    /// A lookup still running at `limit` is refused, which fails closed. The blocking thread that
    /// runs it is NOT cancelled: `spawn_blocking` cannot stop `getaddrinfo`, so the thread stays
    /// busy until the OS resolver returns. That bound is the OS resolver's own timeout, which this
    /// crate does not set. Repeated slow lookups can hold blocking-pool threads for that long;
    /// no outstanding-lookup cap is applied here.
    pub(crate) async fn check_resolving(
        &self,
        url: &str,
        limit: Duration,
        allow_loopback: bool,
        resolve: fn(&str) -> Result<Vec<IpAddr>, String>,
    ) -> Result<(), String> {
        let host = parse_host(url)?;
        let shown = host.to_string();
        let lookup = tokio::task::spawn_blocking(move || {
            check_host_with(&host, allow_loopback, resolve)
        });
        match tokio::time::timeout(limit, lookup).await {
            Ok(joined) => {
                joined.map_err(|err| format!("navigation guard task failed: {err}"))?
            }
            Err(_) => Err(format!(
                "navigation guard: DNS for {shown} did not answer within {limit:?}"
            )),
        }
    }
}

/// Refuse a host whose address cannot be routed on the public internet.
///
/// A name is resolved twice. Every address of both answers must pass, the second answer must be
/// non-empty, and every second address must appear in the first, so a later answer of a new
/// address (a rebind) is refused.
fn check_host_with(
    host: &Host,
    allow_loopback: bool,
    resolve: impl Fn(&str) -> Result<Vec<IpAddr>, String>,
) -> Result<(), String> {
    match host {
        Host::V4(v4) => {
            if ipv4_is_blocked(*v4, allow_loopback) {
                return Err(blocked(host));
            }
            Ok(())
        }
        Host::V6(v6) => {
            if ipv6_is_blocked(*v6, allow_loopback) {
                return Err(blocked(host));
            }
            Ok(())
        }
        Host::Name(name) => {
            if METADATA_HOSTS
                .iter()
                .any(|metadata| name.eq_ignore_ascii_case(metadata))
            {
                return Err(blocked(host));
            }
            let first = resolve(name)?;
            let second = resolve(name)?;
            for ip in first.iter().chain(second.iter()) {
                if ip_is_blocked(*ip, allow_loopback) {
                    return Err(format!("blocked network target: {name} resolves to {ip}"));
                }
            }
            for ip in &second {
                if !first.contains(ip) {
                    return Err(format!("blocked network target: {name} resolves to {ip}"));
                }
            }
            Ok(())
        }
    }
}

/// Resolve a name to its addresses. An empty answer is an error, so a name that does not resolve
/// is refused rather than allowed.
fn system_resolve(name: &str) -> Result<Vec<IpAddr>, String> {
    let addresses: Vec<IpAddr> = (name, 0u16)
        .to_socket_addrs()
        .map_err(|err| format!("dns resolve {name}: {err}"))?
        .map(|address| address.ip())
        .collect();
    if addresses.is_empty() {
        return Err(format!("dns resolve {name}: no addresses"));
    }
    Ok(addresses)
}

fn blocked(host: &Host) -> String {
    format!("blocked network target: {host}")
}

/// Hostnames that resolve to the cloud metadata service. The literal `169.254.169.254` needs no
/// entry here: it is link-local, so [`ipv4_is_blocked`] refuses it as an address.
const METADATA_HOSTS: [&str; 2] = ["metadata.google.internal", "metadata.goog"];

/// True for IPv4 addresses that must never be navigated to: RFC1918 private, link-local,
/// unspecified, broadcast, multicast, documentation, and the unroutable ranges the std predicates
/// miss (`0.0.0.0/8` "this network", `100.64.0.0/10` carrier-grade NAT). Loopback (`127.0.0.0/8`)
/// is blocked unless `allow_loopback`.
fn ipv4_is_blocked(v4: Ipv4Addr, allow_loopback: bool) -> bool {
    let [first, second, ..] = v4.octets();
    (v4.is_loopback() && !allow_loopback)
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || first == 0
        || (first == 100 && (second & 0xc0) == 64)
}

/// True for IPv6 addresses that must never be navigated to. Loopback (`::1`) is blocked unless
/// `allow_loopback`.
///
/// The std predicates are not enough: an IPv4-mapped address (`::ffff:127.0.0.1`), the deprecated
/// IPv4-compatible form (`::127.0.0.1`) and a NAT64 translation (`64:ff9b::7f00:1`) all reach the
/// IPv4 stack or a private IPv4 host, so each is unwrapped to its IPv4 address first.
fn ipv6_is_blocked(v6: Ipv6Addr, allow_loopback: bool) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return ipv4_is_blocked(v4, allow_loopback);
    }
    // `::1` must answer here, before the IPv4-compatible unwrap below would read it as 0.0.0.1 and
    // refuse it. `::` is unspecified and is refused.
    if v6.is_loopback() {
        return !allow_loopback;
    }
    if v6.is_unspecified() {
        return true;
    }
    let segments = v6.segments();
    // `::a.b.c.d`: an all-zero prefix except the embedded IPv4 tail.
    if segments[..6].iter().all(|segment| *segment == 0) && (segments[6] != 0 || segments[7] != 0) {
        return ipv4_is_blocked(embedded_ipv4(segments[6], segments[7]), allow_loopback);
    }
    // `64:ff9b::/96` (well-known NAT64 prefix) embeds an IPv4 target.
    if segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2..6].iter().all(|segment| *segment == 0)
    {
        return ipv4_is_blocked(embedded_ipv4(segments[6], segments[7]), allow_loopback);
    }
    v6.is_unique_local()
        || v6.is_multicast()
        // 2001:db8::/32 documentation, checked by segment: `Ipv6Addr::is_documentation` is still
        // unstable (the `ip` feature).
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // fe80::/10 unicast link-local, checked by segment because no std predicate covers it.
        || (segments[0] & 0xffc0) == 0xfe80
}

fn ip_is_blocked(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_blocked(v4, allow_loopback),
        IpAddr::V6(v6) => ipv6_is_blocked(v6, allow_loopback),
    }
}

/// True for an http(s) URL whose host is a loopback literal: `localhost`, a name ending in
/// `.localhost`, or an IP literal in 127.0.0.0/8, `::1` or `::ffff:127.0.0.0/8`. A name is never
/// resolved here, so a public name that points to loopback is not a loopback page.
pub(crate) fn is_loopback_literal(url: &str) -> bool {
    let Ok(host) = parse_host(url) else {
        return false;
    };
    match host {
        Host::V4(v4) => v4.is_loopback(),
        Host::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Host::Name(name) => name == "localhost" || name.ends_with(".localhost"),
    }
}

/// The state the loopback rule reads from one CDP page: the URL of the last navigation a tool
/// call sent (the grant), the main frame and the committed document of each frame, and which
/// frames are children. The actor owns one and feeds it the page's own events.
#[derive(Debug, Default)]
pub(crate) struct LoopbackContext {
    grant: Option<String>,
    main: Option<String>,
    documents: HashMap<String, String>,
    children: HashSet<String>,
}

impl LoopbackContext {
    /// Record a `Page.navigate` the actor sent for a tool call. A newer one replaces the grant.
    pub(crate) fn navigate(&mut self, url: &str) {
        self.grant = Some(url.to_owned());
    }

    /// Drop the grant once the tool call's `Page.navigate` has answered, so a later page cannot
    /// inherit it.
    pub(crate) fn clear_grant(&mut self) {
        self.grant = None;
    }

    /// Record a child frame from `Page.frameAttached`.
    pub(crate) fn frame_attached(&mut self, params: &Value) {
        if let Some(frame) = params.get("frameId").and_then(Value::as_str) {
            self.children.insert(frame.to_owned());
        }
    }

    /// Record a committed document from `Page.frameNavigated`. A main-frame commit forgets every
    /// child frame.
    pub(crate) fn frame_navigated(&mut self, params: &Value) {
        let Some(frame) = params.pointer("/frame/id").and_then(Value::as_str) else {
            return;
        };
        let url = params
            .pointer("/frame/url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if params.pointer("/frame/parentId").is_some() {
            self.children.insert(frame.to_owned());
        } else {
            self.main = Some(frame.to_owned());
            self.children.clear();
            self.documents.clear();
        }
        self.documents.insert(frame.to_owned(), url.to_owned());
    }

    /// The committed URL of the main frame, as the last `Page.frameNavigated` reported it. `None`
    /// before the first main-frame commit.
    pub(crate) fn main_url(&self) -> Option<String> {
        self.main
            .as_ref()
            .and_then(|main| self.documents.get(main))
            .cloned()
    }

    /// Whether a first-hop request (not a redirect) may reach loopback. A `Document` of the main
    /// frame whose URL is the granted tool navigation consumes the grant. Otherwise the request
    /// must come from a loopback page: the main document, the requesting frame's document (when it
    /// has one other than about:blank) and the `Referer`, when present, are all loopback literals.
    pub(crate) fn first_hop_allows(&mut self, params: &Value) -> bool {
        let Some(frame) = params.get("frameId").and_then(Value::as_str) else {
            return false;
        };
        let url = params
            .pointer("/request/url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let main_document = !self.children.contains(frame)
            && params.get("resourceType").and_then(Value::as_str) == Some("Document");
        if main_document
            && self
                .grant
                .as_deref()
                .is_some_and(|granted| same_url(granted, url))
        {
            self.grant = None;
            return true;
        }
        self.loopback_page(frame, params)
    }

    fn loopback_page(&self, frame: &str, params: &Value) -> bool {
        let Some(main) = self.main.as_ref().and_then(|main| self.documents.get(main)) else {
            return false;
        };
        if !is_loopback_literal(main) {
            return false;
        }
        if let Some(document) = self.documents.get(frame)
            && document != "about:blank"
            && !is_loopback_literal(document)
        {
            return false;
        }
        referer(params).is_none_or(is_loopback_literal)
    }
}

/// The `Referer` header of a paused request, matched without regard to case.
fn referer(params: &Value) -> Option<&str> {
    params
        .pointer("/request/headers")?
        .as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("referer"))
        .and_then(|(_, value)| value.as_str())
}

/// Whether two URLs name the same document. Both are parsed with the WHATWG URL rules Chromium
/// uses, the fragment is dropped, and the serialized forms are compared. A side that does not parse
/// names no document, so it is not the same.
fn same_url(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(mut a), Ok(mut b)) => {
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        }
        _ => false,
    }
}

fn embedded_ipv4(high: u16, low: u16) -> Ipv4Addr {
    let [a, b] = high.to_be_bytes();
    let [c, d] = low.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// Parse the host of an http(s) URL, mirroring the native fetch parser (same scheme, userinfo,
/// bracketed-IPv6 and port rules) so the guard is never looser than the checker it replaced.
fn parse_host(url: &str) -> Result<Host, String> {
    if url
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(format!("url contains whitespace/control bytes: {url}"));
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("missing scheme: {url}"))?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return Err(format!("only http or https allowed: {url}"));
    }
    let authority = match rest.find('/') {
        Some(i) => &rest[..i],
        None => rest,
    };
    if authority.contains('@') {
        return Err(format!("userinfo not allowed: {url}"));
    }
    let host = if let Some(inner) = authority.strip_prefix('[') {
        let end = inner
            .find(']')
            .ok_or_else(|| format!("bad ipv6 literal: {url}"))?;
        let tail = &inner[end + 1..];
        if !tail.is_empty() {
            let p = tail
                .strip_prefix(':')
                .ok_or_else(|| format!("bad port: {url}"))?;
            check_port(p).ok_or_else(|| format!("bad port: {url}"))?;
        }
        let v6: Ipv6Addr = inner[..end]
            .parse()
            .map_err(|_| format!("bad ipv6 literal: {url}"))?;
        Host::V6(v6)
    } else {
        if authority.ends_with(':') {
            return Err(format!("bad port: {url}"));
        }
        let raw_host = match authority.rsplit_once(':') {
            // An all-digit tail after the last colon is a port; a non-numeric tail stays part of
            // the hostname and is rejected below.
            Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => {
                check_port(p).ok_or_else(|| format!("bad port: {url}"))?;
                h
            }
            _ => authority,
        };
        if raw_host.is_empty() || raw_host.contains(':') {
            return Err(format!("missing host: {url}"));
        }
        if let Ok(v4) = raw_host.parse::<Ipv4Addr>() {
            Host::V4(v4)
        } else {
            Host::Name(raw_host.to_ascii_lowercase())
        }
    };
    Ok(host)
}

/// Accept a 1-5 digit port in 1..=65535; reject empty, zero, and overflow.
fn check_port(p: &str) -> Option<u16> {
    if p.is_empty() || p.len() > 5 {
        return None;
    }
    let n: u32 = p.parse().ok()?;
    if n == 0 || n > 65535 {
        None
    } else {
        Some(n as u16)
    }
}

