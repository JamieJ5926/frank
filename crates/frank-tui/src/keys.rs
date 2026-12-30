//! Raw key-byte parsing and key-id matching for the terminal UI.
//!
//! A port of the TypeScript key parser at commit `746d995`. Parses raw
//! terminal bytes (legacy escape sequences, xterm `modifyOtherKeys`, and the
//! Kitty keyboard protocol) into canonical key ids like `ctrl+c`,
//! `shift+enter`, or `alt+left`, and matches raw bytes against one id.

use std::sync::atomic::{AtomicBool, Ordering};

/// Shift modifier bit, shared by Kitty and `modifyOtherKeys` encodings.
const SHIFT: u32 = 1;
/// Alt modifier bit.
const ALT: u32 = 2;
/// Ctrl modifier bit.
const CTRL: u32 = 4;
/// Super modifier bit.
const SUPER: u32 = 8;
/// Caps Lock plus Num Lock bits, ignored when comparing modifiers.
const LOCK_MASK: u32 = 64 + 128;
/// Modifier bits a parsed sequence may carry.
const SUPPORTED_MODIFIERS: u32 = SHIFT | CTRL | ALT | SUPER;

const CODEPOINT_ESCAPE: i32 = 27;
const CODEPOINT_TAB: i32 = 9;
const CODEPOINT_ENTER: i32 = 13;
const CODEPOINT_SPACE: i32 = 32;
const CODEPOINT_BACKSPACE: i32 = 127;
const CODEPOINT_KP_ENTER: i32 = 57414;

const ARROW_UP: i32 = -1;
const ARROW_DOWN: i32 = -2;
const ARROW_RIGHT: i32 = -3;
const ARROW_LEFT: i32 = -4;

const FUNC_DELETE: i32 = -10;
const FUNC_INSERT: i32 = -11;
const FUNC_PAGE_UP: i32 = -12;
const FUNC_PAGE_DOWN: i32 = -13;
const FUNC_HOME: i32 = -14;
const FUNC_END: i32 = -15;

/// Event types from Kitty keyboard protocol flag 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEventType {
    Press,
    Repeat,
    Release,
}

/// A parsed Kitty keyboard sequence. `event_type` is `None` when the sequence
/// carries no explicit event marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedKittySequence {
    /// Primary codepoint, normalized through the keypad map below.
    pub codepoint: i32,
    /// Shifted key reported by Kitty flag 4, if any.
    pub shifted_key: Option<i32>,
    /// Base PC-101 layout key reported by Kitty flag 4, if any.
    pub base_layout_key: Option<i32>,
    /// Modifier bits as sent (still 0-indexed here).
    pub modifier: u32,
    /// Parsed event type, if the sequence carried one.
    pub event_type: Option<KeyEventType>,
}

/// A parsed xterm `modifyOtherKeys` sequence: `CSI 27 ; mods ; code ~`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedModifyOtherKeysSequence {
    pub codepoint: i32,
    pub modifier: u32,
}

static KITTY_PROTOCOL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Records whether the Kitty keyboard protocol is active.
///
/// Called once the terminal has been detected as supporting the protocol. Matching
/// and parsing read this flag to resolve ambiguous legacy sequences.
pub fn set_kitty_protocol_active(active: bool) {
    KITTY_PROTOCOL_ACTIVE.store(active, Ordering::Relaxed);
}

/// Returns whether the Kitty keyboard protocol is currently active.
pub fn is_kitty_protocol_active() -> bool {
    KITTY_PROTOCOL_ACTIVE.load(Ordering::Relaxed)
}

/// Checks whether raw bytes carry a Kitty release marker (`:3` event field).
///
/// Bracketed-paste content is excluded first: pasted text can contain a
/// literal `:3F` (for example a bluetooth MAC) and must never read as a
/// release.
pub fn is_key_release(data: &str) -> bool {
    if data.contains("\x1b[200~") {
        return false;
    }
    data.contains(":3u")
        || data.contains(":3~")
        || data.contains(":3A")
        || data.contains(":3B")
        || data.contains(":3C")
        || data.contains(":3D")
        || data.contains(":3H")
        || data.contains(":3F")
}

/// Checks whether raw bytes carry a Kitty repeat marker (`:2` event field).
///
/// Bracketed-paste content is excluded first, as in [`is_key_release`].
pub fn is_key_repeat(data: &str) -> bool {
    if data.contains("\x1b[200~") {
        return false;
    }
    data.contains(":2u")
        || data.contains(":2~")
        || data.contains(":2A")
        || data.contains(":2B")
        || data.contains(":2C")
        || data.contains(":2D")
        || data.contains(":2H")
        || data.contains(":2F")
}

/// A canonical key id such as `ctrl+c`, `shift+enter`, or `alt+left`.
///
/// `KeyId` is a plain string alias: modifiers come first in shift, ctrl, alt,
/// super order, then the base key.
pub type KeyId = String;

/// Legacy (non-Kitty, non-`modifyOtherKeys`) escape sequences by key.
const LEGACY_KEY_SEQUENCES: &[(&str, &[&str])] = &[
    ("up", &["\x1b[A", "\x1bOA"]),
    ("down", &["\x1b[B", "\x1bOB"]),
    ("right", &["\x1b[C", "\x1bOC"]),
    ("left", &["\x1b[D", "\x1bOD"]),
    ("home", &["\x1b[H", "\x1bOH", "\x1b[1~", "\x1b[7~"]),
    ("end", &["\x1b[F", "\x1bOF", "\x1b[4~", "\x1b[8~"]),
    ("insert", &["\x1b[2~"]),
    ("delete", &["\x1b[3~"]),
    ("pageUp", &["\x1b[5~", "\x1b[[5~"]),
    ("pageDown", &["\x1b[6~", "\x1b[[6~"]),
    ("clear", &["\x1b[E", "\x1bOE"]),
    ("f1", &["\x1bOP", "\x1b[11~", "\x1b[[A"]),
    ("f2", &["\x1bOQ", "\x1b[12~", "\x1b[[B"]),
    ("f3", &["\x1bOR", "\x1b[13~", "\x1b[[C"]),
    ("f4", &["\x1bOS", "\x1b[14~", "\x1b[[D"]),
    ("f5", &["\x1b[15~", "\x1b[[E"]),
    ("f6", &["\x1b[17~"]),
    ("f7", &["\x1b[18~"]),
    ("f8", &["\x1b[19~"]),
    ("f9", &["\x1b[20~"]),
    ("f10", &["\x1b[21~"]),
    ("f11", &["\x1b[23~"]),
    ("f12", &["\x1b[24~"]),
];

