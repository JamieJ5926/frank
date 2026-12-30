//! Key ids: the stable names `[chat]` uses for keys (`sendKey = "alt+enter"`). A key press maps to
//! one id. A printable character has no id; it is typed as text.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const NAMED: [&str; 29] = [
    "enter",
    "alt+enter",
    "alt+up",
    "escape",
    "backspace",
    "delete",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "ctrl+home",
    "alt+left",
    "ctrl+left",
    "alt+right",
    "ctrl+right",
    "alt+backspace",
    "alt+delete",
    "ctrl+end",
    "pageUp",
    "pageDown",
    "tab",
    "shift+tab",
    "]",
    "[",
    "ctrl+]",
    "ctrl+[",
    "ctrl+space",
];

/// The id of a key press, or `None` for a printable character and for keys the chat does not use.
/// The brackets are the exception: the panel binds them, and they type as text when it does not.
/// Shift is ignored, except on tab and Enter, where it makes `shift+tab` and `shift+enter` their own
/// keys, and on a control letter, where `shift+ctrl+p` is its own key. Ctrl with an uppercase
/// letter is that shifted key too: a kitty-protocol terminal can report the letter with ctrl alone.
pub fn key_id(event: &KeyEvent) -> Option<String> {
    let mods = event.modifiers.difference(KeyModifiers::SHIFT);
    let name = match event.code {
        KeyCode::Enter => return Some(format!("{}enter", modifier_prefix(event.modifiers))),
        KeyCode::Esc => "escape",
        KeyCode::Backspace if mods == KeyModifiers::ALT => "alt+backspace",
        KeyCode::Backspace => "backspace",
        KeyCode::Delete if mods == KeyModifiers::ALT => "alt+delete",
        KeyCode::Delete => "delete",
        KeyCode::Left if mods == KeyModifiers::ALT => "alt+left",
        KeyCode::Left if mods == KeyModifiers::CONTROL => "ctrl+left",
        KeyCode::Right if mods == KeyModifiers::ALT => "alt+right",
        KeyCode::Right if mods == KeyModifiers::CONTROL => "ctrl+right",
        KeyCode::Left => "left",
        KeyCode::Right => "right",
        KeyCode::Up if mods == KeyModifiers::ALT => "alt+up",
        KeyCode::Up => "up",
        KeyCode::Down => "down",
        KeyCode::Home if mods == KeyModifiers::CONTROL => "ctrl+home",
        KeyCode::End if mods == KeyModifiers::CONTROL => "ctrl+end",
        KeyCode::PageUp if mods.is_empty() => "pageUp",
        KeyCode::PageDown if mods.is_empty() => "pageDown",
        KeyCode::Home => "home",
        KeyCode::End => "end",
        KeyCode::BackTab if mods.is_empty() => "shift+tab",
        KeyCode::Tab if event.modifiers == KeyModifiers::SHIFT => "shift+tab",
        KeyCode::Tab => "tab",
        KeyCode::Char(c @ (']' | '[')) if mods.is_empty() => return Some(c.to_string()),
        // Legacy terminals encode ctrl+] as byte 0x1d, which crossterm reads as ctrl and '5'.
        KeyCode::Char(']' | '5') if mods == KeyModifiers::CONTROL => "ctrl+]",
        KeyCode::Char('[') if mods == KeyModifiers::CONTROL => "ctrl+[",
        // Legacy terminals encode ctrl+- as byte 0x1f, which crossterm reads as ctrl and '7'.
        KeyCode::Char('-' | '_' | '7') if mods == KeyModifiers::CONTROL => "ctrl+-",
        KeyCode::Char(' ') if mods == KeyModifiers::CONTROL => "ctrl+space",
        KeyCode::Char(c)
            if c.is_ascii_alphabetic()
                && (event.modifiers == KeyModifiers::SHIFT | KeyModifiers::CONTROL
                    || (event.modifiers == KeyModifiers::CONTROL && c.is_ascii_uppercase())) =>
        {
            return Some(format!("shift+ctrl+{}", c.to_ascii_lowercase()));
        }
        KeyCode::Char(c) if mods == KeyModifiers::CONTROL && c.is_ascii_alphabetic() => {
            return Some(format!("ctrl+{}", c.to_ascii_lowercase()));
        }
        KeyCode::Char(c)
            if mods == KeyModifiers::ALT
                && (c.is_ascii_alphabetic()
                    || c.is_ascii_digit()
                    || matches!(c, '=' | '-' | '[' | ']' | '/')) =>
        {
            return Some(format!("alt+{}", c.to_ascii_lowercase()));
        }
        _ => return None,
    };
    Some(name.to_owned())
}

