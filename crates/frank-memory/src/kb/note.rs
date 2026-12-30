//! The YAML-style frontmatter of a plain note (a research note, not a kb entry): the `topic`, `tags`
//! and `date` a search row shows for it. `frank_loader::frontmatter` parses full YAML, but this crate
//! does not depend on the loader, so this reads only the forms notes use: one-line plain or quoted
//! values, and `tags` as `[a, b]`, one value, or a `- item` list.

use chrono::{NaiveDate, NaiveTime};

/// A field is empty when the note does not give it in a form this reads.
#[derive(Debug, Default)]
pub struct Note {
    pub topic: String,
    pub tags: Vec<String>,
    /// UTC midnight of `date`, in epoch milliseconds; `None` when it is missing or not `YYYY-MM-DD`.
    pub date_ms: Option<i64>,
}

/// The note's fields; all empty for a text that does not open with a closed `---` block.
pub fn parse(text: &str) -> Note {
    let mut note = Note::default();
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(text).lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return note;
    }
    let mut key = "";
    for line in lines {
        if line.trim_end() == "---" {
            return note;
        }
        if let Some(item) = line.trim_start().strip_prefix("- ") {
            if key == "tags" {
                push_tag(&mut note.tags, item);
            }
            continue;
        }
        // An indented line belongs to the key above it, so a nested `date:` is not the note's own.
        if line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !(value.is_empty() || value.starts_with([' ', '\t'])) {
            continue;
        }
        key = name.trim_end();
        match key {
            "topic" => note.topic = scalar(value),
            "tags" => match value.trim_start().strip_prefix('[') {
                Some(list) => {
                    if let Some((items, _)) = list.split_once(']') {
                        for item in items.split(',') {
                            push_tag(&mut note.tags, item);
                        }
                    }
                }
                None => push_tag(&mut note.tags, value),
            },
            "date" => {
                note.date_ms = NaiveDate::parse_from_str(&scalar(value), "%Y-%m-%d")
                    .ok()
                    .map(|date| date.and_time(NaiveTime::MIN).and_utc().timestamp_millis());
            }
            _ => {}
        }
    }
    // No closing `---`: the text opens with a rule, not with frontmatter.
    Note::default()
}

fn push_tag(tags: &mut Vec<String>, value: &str) {
    let tag = scalar(value);
    if !tag.is_empty() {
        tags.push(tag);
    }
}

/// A one-line YAML value without its quotes or its trailing comment. A block scalar (`>`, `|`), whose
/// text is on the lines below, reads as empty.
fn scalar(value: &str) -> String {
    let value = value.trim();
    if value.starts_with(['#', '>', '|']) {
        return String::new();
    }
    if value.starts_with('"') {
        // The stream reads one JSON string and leaves what follows it, such as a comment.
        let mut strings = serde_json::Deserializer::from_str(value).into_iter::<String>();
        if let Some(Ok(text)) = strings.next() {
            return text.trim().to_owned();
        }
    }
    if let Some(quoted) = value.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            // `''` is a quote inside the value; a single `'` ends it.
            if c == '\'' && chars.next() != Some('\'') {
                break;
            }
            out.push(c);
        }
        return out.trim().to_owned();
    }
    value
        .split_once(" #")
        .map_or(value, |(text, _)| text)
        .trim_end()
        .to_owned()
}
