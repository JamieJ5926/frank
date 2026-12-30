//! Raw-byte key probe for `frank-tui`.
//!
//! The terminal unit is not built yet, so run this after `stty raw -echo`:
//! `sh -c 'stty raw -echo; ./target/debug/examples/keys_probe'`.
//! A minimal ESC-aware splitter (local to this example) groups stdin bytes
//! into key sequences; each prints its escaped bytes, the `parse_key` result,
//! and which of a few `tui.*` keybindings match. Exits on ctrl+c (`\x03`,
//! `tui.input.copy`) and restores the tty with `stty sane`.

#![allow(unused_crate_dependencies)]

use std::io::Read;

use frank_tui::keybindings::{KeybindingsManager, get_keybindings, tui_keybindings};
use frank_tui::keys::{is_key_release, is_key_repeat, parse_key};

/// Demo watch list: a few `tui.*` ids that show off matching well.
const WATCH: &[&str] = &[
    "tui.input.submit",
    "tui.input.newLine",
    "tui.input.tab",
    "tui.input.copy",
    "tui.editor.cursorUp",
    "tui.editor.cursorDown",
    "tui.editor.cursorLeft",
    "tui.editor.cursorRight",
    "tui.editor.cursorLineStart",
    "tui.editor.cursorLineEnd",
    "tui.select.cancel",
];

/// Escapes a sequence for display: printable ASCII as-is, everything else as
/// `\xNN`, with ESC shown as `\x1b` and common controls named.
fn escape_sequence(sequence: &str) -> String {
    let bytes = sequence.as_bytes();
    let mut out = String::new();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &sequence[index..];
        if let Some((_, ch)) = rest.char_indices().next()
            && ch.is_ascii_graphic()
        {
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let byte = bytes[index];
        match byte {
            0x1b => out.push_str("\\x1b"),
            0x0d => out.push_str("\\r"),
            0x0a => out.push_str("\\n"),
            0x09 => out.push_str("\\t"),
            0x00..=0x1f | 0x7f => out.push_str(&format!("\\x{byte:02x}")),
            _ => {
                let ch = rest.chars().next().unwrap_or('\u{FFFD}');
                out.push(ch);
                index += ch.len_utf8();
                continue;
            }
        }
        index += 1;
    }
    out
}

/// Minimal ESC-aware splitter: an ESC starts a sequence that runs until a
/// final byte (a letter, `~`, or `u`), or until the next byte cannot continue
/// the sequence; lone ESC stays its own sequence.
fn split_sequences(buffer: &[u8]) -> Vec<String> {
    let mut sequences = Vec::new();
    let text = String::from_utf8_lossy(buffer);
    let mut current = String::new();
    let mut in_escape = false;
    for ch in text.chars() {
        if !in_escape {
            if ch == '\x1b' {
                if !current.is_empty() {
                    sequences.push(std::mem::take(&mut current));
                }
                current.push(ch);
                in_escape = true;
            } else if current.is_empty() {
                sequences.push(ch.to_string());
            } else {
                current.push(ch);
            }
            continue;
        }
        current.push(ch);
        if ch == '\x1b' {
            sequences.push(std::mem::take(&mut current));
            current.push(ch);
            continue;
        }
        if current.len() == 2 {
            // After ESC, a second byte decides: `[`/`O` continue a CSI/SS3
            // sequence, anything else is a two-byte alt combo or lone ESC.
            if ch != '[' && ch != 'O' {
                sequences.push(std::mem::take(&mut current));
                in_escape = false;
            }
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '~' || ch == 'u' {
            sequences.push(std::mem::take(&mut current));
            in_escape = false;
        }
    }
    if !current.is_empty() {
        sequences.push(current);
    }
    sequences
}

fn print_sequence(sequence: &str, manager: &KeybindingsManager) {
    let parsed = parse_key(sequence).unwrap_or_else(|| "<unrecognized>".to_string());
    let mut hits: Vec<&str> = WATCH
        .iter()
        .copied()
        .filter(|id| manager.matches(sequence, id))
        .collect();
    hits.sort_unstable();
    let mut markers = String::new();
    if is_key_release(sequence) {
        markers.push_str(" release");
    }
    if is_key_repeat(sequence) {
        markers.push_str(" repeat");
    }
    println!(
        "bytes={:<28} parse={:<16} match=[{}]{}",
        escape_sequence(sequence),
        parsed,
        hits.join(", "),
        markers,
    );
}

fn main() {
    let manager = KeybindingsManager::new(tui_keybindings(), Vec::new());
    let _ = get_keybindings;
    println!("keys_probe: type keys, ctrl+c (tui.input.copy) quits");
    let stdin = std::io::stdin();
    let mut locked = stdin.lock();
    let mut buffer = [0u8; 256];
    loop {
        let count = locked.read(&mut buffer).unwrap_or(0);
        if count == 0 {
            break;
        }
        for sequence in split_sequences(&buffer[..count]) {
            print_sequence(&sequence, &manager);
            if sequence == "\x03" {
                println!("keys_probe: quit (ctrl+c)");
                return;
            }
        }
    }
}