/// rxvt-style `shift+key` legacy sequences.
const LEGACY_SHIFT_SEQUENCES: &[(&str, &[&str])] = &[
    ("up", &["\x1b[a"]),
    ("down", &["\x1b[b"]),
    ("right", &["\x1b[c"]),
    ("left", &["\x1b[d"]),
    ("clear", &["\x1b[e"]),
    ("insert", &["\x1b[2$"]),
    ("delete", &["\x1b[3$"]),
    ("pageUp", &["\x1b[5$"]),
    ("pageDown", &["\x1b[6$"]),
    ("home", &["\x1b[7$"]),
    ("end", &["\x1b[8$"]),
];

/// rxvt-style `ctrl+key` legacy sequences.
const LEGACY_CTRL_SEQUENCES: &[(&str, &[&str])] = &[
    ("up", &["\x1bOa"]),
    ("down", &["\x1bOb"]),
    ("right", &["\x1bOc"]),
    ("left", &["\x1bOd"]),
    ("clear", &["\x1bOe"]),
    ("insert", &["\x1b[2^"]),
    ("delete", &["\x1b[3^"]),
    ("pageUp", &["\x1b[5^"]),
    ("pageDown", &["\x1b[6^"]),
    ("home", &["\x1b[7^"]),
    ("end", &["\x1b[8^"]),
];

/// Every legacy sequence that names one unambiguous key id.
const LEGACY_SEQUENCE_KEY_IDS: &[(&str, &str)] = &[
    ("\x1bOA", "up"),
    ("\x1bOB", "down"),
    ("\x1bOC", "right"),
    ("\x1bOD", "left"),
    ("\x1bOH", "home"),
    ("\x1bOF", "end"),
    ("\x1b[E", "clear"),
    ("\x1bOE", "clear"),
    ("\x1bOe", "ctrl+clear"),
    ("\x1b[e", "shift+clear"),
    ("\x1b[2~", "insert"),
    ("\x1b[2$", "shift+insert"),
    ("\x1b[2^", "ctrl+insert"),
    ("\x1b[3$", "shift+delete"),
    ("\x1b[3^", "ctrl+delete"),
    ("\x1b[[5~", "pageUp"),
    ("\x1b[[6~", "pageDown"),
    ("\x1b[a", "shift+up"),
    ("\x1b[b", "shift+down"),
    ("\x1b[c", "shift+right"),
    ("\x1b[d", "shift+left"),
    ("\x1bOa", "ctrl+up"),
    ("\x1bOb", "ctrl+down"),
    ("\x1bOc", "ctrl+right"),
    ("\x1bOd", "ctrl+left"),
    ("\x1b[5$", "shift+pageUp"),
    ("\x1b[6$", "shift+pageDown"),
    ("\x1b[7$", "shift+home"),
    ("\x1b[8$", "shift+end"),
    ("\x1b[5^", "ctrl+pageUp"),
    ("\x1b[6^", "ctrl+pageDown"),
    ("\x1b[7^", "ctrl+home"),
    ("\x1b[8^", "ctrl+end"),
    ("\x1bOP", "f1"),
    ("\x1bOQ", "f2"),
    ("\x1bOR", "f3"),
    ("\x1bOS", "f4"),
    ("\x1b[11~", "f1"),
    ("\x1b[12~", "f2"),
    ("\x1b[13~", "f3"),
    ("\x1b[14~", "f4"),
    ("\x1b[[A", "f1"),
    ("\x1b[[B", "f2"),
    ("\x1b[[C", "f3"),
    ("\x1b[[D", "f4"),
    ("\x1b[[E", "f5"),
    ("\x1b[15~", "f5"),
    ("\x1b[17~", "f6"),
    ("\x1b[18~", "f7"),
    ("\x1b[19~", "f8"),
    ("\x1b[20~", "f9"),
    ("\x1b[21~", "f10"),
    ("\x1b[23~", "f11"),
    ("\x1b[24~", "f12"),
    ("\x1bb", "alt+left"),
    ("\x1bf", "alt+right"),
    ("\x1bp", "alt+up"),
    ("\x1bn", "alt+down"),
];

/// Printable symbol keys the reference names (letters and digits are matched by range).
const SYMBOL_KEYS: &str = "`-=[]\\;',./!@#$%^&*()_+|~{}:<>?";

/// Shifted symbols that `modifyOtherKeys` may report as a shifted codepoint.
const SHIFTED_SYMBOL_KEYS: &str = "~!@#$%^&*()_+|{}:<>?";

fn is_symbol_key(key: char) -> bool {
    SYMBOL_KEYS.contains(key)
}

/// Maps Kitty keypad codepoints onto the logical key they stand for.
fn normalize_kitty_functional_codepoint(codepoint: i32) -> i32 {
    match codepoint {
        57399 => 48,
        57400 => 49,
        57401 => 50,
        57402 => 51,
        57403 => 52,
        57404 => 53,
        57405 => 54,
        57406 => 55,
        57407 => 56,
        57408 => 57,
        57409 => 46,
        57410 => 47,
        57411 => 42,
        57412 => 45,
        57413 => 43,
        57415 => 61,
        57416 => 44,
        57417 => ARROW_LEFT,
        57418 => ARROW_RIGHT,
        57419 => ARROW_UP,
        57420 => ARROW_DOWN,
        57421 => FUNC_PAGE_UP,
        57422 => FUNC_PAGE_DOWN,
        57423 => FUNC_HOME,
        57424 => FUNC_END,
        57425 => FUNC_INSERT,
        57426 => FUNC_DELETE,
        other => other,
    }
}

