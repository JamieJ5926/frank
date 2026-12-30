//! A native Tern chat in one file: the Tern Surface Protocol (TSP) spike behind an earlier issue.
//!
//! Run as a block in Tern (opened as an agent block: `cargo run -p frank-tui --example tsp_chat`), it says
//! hello as app `frank` with the `send` feature, opens an inline surface `s1`, and draws one assistant
//! message, one tool card with `status = "ask"` and a sendable editor (`dock.ed`, with a Send button).
//! Enter submits the draft as a message. The Send button's `action` `send` and a TSP `send` event for the
//! editor are handled the same way, but a headless run only drove Enter. Escape or ctrl+c quits. When no TSP hello reply arrives (a DA1
//! reply first, or nothing within one second) it prints one plain line and exits 0, so it is safe in any
//! other terminal.
//!
//! The framing is `frame` and `scan` from `frank_tui::tsp`. The hello reply check is
//! `frank_tui::tsp::hello_supported`. The frame, open and send shapes are tern-sdk's wire (MIT, Stencil
//! Labs, github.com/stencil-hq/tern-sdk, `rust/src/wire.rs` and `rust/examples/chat.rs`): tern-sdk 0.2.0 does
//! not build on this toolchain (its `keys.rs` uses `String::from_utf8_lossy_owned`, unstable on rustc 1.98.1),
//! so the shapes are written here with serde_json. Nothing here touches the chat's render path.

#![allow(unused_crate_dependencies)]

use std::io::{self, Write};
use std::mem;
use std::time::{Duration, Instant};

use frank_tui::tsp::{self, Scan};
use serde_json::{Value, json};

/// The editor's tree id: the `dock` region, key `ed`. Tern sends a `send` event with this id.
const EDITOR_ID: &str = "dock.ed";

/// The surface the chat opens.
const SURFACE: &str = "s1";

/// How long the hello probe waits for Tern's reply, in milliseconds (tern-sdk's default timeout).
const PROBE_MS: u64 = 1000;

/// Primary device attributes request: a terminal that does not speak TSP answers it first.
const DA1_QUERY: &[u8] = b"\x1b[c";

/// The head of every TSP frame, `ESC _ tsp ;`.
const HEAD: &[u8] = b"\x1b_tsp;";

/// How long a held key tail waits for its next bytes, in milliseconds: the input pump's `HELD_PREFIX_MS`.
const HELD_MS: i32 = 20;

/// The chat's state: the messages and the editor's draft.
#[derive(Default)]
struct Chat {
    /// Messages in order: (who, text).
    messages: Vec<(&'static str, String)>,
    /// The draft the program edits from keys.
    draft: String,
    /// The caret, in chars.
    cursor: usize,
}

impl Chat {
    fn new() -> Self {
        Self {
            messages: vec![(
                "frank",
                "Hello from frank. This chat is drawn by a program that is not the chat app's own renderer.".to_owned(),
            )],
            ..Self::default()
        }
    }

    /// The caret's byte offset in the draft.
    fn byte(&self, chars: usize) -> usize {
        self.draft
            .char_indices()
            .nth(chars)
            .map_or(self.draft.len(), |(i, _)| i)
    }

