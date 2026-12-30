use super::service::{Location, SymbolRow};
use serde_json::Value;
use std::fmt::Write;
use std::path::{Path, PathBuf};

pub(super) struct SymbolTarget {
    pub(super) symbol: String,
    pub(super) occurrence: usize,
}

pub(super) fn parse_symbol_target(value: &str) -> Result<SymbolTarget, &'static str> {
    let (symbol, occurrence) = match value.rsplit_once('#') {
        Some((symbol, digits))
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            let occurrence = digits
                .parse::<usize>()
                .map_err(|_| "symbol occurrence is too large")?;
            if occurrence == 0 {
                return Err("symbol occurrence must be one-based");
            }
            (symbol, occurrence)
        }
        _ => (value, 1),
    };
    if symbol.is_empty() || !symbol.chars().all(is_word_character) {
        return Err("symbol must contain only identifier word characters");
    }
    Ok(SymbolTarget {
        symbol: symbol.to_owned(),
        occurrence,
    })
}

pub(super) fn symbol_position(text: &str, target: &SymbolTarget) -> Option<(u32, u32)> {
    let mut remaining = target.occurrence;
    for (line_index, line) in text.lines().enumerate() {
        for (start, _) in line.match_indices(target.symbol.as_str()) {
            if !is_whole_word(line, start, target.symbol.len()) {
                continue;
            }
            remaining -= 1;
            if remaining == 0 {
                let column = line[..start].encode_utf16().count();
                return Some((u32::try_from(line_index).ok()?, u32::try_from(column).ok()?));
            }
        }
    }
    None
}

fn is_whole_word(line: &str, start: usize, length: usize) -> bool {
    let before = line[..start]
        .chars()
        .next_back()
        .is_none_or(|character| !is_word_character(character));
    let after = line[start + length..]
        .chars()
        .next()
        .is_none_or(|character| !is_word_character(character));
    before && after
}

fn is_word_character(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

pub(super) fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

pub(super) fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        if encoded[index] == b'%' {
            let hex = std::str::from_utf8(encoded.get(index + 1..index + 3)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            bytes.push(encoded[index]);
            index += 1;
        }
    }
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// Resolves symlinks so a server's `/private/var/...` and our `/var/...` name one file.
fn canonical(path: PathBuf) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    match (
        path.parent().and_then(|parent| parent.canonicalize().ok()),
        path.file_name(),
    ) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path,
    }
}

pub(super) fn display_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

pub(super) fn locations(value: &Value, root: &Path) -> Vec<Location> {
    let items: Vec<&Value> = match value {
        Value::Null => Vec::new(),
        Value::Array(items) => items.iter().collect(),
        single => vec![single],
    };
    let mut locations: Vec<Location> = items
        .into_iter()
        .filter_map(|item| decode_location(item, root))
        .collect();
    locations.sort();
    locations.dedup();
    locations
}

fn decode_location(value: &Value, root: &Path) -> Option<Location> {
    let (uri, range) = match value.get("uri").and_then(Value::as_str) {
        Some(uri) => (uri, value.get("range")?),
        None => (
            value.get("targetUri").and_then(Value::as_str)?,
            value
                .get("targetSelectionRange")
                .or_else(|| value.get("targetRange"))?,
        ),
    };
    let path = canonical(uri_to_path(uri)?);
    location_at(display_path(&path, root), range.get("start")?)
}

fn location_at(path: String, start: &Value) -> Option<Location> {
    Some(Location {
        path,
        line: one_based(start.get("line"))?,
        column: one_based(start.get("character"))?,
    })
}

fn one_based(value: Option<&Value>) -> Option<u32> {
    u32::try_from(value?.as_u64()?).ok()?.checked_add(1)
}

pub(super) fn symbol_rows(value: &Value, file: &Path, root: &Path) -> Vec<SymbolRow> {
    let file = display_path(file, root);
    let mut rows = Vec::new();
    for item in value.as_array().into_iter().flatten() {
        push_symbol(item, 0, &file, root, &mut rows);
    }
    rows
}

fn push_symbol(item: &Value, depth: usize, file: &str, root: &Path, rows: &mut Vec<SymbolRow>) {
    let (Some(name), Some(kind)) = (
        item.get("name").and_then(Value::as_str),
        item.get("kind").and_then(Value::as_u64),
    ) else {
        return;
    };
    let at = match item.get("selectionRange") {
        Some(range) => range
            .get("start")
            .and_then(|start| location_at(file.to_owned(), start)),
        None => item
            .get("location")
            .and_then(|location| decode_location(location, root)),
    };
    if let Some(at) = at {
        rows.push(SymbolRow {
            depth,
            at,
            kind: symbol_kind(kind),
            name: name.to_owned(),
        });
    }
    for child in item
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        push_symbol(child, depth + 1, file, root, rows);
    }
}

pub(super) fn hover_text(hover: &Value) -> String {
    let mut output = String::new();
    if let Some(contents) = hover.get("contents") {
        append_hover(contents, &mut output);
    }
    output
}

fn append_hover(value: &Value, output: &mut String) {
    match value {
        Value::String(text) => output.push_str(text),
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push_str("\n\n");
                }
                append_hover(value, output);
            }
        }
        Value::Object(object) => {
            if let Some(Value::String(text)) = object.get("value") {
                output.push_str(text);
            }
        }
        _ => {}
    }
}

fn symbol_kind(kind: u64) -> &'static str {
    const LABELS: [&str; 27] = [
        "unknown",
        "file",
        "module",
        "namespace",
        "package",
        "class",
        "method",
        "property",
        "field",
        "constructor",
        "enum",
        "interface",
        "function",
        "variable",
        "constant",
        "string",
        "number",
        "boolean",
        "array",
        "object",
        "key",
        "null",
        "enum member",
        "struct",
        "event",
        "operator",
        "type parameter",
    ];
    usize::try_from(kind)
        .ok()
        .and_then(|index| LABELS.get(index))
        .copied()
        .unwrap_or("symbol")
}
