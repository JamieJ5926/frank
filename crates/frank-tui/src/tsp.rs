//! The TSP hello probe and the inbox for the terminal's TSP frames. A TSP frame is an APC,
//! `ESC _ tsp ; verb ; body ESC \`. The startup probe asks for the native surface with a hello
//! frame, and the input pump takes every complete frame out of the tty stream into the inbox, so a
//! reply never reaches the key reader.

use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

/// The head of every TSP frame: `ESC _ tsp ;`.
const HEAD: &[u8] = b"\x1b_tsp;";

/// The string terminator that ends a frame: `ESC \`.
const ST: &[u8] = b"\x1b\\";

/// Frames the input pump took out of the tty stream, in arrival order, until the chat reads them.
static INBOUND: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// Woken when the pump takes a frame while the native surface is on, so the chat's idle loop applies an edit Tern sent without a key.
static INBOUND_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Whether the startup probe got a hello reply, so the terminal is a native surface.
static NATIVE: AtomicBool = AtomicBool::new(false);

/// Whether the pump keeps the frames it takes out of the stream while the startup probe waits for its answer.
/// After the probe the pump keeps none (see `push_inbound`); any other frame is dropped at once.
static COLLECTING: AtomicBool = AtomicBool::new(false);

/// What the bytes at the start of the tty stream hold, as the input pump reads them.
#[derive(Debug, PartialEq, Eq)]
pub enum Scan {
    /// A complete frame, with its length in bytes.
    Complete(usize),
    /// The start of a frame whose `ESC \` has not arrived yet.
    Partial,
    /// The first bytes of the head (`ESC`, `ESC _`, ...) with the rest not in yet.
    Prefix,
    /// Not a TSP frame.
    Other,
}

/// The hello query the startup probe writes. It advertises the `send` and `edit` features: `ESC _ tsp ; q ; {"q":"hello","v":[1],"app":"frank","features":["send","edit"]} ESC \`.
pub fn hello_query() -> Vec<u8> {
    frame(
        "q",
        r#"{"q":"hello","v":[1],"app":"frank","features":["send","edit"]}"#,
    )
}

/// The largest part a TSP message carries, parameters included: the `apc` limit, 65 536 bytes (`tern docs
/// protocol/transport`, Chunking). A longer body goes out in chunks of at most this size.
const PART_LIMIT: usize = 65_536;

/// The chunk id every chunked message carries. Each message's chunks go out back to back, so one id serves them all.
const CHUNK_ID: &str = "k1";

/// A TSP frame: `ESC _ tsp ; verb ; body ESC \`. A body over `PART_LIMIT` is split into chunks, each `ESC _ tsp ; verb ;
/// c=ID ; m=1 ; part ESC \` with the last `ESC _ tsp ; verb ; c=ID ; part ESC \`, back to back in the one returned buffer.
pub fn frame(verb: &str, body: &str) -> Vec<u8> {
    let bytes = body.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + HEAD.len() + verb.len() + ST.len() + 16);
    if bytes.len() <= PART_LIMIT {
        push_part(&mut out, verb, "", bytes);
        return out;
    }
    // A blob's `mime=image/png;` parameter must stay in the first part, so the first split comes after it.
    let mut floor = if bytes.starts_with(b"mime=") {
        bytes.iter().position(|&b| b == b';').map_or(0, |at| at + 1)
    } else {
        0
    };
    let middle = format!("c={CHUNK_ID};m=1;");
    let last = format!("c={CHUNK_ID};");
    let mut rest = bytes;
    while rest.len() + last.len() > PART_LIMIT {
        let cut = split_point(rest, PART_LIMIT - middle.len(), floor);
        push_part(&mut out, verb, &middle, &rest[..cut]);
        rest = &rest[cut..];
        floor = 0;
    }
    push_part(&mut out, verb, &last, rest);
    out
}

/// Writes one part, `ESC _ tsp ; verb ; params part ESC \`.
fn push_part(out: &mut Vec<u8>, verb: &str, params: &str, part: &[u8]) {
    out.extend_from_slice(HEAD);
    out.extend_from_slice(verb.as_bytes());
    out.push(b';');
    out.extend_from_slice(params.as_bytes());
    out.extend_from_slice(part);
    out.extend_from_slice(ST);
}