    /// Inserts typed text at the caret.
    fn insert(&mut self, text: &str) {
        let at = self.byte(self.cursor);
        self.draft.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    /// Deletes the char before the caret.
    fn backspace(&mut self) {
        if self.cursor > 0 {
            let at = self.byte(self.cursor - 1);
            self.draft.remove(at);
            self.cursor -= 1;
        }
    }

    /// Adds the text Tern sent and clears the draft.
    fn send(&mut self, text: String) {
        self.draft.clear();
        self.cursor = 0;
        if !text.trim().is_empty() {
            self.messages.push(("you", text));
        }
    }

    /// The `f` frame body for the whole view. The first frame adds both regions; later frames delete
    /// them first, so the view is replaced whole.
    fn frame(&self, seq: u64, replace: bool) -> String {
        let mut main = Vec::new();
        for (i, (who, text)) in self.messages.iter().enumerate() {
            let props = if *who == "you" {
                json!({"key": i, "tone": "user"})
            } else {
                json!({"key": i, "variant": "bare"})
            };
            let id = format!("main.m{i}");
            main.push(json!({
                "id": id, "k": "card", "p": props,
                "c": [{"id": format!("{id}.t"), "k": "md", "p": {"key": "t", "text": text}}]
            }));
        }
        main.push(json!({
            "id": "main.tool", "k": "tool",
            "p": {
                "key": "tool", "name": "bash", "target": "ls build", "status": "ask",
                "ask": {
                    "text": "Run ls build in this directory?",
                    "scopes": [{"id": "once", "label": "Once"}]
                }
            }
        }));
        let cursor: usize = self
            .draft
            .chars()
            .take(self.cursor)
            .map(char::len_utf16)
            .sum();
        let editor = json!({
            "id": EDITOR_ID, "k": "editor",
            "p": {
                "key": "ed", "text": self.draft, "cursor": cursor,
                "placeholder": "Message (Enter sends, Escape quits)", "sendable": true,
                "buttons": [{"act": "send", "text": "Send", "variant": "primary", "keys": ["enter"]}]
            }
        });
        let status = json!({
            "id": "dock.bar", "k": "status", "p": {"key": "bar"},
            "c": [
                {"id": "dock.bar.0", "k": "seg", "p": {"text": "frank"}},
                {"id": "dock.bar.1", "k": "seg",
                 "p": {"text": format!("{} messages", self.messages.len()), "side": "right"}}
            ]
        });
        let mut ops = Vec::new();
        if replace {
            ops.push(json!(["del", "main"]));
            ops.push(json!(["del", "dock"]));
        }
        ops.push(json!(["add", "main", SURFACE, null, {"id": "main", "k": "col", "c": main}]));
        ops.push(json!(["add", "dock", SURFACE, null,
            {"id": "dock", "k": "col", "c": [editor, status]}]));
        json!({"sf": SURFACE, "s": seq, "ops": ops}).to_string()
    }
}

/// The terminal's stdin in raw mode, restored when the guard drops. `None` when stdin is not a tty.
struct RawTty {
    saved: libc::termios,
}

impl RawTty {
    fn enter() -> Option<Self> {
        // SAFETY: isatty only inspects the descriptor.
        if unsafe { libc::isatty(libc::STDIN_FILENO) } == 0 {
            return None;
        }
        // SAFETY: a zeroed termios is a valid out-buffer for tcgetattr, which fills it.
        let mut saved: libc::termios = unsafe { mem::zeroed() };
        // SAFETY: stdin is a tty, and `saved` is a valid out-buffer.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return None;
        }
        let mut raw = saved;
        // SAFETY: cfmakeraw only edits the termios it is given.
        unsafe { libc::cfmakeraw(&mut raw) };
        // SAFETY: stdin is a tty, and `raw` is a termios that tcgetattr filled.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) };
        Some(Self { saved })
    }
}

impl Drop for RawTty {
    fn drop(&mut self) {
        // SAFETY: restores the termios that tcgetattr filled on entry.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved) };
    }
}

/// What a wait for stdin brought.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    /// Bytes were appended to the buffer.
    Data,
    /// Nothing came within the wait.
    Timeout,
    /// End of input, or a read error.
    Closed,
}

/// Waits up to `millis` (`-1` for no limit) for stdin and appends what is there to `buf`.
fn read_for(buf: &mut Vec<u8>, millis: i32) -> Read {
    let mut pfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid pollfd for the call.
    match unsafe { libc::poll(&mut pfd, 1, millis) } {
        0 => return Read::Timeout,
        ready if ready < 0 => return Read::Closed,
        _ => {}
    }
    let mut chunk = [0u8; 4096];
    // SAFETY: `chunk` is a valid writable buffer of its length.
    let n = unsafe { libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len()) };
    if n <= 0 {
        return Read::Closed;
    }
    buf.extend_from_slice(&chunk[..n.unsigned_abs()]);
    Read::Data
}

/// One piece of the tty stream: a complete TSP frame, or the bytes that are not one.
enum Item {
    Frame(Vec<u8>),
    Keys(Vec<u8>),
}