/// Folds a shifted uppercase identity codepoint back to lowercase.
fn normalize_shifted_letter_identity_codepoint(codepoint: i32, modifier: u32) -> i32 {
    let effective = modifier & !LOCK_MASK;
    if effective & SHIFT != 0 && (65..=90).contains(&codepoint) {
        codepoint + 32
    } else {
        codepoint
    }
}

/// Consumes the implicit Shift Kitty reports for symbols typed with Shift.
///
/// Kitty names the produced symbol (for example `+`) while still reporting
/// the physical `=` key, so the candidate drops Shift but keeps ctrl, alt,
/// and super.
fn logical_shifted_symbol_candidate(
    codepoint: Option<i32>,
    modifier: u32,
    allowed: &str,
) -> Option<(i32, u32)> {
    let codepoint = codepoint?;
    if modifier & SHIFT == 0 {
        return None;
    }
    let normalized = normalize_kitty_functional_codepoint(codepoint);
    let ch = char::from_u32(normalized as u32)?;
    if !allowed.contains(ch) {
        return None;
    }
    Some((normalized, modifier & !SHIFT))
}

fn matches_table_key(table: &[(&str, &[&str])], wanted: &str, data: &str) -> bool {
    table
        .iter()
        .any(|(name, seqs)| *name == wanted && seqs.contains(&data))
}

/// Parses a Kitty event-type field: 2 is repeat, 3 is release, else press.
/// A present-but-empty field never occurs in the reference's regexes, so it rejects.
fn parse_event_type(field: Option<&str>) -> Option<KeyEventType> {
    let field = field?;
    if !is_digits(field) {
        return None;
    }
    match field.parse::<u32>().ok()? {
        2 => Some(KeyEventType::Repeat),
        3 => Some(KeyEventType::Release),
        _ => Some(KeyEventType::Press),
    }
}

/// The reference's numeric groups are `\d+`: a non-empty run of ASCII digits.
fn is_digits(field: &str) -> bool {
    !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit())
}

/// Parses a `\d+` field into an i32 codepoint.
fn parse_digits_i32(field: &str) -> Option<i32> {
    if !is_digits(field) {
        return None;
    }
    field.parse::<i32>().ok()
}

/// Parses a `\d+` field into a u32 modifier.
fn parse_digits_u32(field: &str) -> Option<u32> {
    if !is_digits(field) {
        return None;
    }
    field.parse::<u32>().ok()
}

/// Parses Kitty `CSI u` sequences, mirroring the reference's
/// `/^\x1b\[(\d+)(?::(\d*))?(?::(\d+))?(?:;(\d+))?(?::(\d+))?u$/` match:
/// a codepoint, up to two `:alternate` fields (shifted, then base; the
/// shifted slot may be empty as in `<cp>::<base>`), an optional `;modifier`
/// (default 1), and an optional `:event` (2 repeat, 3 release, else press).
fn parse_csi_u(data: &str) -> Option<ParsedKittySequence> {
    let body = data.strip_prefix("\x1b[")?.strip_suffix('u')?;
    let digits_end = body
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(body.len());
    if digits_end == 0 {
        return None;
    }
    let codepoint = parse_digits_i32(&body[..digits_end])?;
    let rest = &body[digits_end..];
    let (colon_part, semi_part) = match rest.find(';') {
        Some(index) => (&rest[..index], Some(&rest[index + 1..])),
        None => (rest, None),
    };
    if !colon_part.is_empty() && !colon_part.starts_with(':') {
        return None;
    }
    let mut colon_fields = colon_part.split(':');
    // The split of a leading-`:` part starts with one empty field.
    let _leading = colon_fields.next()?;
    let mut shifted_key = None;
    let mut base_layout_key = None;
    let mut trailing_event: Option<&str> = None;
    if !colon_part.is_empty() {
        if let Some(field) = colon_fields.next()
            && !field.is_empty()
        {
            shifted_key = Some(parse_digits_i32(field)?);
        }
        if let Some(field) = colon_fields.next() {
            if field.is_empty() {
                return None;
            }
            base_layout_key = Some(parse_digits_i32(field)?);
        }
        if let Some(field) = colon_fields.next() {
            // Without `;modifiers` a third colon field is the `:event` tail of
            // the reference's regex, e.g. `\x1b[97:65:97:3u`.
            if semi_part.is_some() || field.is_empty() || colon_fields.next().is_some() {
                return None;
            }
            trailing_event = Some(field);
        }
    }
    let (modifier_value, event_type) = match semi_part {
        None => (1u32, parse_event_type(trailing_event)),
        Some(semi) => match semi.find(':') {
            Some(index) => {
                let event = &semi[index + 1..];
                if event.contains(':') {
                    return None;
                }
                (
                    parse_digits_u32(&semi[..index])?,
                    parse_event_type(Some(event)),
                )
            }
            None => (parse_digits_u32(semi)?, None),
        },
    };
    if semi_part.is_none() && trailing_event.is_some() && event_type.is_none() {
        return None;
    }
    Some(ParsedKittySequence {
        codepoint,
        shifted_key,
        base_layout_key,
        modifier: modifier_value.wrapping_sub(1),
        event_type,
    })
}

