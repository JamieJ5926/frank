//! The phone part of the setup page: whether his phone can open this page, and at which address.
//!
//! The way in is `tailscale serve`, which passes his own devices' https requests to this program on
//! loopback. This module only reads what Tailscale says. It never changes anything there.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::sign_in::is_localhost_alias;
use super::{Ask, Portal, Refusal, Reply, Tab};

/// The https port, the one an address with no port means. `serve` can pass this page on another
/// https port too; the port it uses comes from `serve status --json`.
const HTTPS_PORT: u16 = 443;

pub const TAB: Tab = Tab {
    name: "phone",
    read: Some(read),
    acts: &[],
    rows: None,
    line: None,
    find: None,
    start: None,
};

/// The one thing to tell him, the first that applies in this order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum State {
    /// Tailscale passes this page on without marking the requests, or to the whole internet.
    Unsafe,
    /// `panel.phone` is off.
    Off,
    NotRunning,
    SignedOut,
    /// `serve` does not point at this page.
    NotServed,
    /// The page would refuse the address: its name is not in `panel.allowedHosts`.
    NameMissing,
    On,
}

/// Whether Tailscale can carry a request now.
#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Tailscale {
    NotRunning,
    SignedOut,
    Running,
}

/// The part of `tailscale status --json` read here. The rest names accounts and other devices.
#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Status {
    backend_state: String,
    #[serde(rename = "Self")]
    this: Option<Node>,
}

#[derive(Deserialize)]
struct Node {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
}

/// The part of `tailscale serve status --json` read here. A `serve` left running in a terminal is
/// under `Foreground`, and one for a named service under `Services`, each in this same shape.
#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Serve {
    #[serde(rename = "TCP")]
    tcp: BTreeMap<String, Port>,
    /// By `<name>:<port>`.
    web: BTreeMap<String, Site>,
    /// The `<name>:<port>` keys the whole internet can open.
    allow_funnel: BTreeMap<String, bool>,
    foreground: BTreeMap<String, Serve>,
    services: BTreeMap<String, Serve>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Port {
    #[serde(rename = "HTTPS")]
    https: bool,
    #[serde(rename = "TCPForward")]
    tcp_forward: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Site {
    /// By path.
    handlers: BTreeMap<String, Handler>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Handler {
    proxy: String,
}

impl Serve {
    /// This configuration and every one inside it.
    fn all(&self) -> Vec<&Serve> {
        let mut found = vec![self];
        for inner in self.foreground.values().chain(self.services.values()) {
            found.extend(inner.all());
        }
        found
    }

    /// The https port where `https://<name>:<port>/` is this page, if any. Only 443 and the port
    /// in `panel.listen` are ports the server admits a Host header on.
    fn https_port(&self, name: &str, listen: SocketAddr) -> Option<u16> {
        let prefix = format!("{name}:");
        self.all().iter().find_map(|serve| {
            serve.web.iter().find_map(|(address, site)| {
                let port = address.strip_prefix(&prefix)?.parse::<u16>().ok()?;
                if (port == HTTPS_PORT || port == listen.port())
                    && serve
                        .tcp
                        .get(&port.to_string())
                        .is_some_and(|entry| entry.https)
                    && site
                        .handlers
                        .get("/")
                        .is_some_and(|handler| is_this_page(&handler.proxy, listen))
                {
                    Some(port)
                } else {
                    None
                }
            })
        })
    }

    /// Whether this page is passed on in a way the sign-in cannot stand behind: as raw bytes, which
    /// carry no forwarding header and so can pass for this Mac, or to the whole internet.
    fn is_unsafe(&self, listen: SocketAddr) -> bool {
        let all = self.all();
        let raw = all
            .iter()
            .flat_map(|serve| serve.tcp.values())
            .any(|port| is_this_page(&port.tcp_forward, listen));
        let public = all
            .iter()
            .flat_map(|serve| &serve.web)
            .any(|(address, site)| {
                all.iter()
                    .any(|serve| serve.allow_funnel.get(address) == Some(&true))
                    && site
                        .handlers
                        .values()
                        .any(|handler| is_this_page(&handler.proxy, listen))
            });
        raw || public
    }
}

/// `GET /api/phone`.
fn read(portal: &Portal, _ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let listen = portal
        .bound_listen
        .get()
        .or_else(|| portal.settings.listen.parse().ok())
        .ok_or_else(|| Refusal::Down("panel.listen is not an address and a port.".to_owned()))?;

    let program = program();
    let status: Status = program
        .as_deref()
        .and_then(|program| ask(program, &["status", "--json"]))
        .unwrap_or_default();
    let tailscale = match status.backend_state.as_str() {
        "Running" => Tailscale::Running,
        "NeedsLogin" | "NeedsMachineAuth" => Tailscale::SignedOut,
        _ => Tailscale::NotRunning,
    };
    let serve: Serve = program
        .as_deref()
        .filter(|_| tailscale == Tailscale::Running)
        .and_then(|program| ask(program, &["serve", "status", "--json"]))
        .unwrap_or_default();
    let name = status
        .this
        .map(|node| node.dns_name.trim_end_matches('.').to_owned())
        .filter(|name| !name.is_empty() && tailscale == Tailscale::Running);
    let port = name.as_deref().and_then(|name| serve.https_port(name, listen));
    let served = port.is_some();
    let name_allowed = name.as_deref().is_some_and(|name| {
        portal
            .settings
            .allowed_hosts
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name))
    });

    let state = if serve.is_unsafe(listen) {
        State::Unsafe
    } else if !portal.settings.phone {
        State::Off
    } else {
        match tailscale {
            Tailscale::NotRunning => State::NotRunning,
            Tailscale::SignedOut => State::SignedOut,
            Tailscale::Running if !served => State::NotServed,
            Tailscale::Running if !name_allowed => State::NameMissing,
            Tailscale::Running => State::On,
        }
    };
    Ok(Reply::Json(json!({
        "state": state,
        "on": portal.settings.phone,
        "tailscale": tailscale,
        "served": served,
        "address": name.map(|name| match port {
            Some(port) if port != HTTPS_PORT => format!("https://{name}:{port}"),
            _ => format!("https://{name}"),
        }),
        "codeCommand": code_command(),
    })))
}