/// Takes every complete item off the front of `buf`. What it leaves is a partial frame, or a held tail:
/// a partial head, or the start of a key sequence that the next read may finish (`held_key_tail`).
fn split(buf: &mut Vec<u8>) -> Vec<Item> {
    let mut items = Vec::new();
    loop {
        match buf.windows(HEAD.len()).position(|window| window == HEAD) {
            Some(0) => match tsp::scan(buf) {
                Scan::Complete(len) => items.push(Item::Frame(buf.drain(..len).collect())),
                _ => break,
            },
            Some(at) => items.push(Item::Keys(buf.drain(..at).collect())),
            None => {
                let partial = (1..HEAD.len())
                    .rev()
                    .find(|&n| buf.ends_with(&HEAD[..n]))
                    .unwrap_or(0);
                let held = if partial > 0 {
                    partial
                } else {
                    held_key_tail(buf)
                };
                let keys = buf.len() - held;
                if keys > 0 {
                    items.push(Item::Keys(buf.drain(..keys).collect()));
                }
                break;
            }
        }
    }
    items
}

/// The bytes at the end of `keys` that start a sequence the next read may finish: an ESC with no
/// following byte, a CSI or SS3 with no final byte yet, or a UTF-8 char whose last bytes have not come.
fn held_key_tail(keys: &[u8]) -> usize {
    if let Some(at) = keys.iter().rposition(|&byte| byte == 0x1b) {
        let rest = &keys[at + 1..];
        let open = match rest.first() {
            None => true,
            Some(b'[' | b'O') => !rest[1..].iter().any(|byte| (0x40..=0x7e).contains(byte)),
            Some(_) => false,
        };
        if open {
            return keys.len() - at;
        }
    }
    for back in 1..=3 {
        let Some(&byte) = keys.len().checked_sub(back).and_then(|at| keys.get(at)) else {
            break;
        };
        if byte >= 0xc0 {
            return if utf8_width(byte) > back { back } else { 0 };
        }
        if byte < 0x80 {
            break;
        }
    }
    0
}