/// Parses Kitty arrow, functional, and home/end sequences with modifiers.
fn parse_kitty_letter_sequence(data: &str) -> Option<ParsedKittySequence> {
    let body = data.strip_prefix("\x1b[")?;
    let (head, trailer) = match body.chars().last()? {
        'A' | 'B' | 'C' | 'D' | 'H' | 'F' | '~' => (&body[..body.len() - 1], body.chars().last()?),
        _ => return None,
    };
    let (numbers, event_field) = match head.find(':') {
        Some(index) => (&head[..index], Some(&head[index + 1..])),
        None => (head, None),
    };
    if event_field.is_some_and(|field| field.contains(':')) {
        return None;
    }
    let mut parts = numbers.split(';');
    let first = parse_digits_i32(parts.next()?)?;
    // The `~` form makes `;modifiers` optional (default 1); arrows and
    // home/end require it.
    let modifier_value: u32 = match parts.next() {
        Some(field) => parse_digits_u32(field)?,
        None if trailer == '~' => 1,
        None => return None,
    };
    if parts.next().is_some() {
        return None;
    }
    let modifier = modifier_value.wrapping_sub(1);
    let event_type = parse_event_type(event_field);
    match trailer {
        'A' if first == 1 => Some(ParsedKittySequence {
            codepoint: ARROW_UP,
            shifted_key: None,
            base_layout_key: None,
            modifier,
            event_type,
        }),
        'B' if first == 1 => Some(ParsedKittySequence {
            codepoint: ARROW_DOWN,
            shifted_key: None,
            base_layout_key: None,
            modifier,
            event_type,
        }),
        'C' if first == 1 => Some(ParsedKittySequence {
            codepoint: ARROW_RIGHT,
            shifted_key: None,
            base_layout_key: None,
            modifier,
            event_type,
        }),
        'D' if first == 1 => Some(ParsedKittySequence {
            codepoint: ARROW_LEFT,
            shifted_key: None,
            base_layout_key: None,
            modifier,
            event_type,
        }),
        'H' if first == 1 => Some(ParsedKittySequence {
            codepoint: FUNC_HOME,
            shifted_key: None,
            base_layout_key: None,
            modifier,
            event_type,
        }),
        'F' if first == 1 => Some(ParsedKittySequence {
            codepoint: FUNC_END,
            shifted_key: None,
            base_layout_key: None,
            modifier,
            event_type,
        }),
        '~' => {
            let codepoint = match first {
                2 => FUNC_INSERT,
                3 => FUNC_DELETE,
                5 => FUNC_PAGE_UP,
                6 => FUNC_PAGE_DOWN,
                7 => FUNC_HOME,
                8 => FUNC_END,
                _ => return None,
            };
            Some(ParsedKittySequence {
                codepoint,
                shifted_key: None,
                base_layout_key: None,
                modifier,
                event_type,
            })
        }
        _ => None,
    }
}

/// Parses any Kitty sequence form the reference recognizes.
fn parse_kitty_sequence(data: &str) -> Option<ParsedKittySequence> {
    if data.ends_with('u') {
        return parse_csi_u(data);
    }
    parse_kitty_letter_sequence(data)
}

fn matches_kitty_sequence(data: &str, expected_codepoint: i32, expected_modifier: u32) -> bool {
    let parsed = match parse_kitty_sequence(data) {
        Some(parsed) => parsed,
        None => return false,
    };
    let actual_mod = parsed.modifier & !LOCK_MASK;
    let expected_mod = expected_modifier & !LOCK_MASK;

    let normalized_codepoint = normalize_shifted_letter_identity_codepoint(
        normalize_kitty_functional_codepoint(parsed.codepoint),
        parsed.modifier,
    );
    let normalized_expected = normalize_shifted_letter_identity_codepoint(
        normalize_kitty_functional_codepoint(expected_codepoint),
        expected_modifier,
    );

    if actual_mod == expected_mod && normalized_codepoint == normalized_expected {
        return true;
    }

    // Logical shifted-symbol match: Kitty reports `+` as Shift plus the
    // physical `=` key, while bindings name the produced symbol.
    if let Some((codepoint, modifier)) =
        logical_shifted_symbol_candidate(parsed.shifted_key, actual_mod, SYMBOL_KEYS)
        && modifier == expected_mod
        && codepoint == normalize_kitty_functional_codepoint(expected_codepoint)
    {
        return true;
    }

    if actual_mod != expected_mod {
        return false;
    }

    // Base-layout fallback for non-Latin layouts: only when the reported
    // codepoint is not already a recognized Latin letter or symbol, so
    // remapped layouts (Dvorak, Colemak, xremap) cannot false-match.
    if let Some(base) = parsed.base_layout_key
        && base == expected_codepoint
    {
        let latin = (97..=122).contains(&normalized_codepoint);
        let symbol = char::from_u32(normalized_codepoint as u32).is_some_and(is_symbol_key);
        if !latin && !symbol {
            return true;
        }
    }

    false
}

/// Parses xterm `modifyOtherKeys` (`CSI 27 ; mods ; code ~`) sequences.
fn parse_modify_other_keys_sequence(data: &str) -> Option<ParsedModifyOtherKeysSequence> {
    let body = data.strip_prefix("\x1b[27;")?.strip_suffix('~')?;
    let (modifier_field, codepoint_field) = body.split_once(';')?;
    if codepoint_field.contains(';') {
        return None;
    }
    let modifier_value = parse_digits_u32(modifier_field)?;
    let codepoint = parse_digits_i32(codepoint_field)?;
    Some(ParsedModifyOtherKeysSequence {
        codepoint,
        modifier: modifier_value.wrapping_sub(1),
    })
}

/// Matches xterm `modifyOtherKeys` format, used when Kitty is not enabled.
fn matches_modify_other_keys(data: &str, expected_codepoint: i32, expected_modifier: u32) -> bool {
    match parse_modify_other_keys_sequence(data) {
        Some(parsed) => {
            parsed.codepoint == expected_codepoint && parsed.modifier == expected_modifier
        }
        None => false,
    }
}

fn is_windows_terminal_session() -> bool {
    // The reference reads `process.env`, where an empty string is falsy, so empty SSH
    // variables count as unset here too.
    let present = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    present("WT_SESSION")
        && !present("SSH_CONNECTION")
        && !present("SSH_CLIENT")
        && !present("SSH_TTY")
}

/// Matches a raw backspace byte, which is ambiguous in legacy terminals.
///
/// Windows Terminal sends it for ctrl+backspace; other legacy terminals and
/// tmux setups send it for plain backspace.
fn matches_raw_backspace(data: &str, expected_modifier: u32) -> bool {
    if data == "\x7f" {
        return expected_modifier == 0;
    }
    if data != "\x08" {
        return false;
    }
    if is_windows_terminal_session() {
        expected_modifier == CTRL
    } else {
        expected_modifier == 0
    }
}