/// Where a chunk of `rest` ends, at most `limit` bytes in and after `floor`: the last byte in that range that is not
/// A-Z a-z 0-9 `_` or `-`, so the next chunk never starts with a parameter-shaped segment (`tern docs
/// protocol/transport`, Chunking). A part with no such byte is cut at `limit`. The cut may split a UTF-8 character.
fn split_point(rest: &[u8], limit: usize, floor: usize) -> usize {
    (floor.max(1)..=limit)
        .rev()
        .find(|&at| !(rest[at].is_ascii_alphanumeric() || rest[at] == b'_' || rest[at] == b'-'))
        .unwrap_or(limit)
}

/// Scans the start of `bytes` for a TSP frame.
pub fn scan(bytes: &[u8]) -> Scan {
    if bytes.is_empty() {
        return Scan::Other;
    }
    if bytes.len() < HEAD.len() {
        return if HEAD.starts_with(bytes) {
            Scan::Prefix
        } else {
            Scan::Other
        };
    }
    if !bytes.starts_with(HEAD) {
        return Scan::Other;
    }
    match bytes[HEAD.len()..]
        .windows(ST.len())
        .position(|window| window == ST)
    {
        Some(at) => Scan::Complete(HEAD.len() + at + ST.len()),
        None => Scan::Partial,
    }
}

/// Sets whether the pump keeps the frames it takes (`true` while the startup probe waits for its answer).
pub fn collect(on: bool) {
    COLLECTING.store(on, Ordering::SeqCst);
}

/// Hands a complete frame to the inbox while the probe collects. While the native surface is on, the
/// frame is not kept here (`tsp_flow::observe` keeps the `edit` event) and only the chat is woken.
/// Any other frame is dropped.
pub fn push_inbound(frame: Vec<u8>) {
    if COLLECTING.load(Ordering::SeqCst) {
        INBOUND
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(frame);
    }
    if NATIVE.load(Ordering::SeqCst) {
        INBOUND_WAKE.notify_one();
    }
}

/// Resolves when the pump has kept a frame. The chat's idle loop awaits it, so an edit Tern sent is
/// applied without a key.
pub async fn inbound_ready() {
    INBOUND_WAKE.notified().await;
}

/// Takes every frame in the inbox.
pub fn take_inbound() -> Vec<Vec<u8>> {
    mem::take(&mut *INBOUND.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Whether one of `frames` is a hello reply that speaks version 1: it holds `"r":"hello"` and the
/// scalar `"v":1` as a whole token, so `"v":10` does not count.
pub fn hello_supported(frames: &[Vec<u8>]) -> bool {
    frames.iter().any(|frame| {
        let text = String::from_utf8_lossy(frame);
        text.contains(r#""r":"hello""#)
            && text.match_indices(r#""v":1"#).any(|(at, token)| {
                matches!(text[at + token.len()..].chars().next(), Some(',' | '}'))
            })
    })
}

/// Records whether the startup probe found a native surface.
pub fn set_native_surface(on: bool) {
    NATIVE.store(on, Ordering::SeqCst);
}

/// Whether the startup probe found a native surface.
pub fn native_surface() -> bool {
    NATIVE.load(Ordering::SeqCst)
}

/// Set when surface `s1` is written open and cleared when it is closed. Tern refuses every frame for a surface it does
/// not hold, so a draw writes parts only while this is set. The chat sets it, not the probe, because `terminal::resume`
/// runs the startup probe again and that overwrites NATIVE.
static SURFACE_OPEN: AtomicBool = AtomicBool::new(false);

/// Records whether surface `s1` is open.
pub fn set_surface_open(on: bool) {
    SURFACE_OPEN.store(on, Ordering::SeqCst);
}

/// Whether surface `s1` is open.
pub fn surface_open() -> bool {
    SURFACE_OPEN.load(Ordering::SeqCst)
}