/// The raw terminal bytes of a key press, the form `KeybindingsManager::matches` reads. `None` for
/// a key with no terminal form.
pub fn key_data(event: &KeyEvent) -> Option<String> {
    let shift = event.modifiers.contains(KeyModifiers::SHIFT);
    let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let alt = event.modifiers.contains(KeyModifiers::ALT);
    let super_key = event.modifiers.contains(KeyModifiers::SUPER);
    // xterm's modifier parameter: 1, plus 1 for shift, 2 for alt, 4 for ctrl.
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let csi = |final_byte: char| match modifier {
        1 => format!("\x1b[{final_byte}"),
        m => format!("\x1b[1;{m}{final_byte}"),
    };
    let tilde = |number: u8| match modifier {
        1 => format!("\x1b[{number}~"),
        m => format!("\x1b[{number};{m}~"),
    };
    let body = match event.code {
        KeyCode::Enter if modifier > 1 => return Some(format!("\x1b[13;{modifier}u")),
        KeyCode::Enter => "\r".to_owned(),
        KeyCode::Esc => "\x1b".to_owned(),
        KeyCode::BackTab if !ctrl && !alt && !super_key => return Some("\x1b[Z".to_owned()),
        KeyCode::Tab if shift && !ctrl && !alt && !super_key => return Some("\x1b[Z".to_owned()),
        KeyCode::Tab => "\t".to_owned(),
        KeyCode::Backspace => "\x7f".to_owned(),
        KeyCode::Up => return Some(csi('A')),
        KeyCode::Down => return Some(csi('B')),
        KeyCode::Right => return Some(csi('C')),
        KeyCode::Left => return Some(csi('D')),
        KeyCode::Home => return Some(csi('H')),
        KeyCode::End => return Some(csi('F')),
        KeyCode::Delete => return Some(tilde(3)),
        KeyCode::PageUp => return Some(tilde(5)),
        KeyCode::PageDown => return Some(tilde(6)),
        KeyCode::Char(c) if ctrl && shift && c.is_ascii_alphabetic() => {
            return Some(format!(
                "\x1b[{};{modifier}u",
                c.to_ascii_lowercase() as u32
            ));
        }
        KeyCode::Char(c) if ctrl && c.is_ascii_alphabetic() => {
            ((c.to_ascii_lowercase() as u8 - b'a' + 1) as char).to_string()
        }
        // A control chord with no letter has no byte here; sending the bare character would type it.
        KeyCode::Char(_) if ctrl && !shift => return None,
        KeyCode::Char(c) => c.to_string(),
        _ => return None,
    };
    Some(if alt { format!("\x1b{body}") } else { body })
}

/// The spelling `key_id` emits for `id`, which is the form an override is stored in. Modifiers may
/// come in any order and the letter may be upper case; `None` for an id that names no key.
pub fn canonical_key_id(id: &str) -> Option<String> {
    if NAMED.contains(&id) {
        return Some(id.to_owned());
    }
    let (prefix, key) = id.rsplit_once('+')?;
    let modifiers = modifiers_of(prefix)?;
    if key == "enter" {
        return Some(format!("{}enter", modifier_prefix(modifiers)));
    }
    if key == "space" && modifiers == KeyModifiers::CONTROL {
        return Some("ctrl+space".to_owned());
    }
    let [letter] = key.as_bytes() else {
        return None;
    };
    if *letter == b'-' && modifiers == KeyModifiers::CONTROL {
        return Some("ctrl+-".to_owned());
    }
    let letter_modifiers = modifiers == KeyModifiers::CONTROL
        || modifiers == KeyModifiers::ALT
        || modifiers == KeyModifiers::SHIFT | KeyModifiers::CONTROL;
    let alt_symbol = modifiers == KeyModifiers::ALT
        && (matches!(*letter, b'=' | b'-' | b'[' | b']' | b'/') || letter.is_ascii_digit());
    if !(letter.is_ascii_alphabetic() || alt_symbol) || !letter_modifiers {
        return None;
    }
    let letter = letter.to_ascii_lowercase() as char;
    Some(format!("{}{letter}", modifier_prefix(modifiers)))
}

fn modifiers_of(prefix: &str) -> Option<KeyModifiers> {
    let mut modifiers = KeyModifiers::NONE;
    for name in prefix.split('+') {
        let flag = match name {
            "shift" => KeyModifiers::SHIFT,
            "ctrl" => KeyModifiers::CONTROL,
            "alt" => KeyModifiers::ALT,
            _ => return None,
        };
        if modifiers.contains(flag) {
            return None;
        }
        modifiers |= flag;
    }
    Some(modifiers)
}

fn modifier_prefix(modifiers: KeyModifiers) -> String {
    [
        (KeyModifiers::SHIFT, "shift+"),
        (KeyModifiers::CONTROL, "ctrl+"),
        (KeyModifiers::ALT, "alt+"),
    ]
    .into_iter()
    .filter(|(flag, _)| modifiers.contains(*flag))
    .map(|(_, name)| name)
    .collect()
}