/// Returns the control character for a key via the `code & 0x1f` rule.
///
/// Maps letters a-z and `[\]_`, plus `-` as an alias of `_` on US keyboards.
fn raw_ctrl_char(key: char) -> Option<char> {
    let lower = key.to_ascii_lowercase();
    let code = lower as u32;
    if (97..=122).contains(&code) || matches!(lower, '[' | '\\' | ']' | '_') {
        return char::from_u32(code & 0x1f);
    }
    if lower == '-' {
        return char::from_u32(31);
    }
    None
}

fn matches_printable_modify_other_keys(
    data: &str,
    expected_codepoint: i32,
    expected_modifier: u32,
) -> bool {
    let parsed = match parse_modify_other_keys_sequence(data) {
        Some(parsed) => parsed,
        None => return false,
    };
    let physical = parsed.modifier == expected_modifier
        && normalize_shifted_letter_identity_codepoint(parsed.codepoint, parsed.modifier)
            == normalize_shifted_letter_identity_codepoint(expected_codepoint, expected_modifier);
    if physical {
        return true;
    }
    match logical_shifted_symbol_candidate(
        Some(parsed.codepoint),
        parsed.modifier,
        SHIFTED_SYMBOL_KEYS,
    ) {
        Some((codepoint, modifier)) => {
            modifier == expected_modifier && codepoint == expected_codepoint
        }
        None => false,
    }
}

fn format_key_name_with_modifiers(key_name: &str, modifier: u32) -> Option<String> {
    let effective = modifier & !LOCK_MASK;
    if effective & !SUPPORTED_MODIFIERS != 0 {
        return None;
    }
    let mut mods = Vec::new();
    if effective & SHIFT != 0 {
        mods.push("shift");
    }
    if effective & CTRL != 0 {
        mods.push("ctrl");
    }
    if effective & ALT != 0 {
        mods.push("alt");
    }
    if effective & SUPER != 0 {
        mods.push("super");
    }
    if mods.is_empty() {
        Some(key_name.to_string())
    } else {
        Some(format!("{}+{key_name}", mods.join("+")))
    }
}

struct ParsedKeyId {
    key: String,
    ctrl: bool,
    shift: bool,
    alt: bool,
    super_modifier: bool,
}

fn parse_key_id(key_id: &str) -> Option<ParsedKeyId> {
    let mut key = key_id.to_ascii_lowercase();
    let mut seen = [false; 4];
    loop {
        let (index, len) = if key.starts_with("shift+") {
            (0, "shift+".len())
        } else if key.starts_with("alt+") {
            (1, "alt+".len())
        } else if key.starts_with("ctrl+") {
            (2, "ctrl+".len())
        } else if key.starts_with("super+") {
            (3, "super+".len())
        } else {
            break;
        };
        if seen[index] {
            return None;
        }
        seen[index] = true;
        key = key[len..].to_string();
    }
    if key.is_empty() || (key.contains('+') && key != "+") {
        return None;
    }
    Some(ParsedKeyId {
        key,
        ctrl: seen[2],
        shift: seen[0],
        alt: seen[1],
        super_modifier: seen[3],
    })
}

