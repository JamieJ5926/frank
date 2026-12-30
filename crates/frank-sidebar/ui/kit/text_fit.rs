//! Where the side panel cuts and wraps text. A width is counted a grapheme at a time, as ratatui paints it.

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

const MARK: &str = "…";

fn cells(symbol: &str) -> usize {
    usize::from(symbol.cell_width())
}

/// The cells `text` paints in.
pub fn cell_width(text: &str) -> usize {
    Span::raw(text).styled_graphemes(Style::default()).map(|grapheme| cells(grapheme.symbol)).sum()
}

/// The longest run of whole graphemes at the start of `text` that fits `width` cells, with no ellipsis.
pub fn prefix(text: &str, width: usize) -> String {
    let mut used = 0;
    Span::raw(text)
        .styled_graphemes(Style::default())
        .take_while(|grapheme| {
            used += cells(grapheme.symbol);
            used <= width
        })
        .map(|grapheme| grapheme.symbol)
        .collect()
}

/// `text` cut to `width` cells, ending in `…` when anything was dropped.
pub fn cut(text: &str, width: usize) -> String {
    if cell_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = prefix(text, width - 1);
    out.push_str(MARK);
    out
}

/// `text` cut as [`cut`] does, then padded on the right to `width` cells.
pub fn clip(text: &str, width: usize) -> String {
    let mut out = cut(text, width);
    let pad = width.saturating_sub(cell_width(&out));
    out.extend(std::iter::repeat_n(' ', pad));
    out
}

/// A styled line cut to `width` cells. The `…` takes the style of the span it cuts.
pub fn clip_line(mut line: Line<'static>, width: usize) -> Line<'static> {
    if line.spans.iter().map(|span| cell_width(&span.content)).sum::<usize>() <= width {
        return line;
    }
    let mut left = width.saturating_sub(1);
    for span in std::mem::take(&mut line.spans) {
        let used = cell_width(&span.content);
        if used <= left {
            left -= used;
            line.spans.push(span);
            continue;
        }
        if width > 0 {
            let head = prefix(&span.content, left);
            if !head.is_empty() {
                line.spans.push(Span::styled(head, span.style));
            }
            line.spans.push(Span::styled(MARK, span.style));
        }
        break;
    }
    line
}

/// [`clip_line`], then padded on the right to `width` cells.
pub fn fit_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut line = clip_line(line, width);
    let used = line.spans.iter().map(|span| cell_width(&span.content)).sum::<usize>();
    if used < width {
        line.spans.push(Span::raw(" ".repeat(width - used)));
    }
    line
}

/// A styled line as rows, so none of it is cut: the first of at most `first` cells, the later ones of at most
/// `rest`, hanging `hang` cells. A row breaks at a space, or inside a word longer than the row. The first row
/// never breaks inside its first `hang` cells, so a number or list marker stays with its label.
pub fn wrap(line: Line<'static>, first: usize, rest: usize, hang: usize) -> Vec<Line<'static>> {
    let graphemes = || line.spans.iter().flat_map(|span| span.styled_graphemes(Style::default()));
    if graphemes().map(|cell| cells(cell.symbol)).sum::<usize>() <= first {
        return vec![line];
    }
    // A row too narrow for the hang gives the whole width to the text.
    let hang_pad = if rest > hang + 1 { hang } else { 0 };
    let all: Vec<_> = graphemes().collect();
    let space = |at: usize| all[at].symbol.trim().is_empty();
    let mut rows = Vec::new();
    let mut start = 0;
    while start < all.len() {
        let (pad, width) = if start == 0 { (0, first) } else { (hang_pad, rest) };
        let mut used = pad;
        let mut end = start;
        while end < all.len() && used + cells(all[end].symbol) <= width {
            used += cells(all[end].symbol);
            end += 1;
        }
        // A grapheme wider than the row still takes one, so the loop moves on.
        end = end.max(start + 1);
        let mut next = end;
        if end < all.len() {
            let from = if start == 0 { hang.max(1) } else { start + 1 };
            if let Some(at) = (from..=end).rev().find(|&at| space(at)) {
                end = at;
                next = at;
            }
            while next < all.len() && space(next) {
                next += 1;
            }
        }
        while end > start && space(end - 1) {
            end -= 1;
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        for cell in &all[start..end] {
            match spans.last_mut() {
                Some(span) if span.style == cell.style => span.content.to_mut().push_str(cell.symbol),
                _ => spans.push(Span::styled(cell.symbol.to_owned(), cell.style)),
            }
        }
        rows.push(Line::from(spans));
        start = next;
    }
    rows
}

/// `parts` joined by `separator` into rows, the first of at most `first` cells and the later ones of at most
/// `rest`. A row breaks between parts; a part wider than its row is wrapped as [`wrap`] does. The first row is
/// empty when `first` is narrower than `rest` and not even the first word fits it.
pub fn wrap_parts(parts: &[impl AsRef<str>], separator: &str, first: usize, rest: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for part in parts {
        let part = part.as_ref();
        let room = if rows.len() <= 1 { first } else { rest };
        if let Some(row) = rows.last_mut()
            && cell_width(row) + cell_width(separator) + cell_width(part) <= room
        {
            row.push_str(separator);
            row.push_str(part);
            continue;
        }
        let mut width = if rows.is_empty() { first } else { rest };
        if rows.is_empty() && first < rest && part.split(' ').next().is_some_and(|word| cell_width(word) > first) {
            rows.push(String::new());
            width = rest;
        }
        rows.extend(
            wrap(Line::from(part.to_owned()), width, rest, 0)
                .into_iter()
                .map(|row| row.spans.into_iter().map(|span| span.content).collect::<String>()),
        );
    }
    rows
}
