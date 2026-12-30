//! The boundary round outside text (a page, a search result) on its way to the model.

use std::borrow::Cow;

use crate::card::{UNTRUSTED_CLOSE, UNTRUSTED_NOTE, UNTRUSTED_OPEN, UNTRUSTED_TAG};

/// `text` fenced as data from `source`; empty `text` stays empty. Callers pass a `source` label
/// Frank picks, and call this as the last step on the outside text (after any decoding or cut),
/// so nothing can rebuild a tag afterwards.
pub fn wrap(source: &str, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    // A server name may become a source: it must not end the quoted attribute or the tag.
    let source = source.replace(
        |c: char| matches!(c, '"' | '<' | '>') || c.is_control(),
        "_",
    );
    [
        UNTRUSTED_OPEN,
        &source,
        UNTRUSTED_NOTE,
        &neutralise(text),
        UNTRUSTED_CLOSE,
    ]
    .concat()
}

/// Escapes the `<` of every opening or closing boundary tag in `text`.
fn neutralise(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    for (at, _) in text.match_indices('<') {
        if starts_tag(&text[at + 1..]) {
            out.push_str(&text[copied..at]);
            out.push_str("&lt;");
            copied = at + 1;
        }
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// Whether `rest`, the text after a `<`, reads as the tag. No `>` is required.
/// The scan ends at the first visible character that does not fit, at the latest the next `<`,
/// so all the scans together stay linear.
fn starts_tag(rest: &str) -> bool {
    let mut seen = rest.chars().filter(|&c| !ignorable(c)).peekable();
    seen.next_if_eq(&'/');
    UNTRUSTED_TAG
        .chars()
        .all(|want| seen.next().is_some_and(|c| c.eq_ignore_ascii_case(&want)))
}

/// Characters a reader does not see as breaking up a word: whitespace, controls, Unicode's
/// Default_Ignorable_Code_Point set and the interlinear annotation marks (U+FFF9-FFFB).
fn ignorable(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{34f}'
                | '\u{61c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}