/// Checks raw terminal bytes against a key id such as `ctrl+c`.
///
/// Supports single keys (`escape`, `tab`, `enter`, arrows), ctrl, shift, alt,
/// and super combinations, plus combined modifiers like `shift+ctrl+p`. Use
/// the [`Key`] helpers for an autocomplete-friendly spelling.
pub fn matches_key(data: &str, key_id: &str) -> bool {
    let parsed = match parse_key_id(key_id) {
        Some(parsed) => parsed,
        None => return false,
    };
    let (key, ctrl, shift, alt, super_modifier) = (
        parsed.key,
        parsed.ctrl,
        parsed.shift,
        parsed.alt,
        parsed.super_modifier,
    );
    let mut modifier = 0;
    if shift {
        modifier |= SHIFT;
    }
    if alt {
        modifier |= ALT;
    }
    if ctrl {
        modifier |= CTRL;
    }
    if super_modifier {
        modifier |= SUPER;
    }

    match key.as_str() {
        "escape" | "esc" => {
            if modifier != 0 {
                return false;
            }
            data == "\x1b"
                || matches_kitty_sequence(data, CODEPOINT_ESCAPE, 0)
                || matches_modify_other_keys(data, CODEPOINT_ESCAPE, 0)
        }
        "space" => {
            if !is_kitty_protocol_active() {
                if modifier == CTRL && data == "\x00" {
                    return true;
                }
                if modifier == ALT && data == "\x1b " {
                    return true;
                }
            }
            if modifier == 0 {
                return data == " "
                    || matches_kitty_sequence(data, CODEPOINT_SPACE, 0)
                    || matches_modify_other_keys(data, CODEPOINT_SPACE, 0);
            }
            matches_kitty_sequence(data, CODEPOINT_SPACE, modifier)
                || matches_modify_other_keys(data, CODEPOINT_SPACE, modifier)
        }
        "tab" => {
            if modifier == SHIFT {
                return data == "\x1b[Z"
                    || matches_kitty_sequence(data, CODEPOINT_TAB, SHIFT)
                    || matches_modify_other_keys(data, CODEPOINT_TAB, SHIFT);
            }
            if modifier == 0 {
                return data == "\t" || matches_kitty_sequence(data, CODEPOINT_TAB, 0);
            }
            matches_kitty_sequence(data, CODEPOINT_TAB, modifier)
                || matches_modify_other_keys(data, CODEPOINT_TAB, modifier)
        }
        "enter" | "return" => {
            if modifier == SHIFT {
                if matches_kitty_sequence(data, CODEPOINT_ENTER, SHIFT)
                    || matches_kitty_sequence(data, CODEPOINT_KP_ENTER, SHIFT)
                {
                    return true;
                }
                if matches_modify_other_keys(data, CODEPOINT_ENTER, SHIFT) {
                    return true;
                }
                // Kitty's `map shift+enter send_text all \e\r` and Ghostty's
                // `keybind = shift+enter=text:\n` arrive as these legacy bytes.
                if is_kitty_protocol_active() {
                    return data == "\x1b\r" || data == "\n";
                }
                return false;
            }
            if modifier == ALT {
                if matches_kitty_sequence(data, CODEPOINT_ENTER, ALT)
                    || matches_kitty_sequence(data, CODEPOINT_KP_ENTER, ALT)
                {
                    return true;
                }
                if matches_modify_other_keys(data, CODEPOINT_ENTER, ALT) {
                    return true;
                }
                // `\x1b\r` is alt+enter only in legacy mode; with Kitty
                // active, alt+enter arrives as a CSI-u sequence.
                if !is_kitty_protocol_active() {
                    return data == "\x1b\r";
                }
                return false;
            }
            if modifier == 0 {
                return data == "\r"
                    || (!is_kitty_protocol_active() && data == "\n")
                    || data == "\x1bOM"
                    || matches_kitty_sequence(data, CODEPOINT_ENTER, 0)
                    || matches_kitty_sequence(data, CODEPOINT_KP_ENTER, 0);
            }
            matches_kitty_sequence(data, CODEPOINT_ENTER, modifier)
                || matches_kitty_sequence(data, CODEPOINT_KP_ENTER, modifier)
                || matches_modify_other_keys(data, CODEPOINT_ENTER, modifier)
        }
        "backspace" => {
            if modifier == ALT {
                if data == "\x1b\x7f" || data == "\x1b\x08" {
                    return true;
                }
                return matches_kitty_sequence(data, CODEPOINT_BACKSPACE, ALT)
                    || matches_modify_other_keys(data, CODEPOINT_BACKSPACE, ALT);
            }
            if modifier == CTRL {
                // Raw 0x08 is ambiguous: ctrl+backspace on Windows Terminal,
                // plain backspace elsewhere, and it also overlaps ctrl+h.
                if matches_raw_backspace(data, CTRL) {
                    return true;
                }
                return matches_kitty_sequence(data, CODEPOINT_BACKSPACE, CTRL)
                    || matches_modify_other_keys(data, CODEPOINT_BACKSPACE, CTRL);
            }
            if modifier == 0 {
                return matches_raw_backspace(data, 0)
                    || matches_kitty_sequence(data, CODEPOINT_BACKSPACE, 0)
                    || matches_modify_other_keys(data, CODEPOINT_BACKSPACE, 0);
            }
            matches_kitty_sequence(data, CODEPOINT_BACKSPACE, modifier)
                || matches_modify_other_keys(data, CODEPOINT_BACKSPACE, modifier)
        }
        "insert" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "insert", data)
                    || matches_kitty_sequence(data, FUNC_INSERT, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "insert", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "insert", data) {
                return true;
            }
            matches_kitty_sequence(data, FUNC_INSERT, modifier)
        }
        "delete" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "delete", data)
                    || matches_kitty_sequence(data, FUNC_DELETE, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "delete", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "delete", data) {
                return true;
            }
            matches_kitty_sequence(data, FUNC_DELETE, modifier)
        }
        "clear" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "clear", data);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "clear", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "clear", data) {
                return true;
            }
            false
        }
        "home" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "home", data)
                    || matches_kitty_sequence(data, FUNC_HOME, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "home", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "home", data) {
                return true;
            }
            matches_kitty_sequence(data, FUNC_HOME, modifier)
        }
        "end" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "end", data)
                    || matches_kitty_sequence(data, FUNC_END, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "end", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "end", data) {
                return true;
            }
            matches_kitty_sequence(data, FUNC_END, modifier)
        }
        "pageup" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "pageUp", data)
                    || matches_kitty_sequence(data, FUNC_PAGE_UP, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "pageUp", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "pageUp", data) {
                return true;
            }
            matches_kitty_sequence(data, FUNC_PAGE_UP, modifier)
        }
        "pagedown" => {
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "pageDown", data)
                    || matches_kitty_sequence(data, FUNC_PAGE_DOWN, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "pageDown", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "pageDown", data) {
                return true;
            }
            matches_kitty_sequence(data, FUNC_PAGE_DOWN, modifier)
        }
        "up" => {
            if modifier == ALT {
                return data == "\x1bp" || matches_kitty_sequence(data, ARROW_UP, ALT);
            }
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "up", data)
                    || matches_kitty_sequence(data, ARROW_UP, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "up", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "up", data) {
                return true;
            }
            matches_kitty_sequence(data, ARROW_UP, modifier)
        }
        "down" => {
            if modifier == ALT {
                return data == "\x1bn" || matches_kitty_sequence(data, ARROW_DOWN, ALT);
            }
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "down", data)
                    || matches_kitty_sequence(data, ARROW_DOWN, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "down", data) {
                return true;
            }
            if modifier == CTRL && matches_table_key(LEGACY_CTRL_SEQUENCES, "down", data) {
                return true;
            }
            matches_kitty_sequence(data, ARROW_DOWN, modifier)
        }
        "left" => {
            if modifier == ALT {
                return data == "\x1b[1;3D"
                    || (!is_kitty_protocol_active() && data == "\x1bB")
                    || data == "\x1bb"
                    || matches_kitty_sequence(data, ARROW_LEFT, ALT);
            }
            if modifier == CTRL {
                return data == "\x1b[1;5D"
                    || matches_table_key(LEGACY_CTRL_SEQUENCES, "left", data)
                    || matches_kitty_sequence(data, ARROW_LEFT, CTRL);
            }
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "left", data)
                    || matches_kitty_sequence(data, ARROW_LEFT, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "left", data) {
                return true;
            }
            matches_kitty_sequence(data, ARROW_LEFT, modifier)
        }
        "right" => {
            if modifier == ALT {
                return data == "\x1b[1;3C"
                    || (!is_kitty_protocol_active() && data == "\x1bF")
                    || data == "\x1bf"
                    || matches_kitty_sequence(data, ARROW_RIGHT, ALT);
            }
            if modifier == CTRL {
                return data == "\x1b[1;5C"
                    || matches_table_key(LEGACY_CTRL_SEQUENCES, "right", data)
                    || matches_kitty_sequence(data, ARROW_RIGHT, CTRL);
            }
            if modifier == 0 {
                return matches_table_key(LEGACY_KEY_SEQUENCES, "right", data)
                    || matches_kitty_sequence(data, ARROW_RIGHT, 0);
            }
            if modifier == SHIFT && matches_table_key(LEGACY_SHIFT_SEQUENCES, "right", data) {
                return true;
            }
            matches_kitty_sequence(data, ARROW_RIGHT, modifier)
        }
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            if modifier != 0 {
                return false;
            }
            matches_table_key(LEGACY_KEY_SEQUENCES, key.as_str(), data)
        }
        _ => {
            let mut chars = key.chars();
            let single = match (chars.next(), chars.next()) {
                (Some(c), None) => c,
                _ => return false,
            };
            if !(single.is_ascii_lowercase() || single.is_ascii_digit() || is_symbol_key(single)) {
                return false;
            }
            let codepoint = single as i32;
            let raw_ctrl = raw_ctrl_char(single);
            let is_letter = single.is_ascii_lowercase();
            let is_digit = single.is_ascii_digit();

            if modifier == CTRL + ALT
                && !is_kitty_protocol_active()
                && let Some(ctrl) = raw_ctrl
            {
                // Legacy ctrl+alt+key is ESC followed by the control
                // character. When that form misses, fall through so CSI-u and
                // modifyOtherKeys sequences from tmux still match.
                let mut pair = [0x1b, 0];
                ctrl.encode_utf8(&mut pair[1..]);
                if data.as_bytes() == pair {
                    return true;
                }
            }

            if modifier == ALT
                && !is_kitty_protocol_active()
                && (is_letter || is_digit || is_symbol_key(single))
            {
                let mut pair = [0x1b, 0];
                single.encode_utf8(&mut pair[1..]);
                if data.as_bytes() == pair {
                    return true;
                }
            }

            if modifier == CTRL {
                if raw_ctrl.is_some_and(|ctrl| data == ctrl.encode_utf8(&mut [0; 4])) {
                    return true;
                }
                return matches_kitty_sequence(data, codepoint, CTRL)
                    || matches_printable_modify_other_keys(data, codepoint, CTRL);
            }

            if modifier == SHIFT + CTRL {
                return matches_kitty_sequence(data, codepoint, SHIFT + CTRL)
                    || matches_printable_modify_other_keys(data, codepoint, SHIFT + CTRL);
            }

            if modifier == SHIFT {
                if is_letter && data.as_bytes() == [single.to_ascii_uppercase() as u8] {
                    return true;
                }
                return matches_kitty_sequence(data, codepoint, SHIFT)
                    || matches_printable_modify_other_keys(data, codepoint, SHIFT);
            }

            if modifier != 0 {
                return matches_kitty_sequence(data, codepoint, modifier)
                    || matches_printable_modify_other_keys(data, codepoint, modifier);
            }

            data.as_bytes() == [single as u8]
                || matches_kitty_sequence(data, codepoint, 0)
                || matches_printable_modify_other_keys(data, codepoint, 0)
        }
    }
}

