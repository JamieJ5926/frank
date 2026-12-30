//! Session file rendering: the JSONL lines a load writes back, and how entry spans are recorded.

use super::*;

/// The complete file content for `header` and `entries` in order, and the span each entry's line
/// takes in it.
pub(super) fn render_file<'a>(
    header: &SessionHeader,
    entries: impl IntoIterator<Item = &'a SessionEntry>,
) -> Result<(String, Vec<Span>)> {
    let mut content = json_line(header)?;
    let mut spans = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let line = json_entry_line(entry, index as u64 + 1)?;
        spans.push(span_of(content.len() as u64, &line));
        content.push_str(&line);
    }
    Ok((content, spans))
}

