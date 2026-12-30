//! Frames Tern sends after the hello probe: each is classified, and user events are kept.
//!
//! A frame is ESC _ tsp ; verb ; body ESC backslash. Tern sends `e` events in that form.

use std::sync::{Mutex, MutexGuard};

use ratatui::crossterm::event::KeyCode;

const HEAD: &[u8] = b"\x1b_tsp;";
const ST: &[u8] = b"\x1b\\";

/// The Kitty functional code of the marker key for tag 0: tag `t` is code `MARKER_CODE + t`.
const MARKER_CODE: u32 = 57391;
/// Edits are numbered mod this, so their tags run 0..8 and the codes are 57391..57398, which crossterm reads as F(28)..F(35).
const MARKER_TAGS: u64 = 8;

/// One complete frame from Tern, classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Event(TspEvent),
    /// Any other frame, kept whole.
    Other(Vec<u8>),
}

/// A user event from the Tern surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TspEvent {
    Action {
        id: String,
        act: String,
    },
    Send {
        id: String,
        text: String,
    },
    /// Replaces the UTF-16 range `from..to` of the field `id` by `text`, then puts the caret at UTF-16 `cursor`.
    /// `len` is the UTF-16 length of the field's text Tern saw (`tern docs protocol/input`, Native editing).
    /// `tag` is the marker tag `observe` gave the edit it kept; `None` until then.
    Edit {
        id: String,
        from: u64,
        to: u64,
        text: String,
        cursor: Option<u64>,
        len: u64,
        tag: Option<u8>,
    },
    /// A tap on row `item` of the list `id` (`tern docs elements/input`, the `select` event).
    Select {
        id: String,
        item: String,
    },
    Focus {
        id: String,
    },
}

/// The events `observe` has kept, and how many edits it has kept: the count numbers the edits' marker tags.
struct Kept {
    events: Vec<TspEvent>,
    edits: u64,
}

static EVENTS: Mutex<Kept> = Mutex::new(Kept {
    events: Vec::new(),
    edits: 0,
});

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Classifies one complete frame. Anything that is not a well-formed `e` event is `Other`.
pub fn parse_frame(frame: &[u8]) -> Inbound {
    parse_event(frame).unwrap_or_else(|| Inbound::Other(frame.to_vec()))
}

/// Keeps the event one complete frame from Tern carries, for `take_events`, and returns the marker tag of an `edit`
/// it keeps. The caller writes `marker_bytes(tag)` into the key stream where the frame was: the marker holds the edit's
/// place among the keys, so the edit applies once the keys before it have. Any other frame is ignored.
pub fn observe(frame: &[u8]) -> Option<u8> {
    let Inbound::Event(mut event) = parse_frame(frame) else {
        return None;
    };
    let mut kept = lock(&EVENTS);
    let tag = match &mut event {
        TspEvent::Edit { tag, .. } => {
            let number = kept.edits;
            kept.edits += 1;
            *tag = Some((number % MARKER_TAGS) as u8);
            *tag
        }
        _ => None,
    };
    kept.events.push(event);
    tag
}

/// Drains the events `observe` has kept since the last call.
pub fn take_events() -> Vec<TspEvent> {
    std::mem::take(&mut lock(&EVENTS).events)
}

/// The key bytes that stand for an `edit` with `tag`: a Kitty CSI u key, which crossterm reads as F(28 + tag).
pub fn marker_bytes(tag: u8) -> Vec<u8> {
    format!("\x1b[{}u", MARKER_CODE + u32::from(tag)).into_bytes()
}

/// The tag of a marker key, `None` for any other key.
pub fn marker_tag(code: KeyCode) -> Option<u8> {
    match code {
        KeyCode::F(number @ 28..=35) => Some(number - 28),
        _ => None,
    }
}

/// The event an `e` frame carries.
fn parse_event(frame: &[u8]) -> Option<Inbound> {
    let (verb, json) = json_of(frame)?;
    if verb != b"e" {
        return None;
    }
    let id = string_of(json, "id");
    let event = match string_of(json, "ev")?.as_str() {
        "action" => TspEvent::Action {
            id: id?,
            act: string_of(json, "act")?,
        },
        "send" => TspEvent::Send {
            id: id?,
            text: string_of(json, "text")?,
        },
        "edit" => TspEvent::Edit {
            id: id?,
            from: number_of(json, "from")?,
            to: number_of(json, "to")?,
            text: string_of(json, "text")?,
            cursor: number_of(json, "cursor"),
            len: number_of(json, "len")?,
            tag: None,
        },
        "select" => TspEvent::Select {
            id: id?,
            item: string_of(json, "item")?,
        },
        "focus" => TspEvent::Focus { id: id? },
        _ => return None,
    };
    Some(Inbound::Event(event))
}

/// The verb and the JSON text of one frame.
fn json_of(frame: &[u8]) -> Option<(&[u8], &str)> {
    let inner = frame.strip_prefix(HEAD)?.strip_suffix(ST)?;
    let at = inner.iter().position(|&b| b == b';')?;
    Some((&inner[..at], std::str::from_utf8(&inner[at + 1..]).ok()?))
}

/// The text right after `"key":` in a flat JSON object.
fn value_after<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let at = json.find(&format!("\"{key}\":"))?;
    Some(json[at..].split_once(':')?.1.trim_start())
}

/// The string value of `key`, with its escapes decoded.
fn string_of(json: &str, key: &str) -> Option<String> {
    let body = value_after(json, key)?.strip_prefix('"')?;
    let mut chars = body.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => out.push(match chars.next()? {
                '"' => '"',
                '\\' => '\\',
                '/' => '/',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => unicode_escape(&mut chars)?,
                _ => return None,
            }),
            c => out.push(c),
        }
    }
}

/// The character a `\u` escape names, with a surrogate pair joined into one.
fn unicode_escape(chars: &mut std::str::Chars<'_>) -> Option<char> {
    let high = hex4(chars)?;
    if !(0xD800..0xDC00).contains(&high) {
        return char::from_u32(high);
    }
    if chars.next()? != '\\' || chars.next()? != 'u' {
        return None;
    }
    let low = hex4(chars)?;
    if !(0xDC00..0xE000).contains(&low) {
        return None;
    }
    char::from_u32(0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00))
}

fn hex4(chars: &mut std::str::Chars<'_>) -> Option<u32> {
    let digits: String = chars.by_ref().take(4).collect();
    if digits.len() != 4 {
        return None;
    }
    u32::from_str_radix(&digits, 16).ok()
}

/// The unsigned integer value of `key`, or `None` when it is absent or not a plain integer.
fn number_of(json: &str, key: &str) -> Option<u64> {
    let digits: String = value_after(json, key)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