fn format_parsed_key(
    codepoint: i32,
    modifier: u32,
    base_layout_key: Option<i32>,
) -> Option<String> {
    let normalized = normalize_kitty_functional_codepoint(codepoint);
    let identity = normalize_shifted_letter_identity_codepoint(normalized, modifier);

    // The base layout key only wins when the codepoint is not a recognized
    // Latin letter, digit, or symbol, so remapped layouts (Dvorak, Colemak,
    // xremap) report the actual key instead of the QWERTY position.
    let latin = (97..=122).contains(&identity);
    let digit = (48..=57).contains(&identity);
    let symbol = char::from_u32(identity as u32).is_some_and(is_symbol_key);
    let effective = if latin || digit || symbol {
        identity
    } else {
        base_layout_key.unwrap_or(identity)
    };

    let key_name = if effective == CODEPOINT_ESCAPE {
        "escape"
    } else if effective == CODEPOINT_TAB {
        "tab"
    } else if effective == CODEPOINT_ENTER || effective == CODEPOINT_KP_ENTER {
        "enter"
    } else if effective == CODEPOINT_SPACE {
        "space"
    } else if effective == CODEPOINT_BACKSPACE {
        "backspace"
    } else if effective == FUNC_DELETE {
        "delete"
    } else if effective == FUNC_INSERT {
        "insert"
    } else if effective == FUNC_HOME {
        "home"
    } else if effective == FUNC_END {
        "end"
    } else if effective == FUNC_PAGE_UP {
        "pageUp"
    } else if effective == FUNC_PAGE_DOWN {
        "pageDown"
    } else if effective == ARROW_UP {
        "up"
    } else if effective == ARROW_DOWN {
        "down"
    } else if effective == ARROW_LEFT {
        "left"
    } else if effective == ARROW_RIGHT {
        "right"
    } else if (48..=57).contains(&effective)
        || (97..=122).contains(&effective)
        || char::from_u32(effective as u32).is_some_and(is_symbol_key)
    {
        let ch = char::from_u32(effective as u32)?;
        return format_key_name_with_modifiers(&ch.to_string(), modifier);
    } else {
        return None;
    };
    format_key_name_with_modifiers(key_name, modifier)
}

