//! The card preview of a tool call whose arguments are still streaming. The model writes a call's
//! arguments as JSON, and the chat draws what has arrived so far: the diff rows of an edit, the last
//! lines of a write's content, or a `task` call's children (`task::card`). The stream names no tool,
//! so the tool is recognised from its argument keys. Other tools can share a key, so a write also
//! needs its target path before a card opens.

use frank_tool_api::api::CardBody;
use frank_tools::write::PREVIEW_LINES;
use frank_theme::chat_theme::Look;
use std::str::CharIndices;

/// Stands between a preview diff row's sign (and separator space, if any) and the line's own text:
/// the row has no line number, so digits after it belong to the line. The painter
/// (`frank-tui-chat`, `chat/tool_diff.rs`) holds the same char and never draws it.
const LINE_START: char = '\u{1f}';

/// The tool a streamed call is, and the card body its arguments show so far.
pub struct StreamPreview {
    pub tool: &'static str,
    pub body: CardBody,
}

/// The preview of a streamed call's arguments; `None` while they show no tool yet.
pub fn streaming_body(args: &str, look: &Look) -> Option<StreamPreview> {
    if let Some(body) = super::task::card::spawning_body(args, look) {
        return Some(StreamPreview {
            tool: super::task::NAME.as_str(),
            body,
        });
    }
    let pairs = json_strings(args);
    // An edit's `edits` holds objects, so the string-valued keys it streams are `oldText` and
    // `newText`; `patch` is the other edit form.
    if pairs
        .iter()
        .any(|(key, _)| matches!(key.as_str(), "patch" | "oldText" | "newText"))
    {
        let mut rows: Vec<String> = Vec::new();
        for (key, value) in &pairs {
            match key.as_str() {
                "patch" => rows.extend(value.lines().map(patch_row)),
                "oldText" => {
                    rows.extend(value.lines().map(|line| format!("- {LINE_START}{line}")));
                }
                "newText" => {
                    rows.extend(value.lines().map(|line| format!("+ {LINE_START}{line}")));
                }
                _ => {}
            }
        }
        let shown = rows.split_off(rows.len().saturating_sub(PREVIEW_LINES));
        if shown.is_empty() {
            return None;
        }
        return Some(StreamPreview {
            tool: frank_tools::edit::NAME.as_str(),
            body: CardBody::Diff(shown.join("\n")),
        });
    }
    let (_, content) = pairs.iter().find(|(key, _)| key == "content")?;
    // A write names its target, so an object with only a `content` key (a memory or MCP call) opens no card.
    if !pairs
        .iter()
        .any(|(key, _)| matches!(key.as_str(), "path" | "file_path"))
    {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let shown = lines.len().min(PREVIEW_LINES);
    let first = lines.len() - shown + 1;
    let tail = lines[lines.len() - shown..].join("\n");
    Some(StreamPreview {
        tool: frank_tools::write::NAME.as_str(),
        body: CardBody::Text(frank_tool_api::card::numbered(&tail, first)),
    })
}

/// A streamed patch line as a preview row: `LINE_START` after its sign. A line with no sign, such
/// as a `@@` hunk header, is left as it is.
fn patch_row(line: &str) -> String {
    match line.as_bytes().first() {
        Some(b'+' | b'-' | b' ') => format!("{}{LINE_START}{}", &line[..1], &line[1..]),
        _ => line.to_owned(),
    }
}

/// The char a `\u` escape decodes to, its four hex digits read from `chars` just after the `u`. A
/// high surrogate takes the `\u` low surrogate that follows it, as one char; a lone or cut-off
/// surrogate decodes to nothing.
fn unicode_escape(chars: &mut CharIndices<'_>) -> Option<char> {
    let unit = hex_unit(chars)?;
    if !(0xD800..=0xDBFF).contains(&unit) {
        return char::from_u32(unit);
    }
    let mut ahead = chars.clone();
    if ahead.next()?.1 != '\\' || ahead.next()?.1 != 'u' {
        return None;
    }
    let low = hex_unit(&mut ahead)?;
    if !(0xDC00..=0xDFFF).contains(&low) {
        return None;
    }
    *chars = ahead;
    char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00))
}

/// The value of the next four characters as hex digits; `None` when they are not four hex digits.
fn hex_unit(chars: &mut CharIndices<'_>) -> Option<u32> {
    let hex: String = chars.by_ref().take(4).map(|(_, ch)| ch).collect();
    if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        u32::from_str_radix(&hex, 16).ok()
    } else {
        None
    }
}

/// The `(key, value)` pair of every string value in possibly cut-off JSON. A string is a key when
/// the next non-space character after its closing quote is `:`; a value takes the most recent key.
/// An unterminated string counts as a value only when it opens right after a `:`, a value still
/// streaming.
fn json_strings(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut key = String::new();
    let mut last_sig = ' ';
    let mut chars = text.char_indices();
    while let Some((_, ch)) = chars.next() {
        if ch != '"' {
            if !ch.is_whitespace() {
                last_sig = ch;
            }
            continue;
        }
        let opens_value = last_sig == ':';
        let mut value = String::new();
        let mut escaped = false;
        let mut close = None;
        while let Some((at, ch)) = chars.next() {
            if escaped {
                escaped = false;
                match ch {
                    'n' => value.push('\n'),
                    't' => value.push('\t'),
                    'b' => value.push('\u{8}'),
                    'f' => value.push('\u{c}'),
                    'r' => {}
                    'u' => {
                        if let Some(decoded) = unicode_escape(&mut chars) {
                            value.push(decoded);
                        }
                    }
                    other => value.push(other),
                }
            } else {
                match ch {
                    '\\' => escaped = true,
                    '"' => {
                        close = Some(at);
                        break;
                    }
                    _ => value.push(ch),
                }
            }
        }
        match close {
            Some(at) => {
                if text[at + 1..].trim_start().starts_with(':') {
                    key = value;
                } else if opens_value {
                    pairs.push((key.clone(), value));
                }
                last_sig = '"';
            }
            None if opens_value => pairs.push((key.clone(), value)),
            None => {}
        }
    }
    pairs
}
