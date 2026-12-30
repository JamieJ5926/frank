//! Sign-in for the portal: the one-time code `frank-panel sign-in` makes on the Mac, the devices
//! that have signed in, and the check every request passes before a route answers.
//!
//! A device's key is a random 64-character hex string that only its cookie holds. The devices file
//! keeps a SHA-256 of it, so a copy of the file signs nobody in.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use frank_machine::process_log;
use frank_rpc::daemon::{random_hex, tokens_match};
use frank_rpc::panel::{
    Body, Method, Reply as HttpReply, Request, create_dir_all_private, durable_write_private,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Ask, Portal, Refusal, Reply, Say, Tab};
use crate::settings;

/// The sign-in page, compiled in so a request for it reads no file.
const PAGE: &str = include_str!("../../../../assets/panel/portal/sign-in.html");

/// What the sign-in page may load. Inline script and style are the page's own; nothing else runs,
/// and no other site can frame it.
const PAGE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'; manifest-src 'self'; frame-ancestors 'none'";

const DEVICE_COOKIE: &str = "frank_device";
/// 400 days in seconds: the longest a browser keeps a cookie, so a device stays signed in as long
/// as any browser will hold its cookie.
const DEVICE_COOKIE_MAX_AGE_SECS: u64 = 34_560_000;

/// The folder under the agent directory that holds the portal's files.
const STORE_DIR: &str = "portal";
const DEVICES_FILE: &str = "devices.json";
const CODE_FILE: &str = "code.json";

/// Letters a code is drawn from: no 0, O, 1, I or L, so a code read off a screen is not misread.
/// Its length is 31. A random byte is used only when it is below 248, the largest multiple of 31
/// at or below 256 (31 * 8), so `byte % 31` is uniform; bytes at or above 248 are skipped.
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
const CODE_BYTE_LIMIT: usize = 248;
const CODE_LEN: usize = 8;

const MINUTE_MS: u64 = 60_000;
const DAY_MS: u64 = 86_400_000;
const MAC_NAME: &str = "This Mac";

const PHONE_OFF: &str =
    "This page can only be opened on the Mac. Turn on panel.phone there to use it from your phone.";
const NOT_FROM_PAGE: &str = "That request did not come from the portal page.";
const NOT_SIGNED_IN: &str = "Sign in on this device first.";
const BAD_SIGN_IN: &str = "Send the code and a name for this device.";
const WRONG_CODE: &str = "That code is wrong or too old. Make a new one on the Mac.";
const NO_CODE_READ: &str = "The sign-in code cannot be read on the Mac.";
const NO_DEVICES_READ: &str = "The list of signed-in devices cannot be read on the Mac.";
const NO_DEVICES_SAVE: &str = "The list of signed-in devices cannot be saved on the Mac.";
const NO_KEY: &str = "The Mac could not make a key for this device.";

/// Serializes the one-time code's read and removal, so two tries cannot both use one code.
static CODE_CLAIM: Mutex<()> = Mutex::new(());

/// One signed-in device, as `devices.json` keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    pub added_ms: u64,
    pub last_seen_ms: u64,
    pub key_hash: String,
}

/// The one-time code as `code.json` keeps it: the hash of the code and when it stops working.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodeFile {
    hash: String,
    until_ms: u64,
}

#[derive(Deserialize)]
struct SignInBody {
    code: String,
    device: String,
}

/// The devices that may open the portal, read from and written to `devices.json` in the store.
pub struct Devices {
    file: PathBuf,
    /// Serializes the file's reads and writes within this process.
    file_lock: Mutex<()>,
    /// Each device's last sign-in since its row was last saved. The row is saved at most once a day.
    seen: Mutex<HashMap<String, u64>>,
}