/// Parses raw terminal bytes into a canonical key id, if recognized.
///
/// Returns strings like `ctrl+c`, `shift+enter`, or `alt+left`, and `None`
/// for unrecognized bytes.
pub fn parse_key(data: &str) -> Option<String> {
    if let Some(kitty) = parse_kitty_sequence(data) {
        let logical =
            logical_shifted_symbol_candidate(kitty.shifted_key, kitty.modifier, SYMBOL_KEYS);
        return format_parsed_key(
            logical
                .map(|(codepoint, _)| codepoint)
                .unwrap_or(kitty.codepoint),
            logical
                .map(|(_, modifier)| modifier)
                .unwrap_or(kitty.modifier),
            kitty.base_layout_key,
        );
    }

    if let Some(other) = parse_modify_other_keys_sequence(data) {
        let logical = logical_shifted_symbol_candidate(
            Some(other.codepoint),
            other.modifier,
            SHIFTED_SYMBOL_KEYS,
        );
        return format_parsed_key(
            logical
                .map(|(codepoint, _)| codepoint)
                .unwrap_or(other.codepoint),
            logical
                .map(|(_, modifier)| modifier)
                .unwrap_or(other.modifier),
            None,
        );
    }

    // Mode-aware legacy sequences: with Kitty active, ambiguous bytes are
    // terminal custom mappings, not alt combinations.
    if is_kitty_protocol_active() && (data == "\x1b\r" || data == "\n") {
        return Some("shift+enter".to_string());
    }

    for (sequence, id) in LEGACY_SEQUENCE_KEY_IDS {
        if *sequence == data {
            return Some((*id).to_string());
        }
    }

    if data == "\x1b" {
        return Some("escape".to_string());
    }
    if data == "\x1c" {
        return Some("ctrl+\\".to_string());
    }
    if data == "\x1d" {
        return Some("ctrl+]".to_string());
    }
    if data == "\x1f" {
        return Some("ctrl+-".to_string());
    }
    if data == "\x1b\x1b" {
        return Some("ctrl+alt+[".to_string());
    }
    if data == "\x1b\x1c" {
        return Some("ctrl+alt+\\".to_string());
    }
    if data == "\x1b\x1d" {
        return Some("ctrl+alt+]".to_string());
    }
    if data == "\x1b\x1f" {
        return Some("ctrl+alt+-".to_string());
    }
    if data == "\t" {
        return Some("tab".to_string());
    }
    if data == "\r" || (!is_kitty_protocol_active() && data == "\n") || data == "\x1bOM" {
        return Some("enter".to_string());
    }
    if data == "\x00" {
        return Some("ctrl+space".to_string());
    }
    if data == " " {
        return Some("space".to_string());
    }
    if data == "\x7f" {
        return Some("backspace".to_string());
    }
    if data == "\x08" {
        return Some(
            if is_windows_terminal_session() {
                "ctrl+backspace"
            } else {
                "backspace"
            }
            .to_string(),
        );
    }
    if data == "\x1b[Z" {
        return Some("shift+tab".to_string());
    }
    if !is_kitty_protocol_active() && data == "\x1b\r" {
        return Some("alt+enter".to_string());
    }
    if !is_kitty_protocol_active() && data == "\x1b " {
        return Some("alt+space".to_string());
    }
    if data == "\x1b\x7f" || data == "\x1b\x08" {
        return Some("alt+backspace".to_string());
    }
    if !is_kitty_protocol_active() && data == "\x1bB" {
        return Some("alt+left".to_string());
    }
    if !is_kitty_protocol_active() && data == "\x1bF" {
        return Some("alt+right".to_string());
    }
    if !is_kitty_protocol_active() && data.len() == 2 && data.starts_with('\x1b') {
        let code = data.as_bytes()[1] as i32;
        if (1..=26).contains(&code) {
            let ch = char::from_u32((code + 96) as u32)?;
            return Some(format!("ctrl+alt+{ch}"));
        }
        let ch = char::from_u32(code as u32)?;
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || is_symbol_key(ch) {
            return Some(format!("alt+{ch}"));
        }
    }
    if data == "\x1b[A" {
        return Some("up".to_string());
    }
    if data == "\x1b[B" {
        return Some("down".to_string());
    }
    if data == "\x1b[C" {
        return Some("right".to_string());
    }
    if data == "\x1b[D" {
        return Some("left".to_string());
    }
    if data == "\x1b[H" || data == "\x1bOH" {
        return Some("home".to_string());
    }
    if data == "\x1b[F" || data == "\x1bOF" {
        return Some("end".to_string());
    }
    if data == "\x1b[3~" {
        return Some("delete".to_string());
    }
    if data == "\x1b[5~" {
        return Some("pageUp".to_string());
    }
    if data == "\x1b[6~" {
        return Some("pageDown".to_string());
    }

    if data.len() == 1 {
        let code = data.as_bytes()[0] as i32;
        if (1..=26).contains(&code) {
            let ch = char::from_u32((code + 96) as u32)?;
            return Some(format!("ctrl+{ch}"));
        }
        if (32..=126).contains(&code) {
            return Some(data.to_string());
        }
    }

    None
}

const KITTY_PRINTABLE_ALLOWED_MODIFIERS: u32 = SHIFT | LOCK_MASK;

/// Decodes a Kitty CSI-u sequence into a printable character, if applicable.
///
/// With Kitty flag 1 terminals send CSI-u for plain printable keys. Only
/// plain or shift-modified keys decode; ctrl, alt, and unsupported modifiers
/// stay with keybinding matching. Prefers the shifted keycode when Shift is
/// held.
pub fn decode_kitty_printable(data: &str) -> Option<String> {
    let parsed = parse_kitty_sequence(data)?;
    if !data.ends_with('u') {
        return None;
    }
    let modifier = parsed.modifier;
    if modifier & !KITTY_PRINTABLE_ALLOWED_MODIFIERS != 0 {
        return None;
    }
    if modifier & (ALT | CTRL) != 0 {
        return None;
    }
    let mut effective = parsed.codepoint;
    if modifier & SHIFT != 0
        && let Some(shifted) = parsed.shifted_key
    {
        effective = shifted;
    }
    let effective = normalize_kitty_functional_codepoint(effective);
    if !(32..=0x10FFFF).contains(&effective) {
        return None;
    }
    char::from_u32(effective as u32).map(|c| c.to_string())
}

fn decode_modify_other_keys_printable(data: &str) -> Option<String> {
    let parsed = parse_modify_other_keys_sequence(data)?;
    let modifier = parsed.modifier & !LOCK_MASK;
    if modifier & !SHIFT != 0 {
        return None;
    }
    if !(32..=0x10FFFF).contains(&parsed.codepoint) {
        return None;
    }
    char::from_u32(parsed.codepoint as u32).map(|c| c.to_string())
}

/// Decodes Kitty or `modifyOtherKeys` printable sequences into a character.
pub fn decode_printable_key(data: &str) -> Option<String> {
    decode_kitty_printable(data).or_else(|| decode_modify_other_keys_printable(data))
}
