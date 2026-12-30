//! The two helpers both wire protocols need: a row header validated into the request's
//! `HeaderMap`, and a streamed tool call's arguments parsed into the pair `ToolCall` records its
//! `arguments_error` with.

use anyhow::{Context, Result};
use frank_types::JsonObject;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

/// The most bytes of a malformed call's text its error quotes on each side of the fault.
const ARGUMENTS_EXCERPT_REACH: usize = 200;

pub fn insert_header(map: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let header = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("row header '{name}' is not a valid HTTP header name"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("row header '{name}' is not a valid HTTP header value"))?;
    map.insert(header, value);
    Ok(())
}

/// Separates a malformed call's reason from the full raw argument text it carries. The text that
/// arrived is kept after this mark, so the transcript holds it and the loop and the report reader can
/// read it back with [`split_raw_arguments`].
pub const RAW_ARGUMENTS_MARK: &str = "\u{1e}raw arguments:\u{1e}";

/// Splits a call's `arguments_error` into its reason and the raw argument text kept after the mark.
/// `None` raw text means the error carried none.
pub fn split_raw_arguments(error: &str) -> (&str, Option<&str>) {
    match error.split_once(RAW_ARGUMENTS_MARK) {
        Some((reason, raw)) => (reason, Some(raw)),
        None => (error, None),
    }
}

/// The file, inside the lane's folder, that keeps a refused `yield` call's raw text. The call id keeps
/// ASCII letters, digits, `-`, `_` and `.`; every other character becomes `_`, so the name is one path
/// component.
pub fn refused_yield_file_name(call_id: &str) -> String {
    let sanitized: String = call_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    format!("refused-yield-{sanitized}.txt")
}

/// Parses a finished tool call's arguments. Empty arguments are an empty object. Malformed
/// arguments are an empty object plus the reason, which quotes the text around the fault, and the
/// full raw text after [`RAW_ARGUMENTS_MARK`], so the loop can answer the call with an error instead
/// of failing the whole stream and the text that arrived is kept.
pub fn parse_arguments(name: &str, raw: &str) -> (JsonObject, Option<String>) {
    if raw.trim().is_empty() {
        return (JsonObject::new(), None);
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(arguments)) => (arguments, None),
        Ok(_) => (
            JsonObject::new(),
            Some(format!(
                "tool call '{name}' arguments are not a JSON object; the text sent was: {}{RAW_ARGUMENTS_MARK}{raw}",
                excerpt(raw, 0)
            )),
        ),
        Err(error) => (
            JsonObject::new(),
            Some(format!(
                "tool call '{name}' arguments are not valid JSON: {error}; \
                 the text sent around the fault was: {}{RAW_ARGUMENTS_MARK}{raw}",
                excerpt(raw, fault_offset(raw, &error))
            )),
        ),
    }
}

/// The text around byte `fault` of `raw`, exactly as the model sent it: a control character can be
/// the fault itself, so none is replaced. An ellipsis marks each side that is cut.
fn excerpt(raw: &str, fault: usize) -> String {
    let start = raw.floor_char_boundary(fault.saturating_sub(ARGUMENTS_EXCERPT_REACH));
    let end = raw.ceil_char_boundary(fault.saturating_add(ARGUMENTS_EXCERPT_REACH));
    let before = if start > 0 { "…" } else { "" };
    let after = if end < raw.len() { "…" } else { "" };
    format!("{before}{}{after}", &raw[start..end])
}

/// The byte offset in `raw` that `error` names. serde_json gives a 1-based line and a column that
/// counts bytes since that line's start, so the offset is the length of the earlier lines plus the
/// column.
fn fault_offset(raw: &str, error: &serde_json::Error) -> usize {
    let earlier: usize = raw
        .split_inclusive('\n')
        .take(error.line().saturating_sub(1))
        .map(str::len)
        .sum();
    earlier + error.column()
}