/// The length of the UTF-8 sequence that starts with `lead`.
fn utf8_width(lead: u8) -> usize {
    match lead {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

/// The byte ranges of the complete TSP frames in `bytes`, in order.
fn frames_in(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(at) = bytes[from..]
        .windows(HEAD.len())
        .position(|window| window == HEAD)
    {
        let start = from + at;
        match tsp::scan(&bytes[start..]) {
            Scan::Complete(len) => {
                ranges.push((start, start + len));
                from = start + len;
            }
            _ => break,
        }
    }
    ranges
}

/// The hello probe: writes the hello query and DA1, then reads until Tern's hello reply (true, with the
/// bytes after that reply left in `buf` for the keys), a DA1 reply without one (false), or the deadline
/// (false).
fn probe(buf: &mut Vec<u8>) -> bool {
    let hello = json!({"q": "hello", "v": [1], "app": "frank", "features": ["send"]}).to_string();
    let mut out = io::stdout().lock();
    if out.write_all(&tsp::frame("q", &hello)).is_err()
        || out.write_all(DA1_QUERY).is_err()
        || out.flush().is_err()
    {
        return false;
    }
    drop(out);
    let deadline = Instant::now() + Duration::from_millis(PROBE_MS);
    let mut seen = Vec::new();
    loop {
        for (start, end) in frames_in(&seen) {
            if tsp::hello_supported(&[seen[start..end].to_vec()]) {
                buf.extend_from_slice(&seen[end..]);
                return true;
            }
        }
        if da1_reply(&seen) {
            return false;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero()
            || read_for(
                &mut seen,
                i32::try_from(left.as_millis()).unwrap_or(i32::MAX),
            ) != Read::Data
        {
            return false;
        }
    }
}

/// Whether `bytes` holds a DA1 reply, `ESC [ ?` then digits and semicolons, then `c`.
fn da1_reply(bytes: &[u8]) -> bool {
    let Some(at) = bytes.windows(3).position(|window| window == b"\x1b[?") else {
        return false;
    };
    let rest = &bytes[at + 3..];
    let digits = rest
        .iter()
        .take_while(|byte| byte.is_ascii_digit() || **byte == b';')
        .count();
    rest.get(digits) == Some(&b'c')
}

/// A prompt the editor submitted.
enum Submit {
    /// A `send` event: Tern submitted this text into the composer.
    Text(String),
    /// The editor's Send button (`action` `send`, bound to Enter): the draft is the prompt.
    Draft,
}

/// The submission in `frame` when it is one for the editor.
fn submit(frame: &[u8]) -> Option<Submit> {
    let inner = frame.strip_prefix(HEAD)?.strip_suffix(b"\x1b\\")?;
    let body = inner.strip_prefix(b"e;")?;
    let value: Value = serde_json::from_slice(body).ok()?;
    if value.get("id")?.as_str()? != EDITOR_ID {
        return None;
    }
    match value.get("ev")?.as_str()? {
        "send" => value
            .get("text")?
            .as_str()
            .map(|text| Submit::Text(text.to_owned())),
        "action" if value.get("act")?.as_str()? == "send" => Some(Submit::Draft),
        _ => None,
    }
}

/// Applies typed keys to the draft. Returns true when the program should quit (Escape or ctrl+c).
fn keys(bytes: &[u8], chat: &mut Chat) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            0x03 => return true,
            0x1b => match bytes.get(i + 1) {
                // A lone ESC is the Escape key.
                None => return true,
                Some(b'[' | b'O') => {
                    // A CSI or SS3 key (an arrow, say): skip to its final byte.
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                Some(0x03) => return true,
                // ESC then a key is an Alt chord: the chord is not text, so both bytes go.
                Some(_) => i += 1,
            },
            0x7f | 0x08 => chat.backspace(),
            // Enter submits the draft, as the chat's composer does. Tern does not turn Enter into a `send`
            // event for a program that owns its text (the `send` feature only carries Tern-initiated sends).
            b'\r' | b'\n' => {
                let text = mem::take(&mut chat.draft);
                chat.send(text);
            }
            _ if byte < 0x20 => {}
            _ => {
                let end = (i + utf8_width(byte)).min(bytes.len());
                chat.insert(&String::from_utf8_lossy(&bytes[i..end]));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Writes one frame to stdout.
fn emit(verb: &str, body: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&tsp::frame(verb, body))?;
    out.flush()
}

fn main() -> io::Result<()> {
    let mut buf = Vec::new();
    let native = match RawTty::enter() {
        Some(guard) => {
            let native = probe(&mut buf);
            if native {
                run(&mut buf)?;
            }
            drop(guard);
            native
        }
        None => false,
    };
    if !native {
        println!(
            "frank: this terminal does not draw the native chat (no Tern Surface Protocol reply)"
        );
    }
    Ok(())
}

/// The native chat: opens the surface, then draws and reads keys and send events until the program quits.
fn run(buf: &mut Vec<u8>) -> io::Result<()> {
    emit(
        "o",
        &json!({"id": SURFACE, "mode": "inline", "title": "frank"}).to_string(),
    )?;
    let mut chat = Chat::new();
    let mut seq = 1;
    emit("f", &chat.frame(seq, false))?;
    loop {
        // A partial frame, or a head cut after its ESC, waits for its rest. A lone ESC is the Escape key, so
        // it gets HELD_MS for its next bytes, and so does any other held key tail.
        let timeout = if buf.is_empty()
            || buf.starts_with(HEAD)
            || (buf.len() > 1 && HEAD.starts_with(buf))
        {
            -1
        } else {
            HELD_MS
        };
        let items = match read_for(buf, timeout) {
            Read::Closed => break,
            Read::Data => split(buf),
            // Nothing finished the held tail: a lone ESC is the Escape key, and a half-read sequence is
            // taken as it stands.
            Read::Timeout => vec![Item::Keys(mem::take(buf))],
        };
        let mut quit = false;
        let mut changed = false;
        for item in items {
            match item {
                Item::Keys(bytes) => {
                    quit |= keys(&bytes, &mut chat);
                    changed = true;
                }
                // Tern acks every frame with an `ack` event: only a submission changes the chat.
                Item::Frame(frame) => match submit(&frame) {
                    Some(Submit::Text(text)) => {
                        chat.send(text);
                        changed = true;
                    }
                    Some(Submit::Draft) => {
                        let text = mem::take(&mut chat.draft);
                        chat.send(text);
                        changed = true;
                    }
                    None => {}
                },
            }
        }
        if quit {
            break;
        }
        if changed {
            seq += 1;
            emit("f", &chat.frame(seq, true))?;
        }
    }
    emit("x", &json!({"id": SURFACE, "keep": true}).to_string())?;
    println!("frank: chat closed after {} messages", chat.messages.len());
    Ok(())
}
