//! `---` YAML frontmatter parsing.

use anyhow::{Result, anyhow};
use serde_json::{Map, Value};

/// A document split into its YAML header fields and its body.
#[derive(Debug, Clone, PartialEq)]
pub struct Frontmatter {
    /// The parsed YAML header, untouched (pi returns whatever `yaml.parse` gives). An empty
    /// object when there is no header block or the header is `null`.
    pub fields: Value,
    /// Text after the closing `---`, trimmed. The whole normalized text when there is no block.
    pub body: String,
    /// The 1-based line of the original text that `body`'s first row is on.
    pub body_line: usize,
}

/// Parse a `---`-delimited YAML header from the start of `text`.
///
/// Errors when a header block is present but is not valid YAML, or has no closing `---` line.
pub fn parse(text: &str) -> Result<Frontmatter> {
    let normalized = normalize_newlines(text);
    let Some((yaml, body, body_start)) = split(&normalized)? else {
        return Ok(Frontmatter {
            fields: Value::Object(Map::new()),
            body: normalized,
            body_line: 1,
        });
    };
    let body_line = normalized[..body_start].matches('\n').count() + 1;
    if yaml.is_empty() {
        return Ok(Frontmatter {
            fields: Value::Object(Map::new()),
            body: body.to_string(),
            body_line,
        });
    }
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(yaml).map_err(|e| anyhow!("invalid frontmatter YAML: {e}"))?;
    let fields = match serde_json::to_value(parsed)? {
        Value::Null => Value::Object(Map::new()),
        other => other,
    };
    Ok(Frontmatter {
        fields,
        body: body.to_string(),
        body_line,
    })
}

fn normalize_newlines(text: &str) -> String {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// Returns the YAML slice, the trimmed body and the byte offset where the body starts, or `None`
/// when there is no block.
/// An empty block yields an empty YAML slice, which `parse` treats as no fields.
/// A block that opens with `---` but has no closing `---` line is an error, not a body.
fn split(normalized: &str) -> Result<Option<(&str, &str, usize)>> {
    let Some(rest) = normalized.strip_prefix("---") else {
        return Ok(None);
    };
    // pi slices the YAML from UTF-16 index 4, skipping one character after `---`.
    let Some(first) = rest.chars().next() else {
        return Ok(None);
    };
    let start = 3 + first.len_utf8();
    // `close` is relative to offset 3, so the closing `\n---` starts at absolute `close + 3`.
    let Some(close) = rest.find("\n---") else {
        return Err(anyhow!("unclosed frontmatter block: no closing `---` line"));
    };
    let tail = &normalized[close + 7..];
    let body = js_trim(tail);
    let body_start = normalized.len() - tail.trim_start_matches(is_js_space).len();
    if start >= close + 3 {
        return Ok(Some(("", body, body_start)));
    }
    // The YAML keeps the newline that ends its last line, so a block scalar such as `|` keeps it.
    let Some(yaml) = normalized.get(start..close + 4) else {
        return Ok(None);
    };
    Ok(Some((yaml, body, body_start)))
}

/// JavaScript `String.prototype.trim`: Unicode White_Space without U+0085, plus U+FEFF.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