impl Devices {
    pub fn open(store: &Path) -> Self {
        Self {
            file: store.join(DEVICES_FILE),
            file_lock: Mutex::new(()),
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Every signed-in device, with each one's last sign-in as this process saw it. A missing file
    /// is an empty list; a file that cannot be read is an error, and is never replaced.
    pub fn list(&self) -> io::Result<Vec<Device>> {
        let _file = guard(&self.file_lock);
        let seen = guard(&self.seen);
        let mut rows = read_rows(&self.file)?;
        for row in &mut rows {
            if let Some(&at) = seen.get(&row.id) {
                row.last_seen_ms = at;
            }
        }
        Ok(rows)
    }

    /// The device whose key `key` is, with its last sign-in now recorded. `None` when no device
    /// has that key.
    pub fn signed_in(&self, key: &str) -> io::Result<Option<Device>> {
        let hash = sha256_hex(key);
        let _file = guard(&self.file_lock);
        let mut rows = read_rows(&self.file)?;
        let now = now_ms();
        let Some(at) = rows
            .iter()
            .position(|row| tokens_match(&hash, &row.key_hash))
        else {
            return Ok(None);
        };
        guard(&self.seen).insert(rows[at].id.clone(), now);
        if now.saturating_sub(rows[at].last_seen_ms) >= DAY_MS {
            rows[at].last_seen_ms = now;
            write_rows(&self.file, &rows)?;
        }
        let mut device = rows.swap_remove(at);
        device.last_seen_ms = now;
        Ok(Some(device))
    }

    /// Adds a device named `name` whose key is `key`, and returns it.
    pub fn add(&self, name: &str, key: &str) -> io::Result<Device> {
        let _file = guard(&self.file_lock);
        let mut rows = read_rows(&self.file)?;
        let now = now_ms();
        let device = Device {
            id: random_hex()?,
            name: name.to_owned(),
            added_ms: now,
            last_seen_ms: now,
            key_hash: sha256_hex(key),
        };
        rows.push(device.clone());
        write_rows(&self.file, &rows)?;
        guard(&self.seen).insert(device.id.clone(), now);
        Ok(device)
    }

    /// Removes the device `id`. `false` when no device has that id.
    pub fn remove(&self, id: &str) -> io::Result<bool> {
        let _file = guard(&self.file_lock);
        let mut rows = read_rows(&self.file)?;
        let before = rows.len();
        rows.retain(|row| row.id != id);
        if rows.len() == before {
            return Ok(false);
        }
        write_rows(&self.file, &rows)?;
        guard(&self.seen).remove(id);
        Ok(true)
    }
}

/// The portal's folder under the agent directory.
pub fn store(agent_dir: &Path) -> PathBuf {
    agent_dir.join(STORE_DIR)
}

/// Makes a one-time code for the phone and writes its hash and end time to `code.json`. A new code
/// replaces an earlier one. Returns the code as `XXXX-XXXX`.
pub fn new_code() -> anyhow::Result<String> {
    let agent_dir = settings::agent_dir()?;
    let minutes = settings::load(&agent_dir)?.panel.sign_in_minutes;
    let code = random_code()?;
    let file = CodeFile {
        hash: sha256_hex(&code),
        until_ms: now_ms() + minutes * MINUTE_MS,
    };
    let folder = store(&agent_dir);
    create_dir_all_private(&folder)?;
    durable_write_private(&folder.join(CODE_FILE), &serde_json::to_vec(&file)?)?;
    let (head, tail) = code.split_at(CODE_LEN / 2);
    Ok(format!("{head}-{tail}"))
}

/// The code's characters, drawn from the random hex the daemon makes: each byte below
/// `CODE_BYTE_LIMIT` picks one character of the alphabet; the others are skipped. Fresh random
/// hex is drawn while the code is still short.
fn random_code() -> anyhow::Result<String> {
    let mut code = String::with_capacity(CODE_LEN);
    while code.len() < CODE_LEN {
        let hex = random_hex()?;
        for pair in hex.as_bytes().chunks_exact(2) {
            let value = usize::from(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?);
            if value < CODE_BYTE_LIMIT {
                code.push(char::from(CODE_ALPHABET[value % CODE_ALPHABET.len()]));
                if code.len() == CODE_LEN {
                    break;
                }
            }
        }
    }
    Ok(code)
}

/// What a typed code is compared as: capitals, with spaces and dashes left out.
fn normalize(typed: &str) -> String {
    typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// True when `typed` is the code on file and it is still in time. The code stays on file: the caller
/// removes it once its device is saved, and holds `CODE_CLAIM` from this check until then.
fn code_matches(store: &Path, typed: &str) -> io::Result<bool> {
    let bytes = match std::fs::read(store.join(CODE_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let code: CodeFile = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(tokens_match(&sha256_hex(&normalize(typed)), &code.hash) && now_ms() < code.until_ms)
}

/// Removes the code on file, once it has been used.
fn remove_code(store: &Path) -> io::Result<()> {
    std::fs::remove_file(store.join(CODE_FILE))
}

/// Asked before every route. `Some` is the answer to give; `None` lets the request through.
pub fn stop(portal: &Portal, request: &Request) -> Option<HttpReply> {
    // Tailscale Funnel sets this header on every request that comes from the public internet, so
    // a Funnel request is refused before anything else: the portal is for the owner's own devices.
    if request.header("tailscale-funnel-request").is_some() {
        return Some(HttpReply::text(
            "403 Forbidden",
            "Frank's page is only for your own devices.",
        ));
    }
    if !portal.settings.phone && !on_this_mac(request) {
        return Some(phone_off(request));
    }
    if request.method == Method::Post && !from_portal_page(request) {
        return Some(refusal("403 Forbidden", NOT_FROM_PAGE));
    }
    if open_route(request) || on_this_mac(request) || signed_in_cookie(portal, request) {
        return None;
    }
    Some(if request.method == Method::Get && request.path == "/" {
        page_reply()
    } else {
        refusal("401 Unauthorized", NOT_SIGNED_IN)
    })
}

/// `POST /api/sign-in`: a right code in time signs this device in and sets its cookie.
pub fn sign_in(portal: &Portal, request: &Request) -> HttpReply {
    let Ok(body) = serde_json::from_slice::<SignInBody>(&request.body) else {
        return refusal("400 Bad Request", BAD_SIGN_IN);
    };
    // Checked before the code is used: an unreadable list must not spend the code.
    if let Err(error) = portal.devices.list() {
        log_failure(&error);
        return refusal("503 Service Unavailable", NO_DEVICES_READ);
    }
    // Held from the code's check until the code is removed, so two requests cannot both sign a device
    // in with one code. A code is spent only once its device is saved.
    let _claim = guard(&CODE_CLAIM);
    let folder = store(&portal.agent_dir);
    match code_matches(&folder, &body.code) {
        Ok(true) => {}
        Ok(false) => return refusal("401 Unauthorized", WRONG_CODE),
        Err(error) => {
            log_failure(&error);
            return refusal("503 Service Unavailable", NO_CODE_READ);
        }
    }
    let key = match random_hex() {
        Ok(key) => key,
        Err(error) => {
            log_failure(&error);
            return refusal("503 Service Unavailable", NO_KEY);
        }
    };
    let name = match body.device.trim() {
        "" => "This device",
        name => name,
    };
    let device = match portal.devices.add(name, &key) {
        Ok(device) => device,
        Err(error) => {
            log_failure(&error);
            return refusal("503 Service Unavailable", NO_DEVICES_SAVE);
        }
    };
    if let Err(error) = remove_code(&folder) {
        // The code is still on file, so the device is taken back: one code signs in one device.
        log_failure(&error);
        if let Err(error) = portal.devices.remove(&device.id) {
            log_failure(&error);
        }
        return refusal("503 Service Unavailable", NO_CODE_READ);
    }
    let mut reply = HttpReply::json(&json!({"ok": true}));
    reply
        .headers
        .push(("Set-Cookie", device_cookie(&key, request)));
    reply
}

/// The name of the device the request comes from: its signed-in name, or `This Mac`.
pub fn device_name(portal: &Portal, request: &Request) -> String {
    request
        .cookie(DEVICE_COOKIE)
        .and_then(|key| portal.devices.signed_in(key).ok().flatten())
        .map_or_else(|| MAC_NAME.to_owned(), |device| device.name)
}

/// The sign-in tab: its `read` lists the signed-in devices and its `signOut` removes one.
pub const TAB: Tab = Tab {
    name: "sign-in",
    read: Some(read_devices),
    acts: &[("signOut", sign_out)],
    rows: None,
    line: None,
    find: None,
    start: None,
};

fn read_devices(portal: &Portal, _ask: &Ask) -> Result<Reply, Refusal> {
    let devices = portal.devices.list().map_err(|error| unreadable(&error))?;
    let rows: Vec<_> = devices
        .iter()
        .map(|device| {
            json!({
                "id": device.id,
                "name": device.name,
                "addedMs": device.added_ms,
                "lastSeenMs": device.last_seen_ms,
            })
        })
        .collect();
    Ok(Reply::Json(json!({"devices": rows})))
}

fn sign_out(portal: &Portal, say: &Say) -> Result<serde_json::Value, Refusal> {
    let Some(id) = say.body.get("device").and_then(serde_json::Value::as_str) else {
        return Err(Refusal::Bad("Name the device to sign out.".to_owned()));
    };
    match portal.devices.remove(id) {
        Ok(true) => Ok(json!({})),
        Ok(false) => Err(Refusal::Missing(
            "That device is not on the list any more.".to_owned(),
        )),
        Err(error) => Err(unreadable(&error)),
    }
}

fn unreadable(error: &io::Error) -> Refusal {
    log_failure(error);
    Refusal::Down(NO_DEVICES_READ.to_owned())
}

/// Records why a step failed. The page shows the plain sentence; the log keeps the cause.
fn log_failure(error: &io::Error) {
    let _ = process_log::write_line(&format!("frank-panel: sign-in: {error}"));
}

/// Every POST must be JSON sent by the portal page itself: its Origin names the Host it was
/// served on. A missing or `null` Origin is refused.
fn from_portal_page(request: &Request) -> bool {
    let json = request.header("content-type").is_some_and(|kind| {
        kind.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("application/json")
    });
    let same_host = match (request.header("origin"), request.header("host")) {
        (Some(origin), Some(host)) => origin
            .split_once("://")
            .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host)),
        _ => false,
    };
    json && same_host
}

/// The paths anyone may ask for: the sign-in itself, the stylesheet the sign-in page uses, and the
/// web app manifest and icons a phone's home-screen icon loads. The home-screen app may not share
/// the browser's cookies, so these are open before the device signs in; they hold no data.
fn open_route(request: &Request) -> bool {
    match request.method {
        Method::Post => request.path == "/api/sign-in",
        Method::Get => matches!(
            request.path.as_str(),
            "/portal/sign-in.html"
                | "/portal/style.css"
                | "/portal/frank.webmanifest"
                | "/portal/icon-180.png"
                | "/portal/icon-512.png"
        ),
    }
}

/// This Mac itself: a loopback peer asked by a loopback name, through no proxy. Tailscale and other
/// proxies reach the portal from loopback too, so the peer address alone does not count.
fn on_this_mac(request: &Request) -> bool {
    let loopback_name = request
        .header("host")
        .is_some_and(|host| is_loopback_name(host_name(host)));
    let proxied = request.headers.iter().any(|(name, _)| {
        name.starts_with("x-forwarded-") || name.starts_with("tailscale-") || name == "forwarded"
    });
    request.peer.is_loopback() && loopback_name && !proxied
}

/// The name part of a Host header: `[::1]:7717` gives `::1`, `127.0.0.1:7717` gives `127.0.0.1`.
fn host_name(host: &str) -> &str {
    if let Some(bracketed) = host.strip_prefix('[') {
        return bracketed.split(']').next().unwrap_or_default();
    }
    host.split_once(':').map_or(host, |(name, _)| name)
}

pub(super) fn is_localhost_alias(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost")
}

fn is_loopback_name(name: &str) -> bool {
    is_localhost_alias(name) || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// True when the request's device cookie names a device on the list. A list that cannot be read
/// signs nobody in.
fn signed_in_cookie(portal: &Portal, request: &Request) -> bool {
    request
        .cookie(DEVICE_COOKIE)
        .is_some_and(|key| matches!(portal.devices.signed_in(key), Ok(Some(_))))
}

fn device_cookie(key: &str, request: &Request) -> String {
    let secure = if request.header("x-forwarded-proto") == Some("https") {
        "; Secure"
    } else {
        ""
    };
    format!(
        "{DEVICE_COOKIE}={key}; HttpOnly; SameSite=Lax; Path=/; Max-Age={DEVICE_COOKIE_MAX_AGE_SECS}{secure}"
    )
}

fn page_reply() -> HttpReply {
    HttpReply {
        status: "401 Unauthorized",
        kind: "text/html; charset=utf-8",
        headers: vec![
            ("Content-Security-Policy", PAGE_CSP.to_owned()),
            ("Cache-Control", "no-store".to_owned()),
        ],
        body: Body::Bytes(PAGE.as_bytes().to_vec()),
    }
}

/// The answer when the phone is off and the request is not from this Mac: a plain text page for
/// `GET /`, the JSON error for every other request.
fn phone_off(request: &Request) -> HttpReply {
    if request.method == Method::Get && request.path == "/" {
        HttpReply::text("403 Forbidden", PHONE_OFF)
    } else {
        refusal("403 Forbidden", PHONE_OFF)
    }
}

fn refusal(status: &'static str, message: &str) -> HttpReply {
    let mut reply = HttpReply::json(&json!({"error": message}));
    reply.status = status;
    reply
}

/// The devices list in `file`. A missing file is empty; a file that cannot be parsed is an error.
fn read_rows(file: &Path) -> io::Result<Vec<Device>> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn write_rows(file: &Path, rows: &[Device]) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        create_dir_all_private(dir)?;
    }
    durable_write_private(file, &serde_json::to_vec(rows)?).map_err(io::Error::other)
}

fn guard<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
