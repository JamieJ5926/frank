//! Network endpoints the sandbox lets a confined command reach. Source: old Frank's
//! `crates/frank_tools/src/network_endpoints.rs` at earlier Frank release `362917b0`, reshaped to take the
//! configured entries instead of reading git and ssh config.

use std::collections::BTreeSet;
use std::net::{IpAddr, ToSocketAddrs};

#[derive(Debug, PartialEq, Eq)]
struct Remote {
    host: String,
    port: u16,
}

/// The resolved endpoints of the configured entries, sorted and deduped. An entry that does not
/// parse, or whose host does not resolve, adds nothing.
pub fn endpoints(entries: &[String]) -> Vec<(IpAddr, u16)> {
    let mut endpoints = BTreeSet::new();
    for entry in entries {
        if let Some(remote) = parse_remote_url(entry.trim()) {
            endpoints.extend(resolve(&remote.host, remote.port));
        }
    }
    endpoints.into_iter().collect()
}

fn parse_remote_url(value: &str) -> Option<Remote> {
    if value.is_empty()
        || value
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }

    let web = value
        .strip_prefix("https://")
        .map(|rest| (rest, 443))
        .or_else(|| value.strip_prefix("http://").map(|rest| (rest, 80)));
    if let Some((rest, default_port)) = web {
        let authority = rest.split('/').next()?;
        if authority.is_empty()
            || authority.contains('@')
            || authority.contains('#')
            || authority.contains('?')
        {
            return None;
        }
        let (host, port) = parse_authority(authority, default_port)?;
        return Some(Remote { host, port });
    }

    if let Some(rest) = value.strip_prefix("ssh://") {
        let authority = rest.split('/').next()?;
        if authority.contains('#') || authority.contains('?') {
            return None;
        }
        let authority = match authority.rsplit_once('@') {
            Some((user, host))
                if !user.is_empty() && !user.contains('@') && !host.contains('@') =>
            {
                host
            }
            Some(_) => return None,
            None => authority,
        };
        if authority.is_empty() {
            return None;
        }
        let (host, port) = parse_authority(authority, 22)?;
        return Some(Remote { host, port });
    }

    // A port-shaped tail is a port, never an SCP path: a port that is not a clean u16 refuses the
    // entry. Any other tail keeps its SCP meaning below.
    if !value.contains('@') {
        if value.starts_with('[') {
            if let Some((_, tail)) = value.split_once("]:")
                && is_port_shaped(tail)
            {
                let (host, port) = parse_authority(value, 22)?;
                return Some(Remote { host, port });
            }
        } else if let Some((host, tail)) = value.split_once(':')
            && !host.contains('/')
            && is_port_shaped(tail)
        {
            let (host, port) = parse_authority(value, 22)?;
            return Some(Remote { host, port });
        }
    }

    // SCP syntax: [user@]host:path. Restrict to a single authority separator;
    // URL-like or shell-like syntax is not accepted here.
    let separator = if value.starts_with('[')
        || value
            .split_once('@')
            .is_some_and(|(_, host)| host.starts_with('['))
    {
        value.find("]:").map(|index| index + 1)?
    } else {
        value.find(':')?
    };
    let (authority, path) = (&value[..separator], &value[separator + 1..]);
    if path.is_empty()
        || path.starts_with('/')
        || path.bytes().any(|b| {
            matches!(
                b,
                b';' | b'&'
                    | b'|'
                    | b'`'
                    | b'$'
                    | b'<'
                    | b'>'
                    | b'('
                    | b')'
                    | b'{'
                    | b'}'
                    | b'\\'
                    | b'\''
                    | b'"'
            )
        })
    {
        return None;
    }
    let (user, authority) = match authority.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !user.contains('@') => (Some(user), host),
        Some(_) => return None,
        None => (None, authority),
    };
    if user.is_some_and(|user| {
        !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    }) || authority.contains('/')
    {
        return None;
    }
    let (host, port) = parse_authority(authority, 22)?;
    Some(Remote { host, port })
}

/// Whether an entry's tail after its colon reads as a port: a digit, `*`, or a sign. Such a tail
/// is parsed as a port whole, so a malformed one refuses the entry.
fn is_port_shaped(tail: &str) -> bool {
    tail.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '*' | '+' | '-'))
}

/// A port in digits only: `u16::from_str` also takes a leading `+`, which is not a port spelling.
fn parse_port(text: &str) -> Option<u16> {
    if text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

fn parse_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.is_empty() || authority.contains('%') || authority.contains('\\') {
        return None;
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (address, suffix) = bracketed.split_once(']')?;
        let ip: IpAddr = address.parse().ok()?;
        if !ip.is_ipv6() {
            return None;
        }
        let port = if suffix.is_empty() {
            default_port
        } else {
            parse_port(suffix.strip_prefix(':')?)?
        };
        (address.to_owned(), port)
    } else {
        if authority.matches(':').count() > 1 {
            return None;
        }
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), parse_port(port)?),
            None => (authority.to_owned(), default_port),
        }
    };
    if port == 0
        || host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.') && host.len() == 1
    {
        return None;
    }
    if host.parse::<IpAddr>().is_err()
        && (!host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            || host
                .split('.')
                .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-')))
    {
        return None;
    }
    Some((host, port))
}

fn resolve(host: &str, port: u16) -> Vec<(IpAddr, u16)> {
    (host, port)
        .to_socket_addrs()
        .map(|addresses| {
            addresses
                .filter(|address| !address.ip().is_unspecified())
                .map(|address| (address.ip(), address.port()))
                .collect()
        })
        .unwrap_or_default()
}
