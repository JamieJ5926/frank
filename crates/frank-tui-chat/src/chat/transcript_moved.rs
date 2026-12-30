use std::borrow::Cow;

use frank_tui::{visible_width, wrap_text_with_ansi};
use ratatui::text::{Line, Span};

use super::super::look::Look;
use super::super::selection::{Join, Row, soft_joins};
use super::{fg, gutter, thinking_label_fit};
use crate::approval_row::drop_unbound;

/// Error text wrapped to the pane, with the repeat-count suffix. Shared by the builder and the
/// height counter so both agree on the wrap.
fn error_pieces(
    text: &str,
    look: &Look,
    count: u32,
    width: usize,
) -> (Vec<(String, Join)>, String) {
    let suffix = if count > 1 {
        look.theme
            .error_repeat
            .replace("{count}", &count.to_string())
    } else {
        String::new()
    };
    let start = visible_width(&gutter(look)) + visible_width(&look.theme.error_prefix);
    let room = width.saturating_sub(start + visible_width(&suffix)).max(1);
    let mut pieces: Vec<(String, Join)> = Vec::new();
    for paragraph in text.split('\n') {
        let paragraph = expand_tabs(paragraph);
        let wrapped = wrap_text_with_ansi(&paragraph, room);
        let joins = soft_joins(&paragraph, &wrapped);
        pieces.extend(wrapped.into_iter().zip(joins));
    }
    (pieces, suffix)
}

/// How many wrapped error rows show: all of them when expanded, else `collapsedErrorLines`.
fn error_shown(total: usize, expanded: bool, look: &Look) -> usize {
    if expanded {
        total
    } else {
        look.theme.collapsed_error_lines.max(1)
    }
}

/// An error block: the rail, the `errorPrefix` on the first row, and the text wrapped to the pane
/// with later rows hanging under it. With detail off it draws the first `collapsedErrorLines`
/// wrapped rows, then a `moreLines` hint counting the rows it hides, which keeps its expand key
/// whole where that fits; with detail on it draws all of them. A repeat count above one adds the
/// `errorRepeat` suffix to the last text row.
pub(super) fn error_block(
    text: &str,
    count: u32,
    look: &Look,
    expanded: bool,
    width: u16,
) -> Vec<Row> {
    let rail = gutter(look);
    let hang = visible_width(&look.theme.error_prefix);
    let start = visible_width(&rail) + hang;
    let (mut pieces, suffix) = error_pieces(text, look, count, usize::from(width));
    let shown = error_shown(pieces.len(), expanded, look);
    let hidden = pieces.len().saturating_sub(shown);
    pieces.truncate(shown);
    let blank = " ".repeat(hang);
    let last = pieces.len().saturating_sub(1);
    let colour = fg(look.theme.error_colour);
    let mut lines: Vec<Row> = pieces
        .into_iter()
        .enumerate()
        .map(|(at, (piece, join))| {
            let lead = if at == 0 {
                &look.theme.error_prefix
            } else {
                &blank
            };
            let tail = if at == last { suffix.as_str() } else { "" };
            Row::text(
                Line::from(Span::styled(format!("{rail}{lead}{piece}{tail}"), colour)),
                start,
                join,
            )
        })
        .collect();
    if hidden > 0 && !error_more_template(hidden, look).is_empty() {
        let more = error_more_template(hidden, look).replace("{count}", &hidden.to_string());
        let room = usize::from(width).saturating_sub(start).max(1);
        let more = thinking_label_fit(&more, &look.expand_key_label, room, &look.theme.ellipsis);
        lines.push(Row::chrome(Line::from(Span::styled(
            format!("{rail}{blank}{more}"),
            fg(look.theme.tool_more),
        ))));
    }
    lines
}

/// The `moreLines` or `moreLineOne` template for `hidden` rows, without its key part when the
/// expand key is unbound. Empty when that leaves nothing, and then no fold row is drawn.
fn error_more_template(hidden: usize, look: &Look) -> Cow<'_, str> {
    let template = if hidden == 1 {
        &look.theme.more_line_one
    } else {
        &look.theme.more_lines
    };
    drop_unbound(template, &[("key", &look.expand_key_label)])
}

pub(super) fn error_height(
    text: &str,
    count: u32,
    look: &Look,
    expanded: bool,
    width: u16,
) -> usize {
    let (pieces, _) = error_pieces(text, look, count, usize::from(width));
    let total = pieces.len();
    let shown = error_shown(total, expanded, look);
    total.min(shown) + usize::from(total > shown && !error_more_template(total - shown, look).is_empty())
}

/// Replaces each tab with spaces up to the next four-column stop, counted from the start of
/// the code text. Ratatui drops control characters, so a raw tab would vanish from the row.
pub(super) fn expand_tabs(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for ch in code.chars() {
        if ch == '\t' {
            let column = visible_width(&out);
            out.extend(std::iter::repeat_n(' ', 4 - column % 4));
        } else {
            out.push(ch);
        }
    }
    out
}