/// Whether a `serve` target, `http://127.0.0.1:7717` or `127.0.0.1:7717`, is the address this
/// program listens on.
fn is_this_page(target: &str, listen: SocketAddr) -> bool {
    let target = target.strip_prefix("http://").unwrap_or(target);
    let target = target.strip_suffix('/').unwrap_or(target);
    let Some((host, port)) = target.rsplit_once(':') else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    port.parse::<u16>() == Ok(listen.port())
        && if is_localhost_alias(host) {
            listen.ip().is_loopback()
        } else {
            host.parse::<IpAddr>() == Ok(listen.ip())
        }
}

/// Tailscale's own program: `tailscale` on the PATH, else the program of the Tailscale app that is
/// running, which takes the same commands. `None` when neither is there.
fn program() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("tailscale"))
            .find(|file| file.is_file())
    });
    on_path.or_else(|| {
        let running = Command::new("ps")
            .args(["-axo", "comm="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        String::from_utf8_lossy(&running.stdout)
            .lines()
            .map(|line| PathBuf::from(line.trim()))
            .find(|file| file.is_absolute() && file.file_name() == Some(OsStr::new("Tailscale")))
    })
}

/// One read-only question to Tailscale. `None` when it gives no JSON, as when it is not running.
fn ask<T: serde::de::DeserializeOwned>(program: &Path, args: &[&str]) -> Option<T> {
    let answer = Command::new(program)
        .args(args)
        // The Mac app's program opens its window instead when no terminal started it.
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    serde_json::from_slice(&answer.stdout).ok()
}

/// What to type on the Mac for a sign-in code: this same program by its path, since it need not be
/// on the PATH. The home folder is written `~`, so the page shows no account name.
fn code_command() -> String {
    let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("frank-panel"));
    let short = std::env::var_os("HOME")
        .and_then(|home| program.strip_prefix(home).ok().map(Path::to_path_buf));
    match short {
        Some(rest) => format!("~/{} sign-in", rest.display()),
        None => format!("{} sign-in", program.display()),
    }
}
