//! The input box: a box-drawn frame titled from `Look`, with one row per wrapped input line. Lines
//! wrap by display column, so the cursor maps back to its row and column with the same walk. In vim
//! mode the frame names the mode and carries the Visual selection.

use std::cell::Cell;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::footer::{FooterData, Segment, segment_text, span};
use super::look::Look;
use super::vim::{VimMode, VimPosition, VimView};
use frank_fmt::text::fill;
use frank_tui::utils::{truncate_plain, visible_width};
use unicode_segmentation::UnicodeSegmentation;

mod wrap;
use wrap::wrap_line;

/// Rows the box takes at `width`: two border rows plus one row per wrapped input line, capped at
/// `max_percent` of `area_height` (`chat.inputMaxHeightPercent`) and never under the three rows a
/// frame with one text row needs. A draft past the cap scrolls inside the box.
pub fn input_box_height(
    _look: &Look,
    input: &[String],
    width: u16,
    prompt: &str,
    area_height: u16,
    max_percent: usize,
) -> u16 {
    let text_w = text_width(width, prompt);
    let wanted = visual_rows(input, text_w).len() + 2;
    let cap = (usize::from(area_height) * max_percent / 100).max(3);
    u16::try_from(wanted.min(cap)).unwrap_or(u16::MAX)
}

/// The prompt the input box draws: the theme's `inputPrompt`. Its width is the text's indent and
/// where the cursor column starts.
pub fn prompt(look: &Look) -> &str {
    &look.theme.input_prompt
}

/// Draws the box and, when `cursor` is set, scrolls the draft to the cursor's row and returns its
/// cell. A caller passes `None` while another widget owns the keys, except that under an open ask
/// picker the chat passes the cursor of a non-empty draft, so a squeezed box shows the cursor's row,
/// and drops the returned cell: the hardware cursor stays with the picker. `vim` is the input's vim state when
/// `tui.vimMode` is on. `scroll` holds the first visual row the box shows: a draft taller than the
/// box keeps its window until the cursor row leaves it, and the window then moves just far enough
/// to bring the cursor row back. `newline_key` fills `{newline}` in the bottom border's hint;
/// `confirm_key` and `cancel_key` fill `{confirm}` and `{cancel}` in the inline-edit hint. The
/// placeholder shows only while `cursor` is set and the draft is empty.
// The argument list is the whole frame's inputs; a struct for it would only move the list.
#[allow(clippy::too_many_arguments)]
pub fn draw_input_box(
    frame: &mut Frame<'_>,
    area: Rect,
    look: &Look,
    data: &FooterData,
    input: &[String],
    keywords: &[Vec<(usize, usize)>],
    cursor: Option<(usize, usize)>,
    vim: Option<&VimView>,
    scroll: &Cell<usize>,
    newline_key: &str,
    confirm_key: &str,
    cancel_key: &str,
    focused: bool,
) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let width = usize::from(area.width);
    let prompt = prompt(look);
    let text_w = text_width(area.width, prompt);
    let prompt_w = visible_width(prompt);
    // The columns between the prompt and the right border; a row is padded to all of them.
    let inner_w = width.saturating_sub(2 + prompt_w);
    let indent = " ".repeat(prompt_w);
    let shell = input.first().is_some_and(|line| line.starts_with('!'));
    let border = border_style(look, vim, shell, focused);

    let mut lines = vec![top_rule(look, data, width, border, vim, shell)];
    let dim = Style::default().add_modifier(Modifier::DIM);
    let selected = vim.and_then(|view| view.selection);
    let selection = Style::default()
        .fg(Color::Indexed(look.theme.selection_fg))
        .bg(Color::Indexed(look.theme.selection_bg));
    let keyword = Style::default().fg(Color::Indexed(look.theme.input_keyword));
    let prompt_style = look
        .input_prompt_colour
        .map_or_else(Style::default, |colour| {
            Style::default().fg(Color::Indexed(colour))
        });
    let rows = visual_rows(input, text_w);
    let placeholder = (cursor.is_some() && input.len() == 1 && input[0].is_empty())
        .then(|| truncate_plain(look.theme.input_placeholder.as_str(), text_w, ""));
    let visible = usize::from(area.height.saturating_sub(2));
    let cursor_at = cursor.map(|cursor| cursor_in_rows(&rows, cursor));
    let cursor_row = cursor_at.map(|(row, _)| row);
    let first = scroll_offset(scroll.get(), rows.len(), visible, cursor_row);
    scroll.set(first);
    for (row, input_row) in rows.into_iter().enumerate().skip(first).take(visible) {
        let prefix = if row == 0 { prompt } else { indent.as_str() };
        let span = selected.and_then(|(from, to)| selection_span(&input_row, from, to));
        let marked: &[(usize, usize)] = keywords.get(input_row.line).map_or(&[], Vec::as_slice);
        let (segments, pad) = match &placeholder {
            Some(text) => (
                vec![Span::styled(text.clone(), dim)],
                inner_w.saturating_sub(visible_width(text)),
            ),
            None => (
                body_segments(&input_row, marked, keyword, span, selection),
                inner_w.saturating_sub(visible_width(input_row.text)),
            ),
        };
        lines.push(body_row(prefix, prompt_style, segments, pad, border));
    }
    lines.push(bottom_rule(
        look,
        width,
        border,
        newline_key,
        confirm_key,
        cancel_key,
    ));
    frame.render_widget(Paragraph::new(lines), area);

    if area.width < 3 || area.height < 3 {
        return None;
    }
    let (row, col) = cursor_at?;
    let row = row.saturating_sub(first);
    let max_x = usize::from(area.x) + usize::from(area.width) - 2;
    let max_y = usize::from(area.y) + usize::from(area.height) - 2;
    let x = (usize::from(area.x) + 1 + prompt_w + col).min(max_x);
    let y = (usize::from(area.y) + 1 + row).min(max_y);
    Some((
        u16::try_from(x).unwrap_or(u16::MAX),
        u16::try_from(y).unwrap_or(u16::MAX),
    ))
}

/// The first visual row to show: `current` kept within the draft, then moved the least that puts
/// `cursor_row` inside the `visible` rows.
fn scroll_offset(current: usize, total: usize, visible: usize, cursor_row: Option<usize>) -> usize {
    let mut first = current.min(total.saturating_sub(visible));
    if let Some(row) = cursor_row {
        if row < first {
            first = row;
        } else if row >= first + visible {
            first = row + 1 - visible;
        }
    }
    first
}

/// One drawn row of the input: the logical line it came from, where it starts on that line, and
/// the characters it shows.
struct Row<'a> {
    line: usize,
    /// The character column on that line where the row starts.
    offset: usize,
    /// The byte offset on that line where the row starts.
    start: usize,
    text: &'a str,
}

/// The frame's style this frame: with `panel.focusMark` on, an unfocused composer draws `panelBorder`
/// and a focused one the theme's `inputBorder`. Vim's
/// mode colour and the shell keyword colour win over `inputBorder` while the composer holds the keys.
/// A framed chat view draws its own frame in this style.
pub(super) fn border_style(
    look: &Look,
    vim: Option<&VimView>,
    shell: bool,
    focused: bool,
) -> Style {
    let base = if look.focus_mark && !focused {
        look.theme.panel_border
    } else {
        match vim {
            Some(view) if view.mode != VimMode::Insert => mode_colour(look, view.mode),
            _ if shell => look.theme.input_keyword,
            _ => look.theme.input_border,
        }
    };
    Style::default().fg(Color::Indexed(base))
}

/// Columns a row's text may take after the border and the prompt. The last column before the right
/// border stays free, so the cursor at the end of any row has a cell of its own. Never zero, so
/// wrapping always advances; a box that narrow has no free column.
fn text_width(width: u16, prompt: &str) -> usize {
    usize::from(width)
        .saturating_sub(3 + visible_width(prompt))
        .max(1)
}

/// Every visual row of the input, in order. An empty input is one empty row. The height, the scroll
/// and the drawing all count these rows.
fn visual_rows(input: &[String], text_w: usize) -> Vec<Row<'_>> {
    let mut rows: Vec<Row<'_>> = Vec::new();
    for (line, text) in input.iter().enumerate() {
        let mut offset = 0;
        for (start, chunk) in wrap_line(text, text_w) {
            rows.push(Row {
                line,
                offset,
                start,
                text: chunk,
            });
            offset += chunk.chars().count();
        }
    }
    if rows.is_empty() {
        vec![Row {
            line: 0,
            offset: 0,
            start: 0,
            text: "",
        }]
    } else {
        rows
    }
}

/// The visual (row, column) of the cursor, from the rows `visual_rows` made. `cursor` is (line,
/// character column) within the input. The rows of one line are contiguous, so the line's chunks
/// are the run of rows that start at its first row.
fn cursor_in_rows(rows: &[Row<'_>], cursor: (usize, usize)) -> (usize, usize) {
    let (line, col) = cursor;
    let first = rows
        .iter()
        .position(|row| row.line == line)
        .unwrap_or(rows.len());
    let chunks: Vec<(usize, &str)> = rows[first..]
        .iter()
        .take_while(|row| row.line == line)
        .map(|row| (row.start, row.text))
        .collect();
    let (row, x) = locate(&chunks, col);
    (first + row, x)
}

/// The chunk holding character `col` and its column width. A cursor sitting exactly on a chunk
/// boundary belongs to the next chunk, the way a character typed there would wrap.
fn locate(chunks: &[(usize, &str)], col: usize) -> (usize, usize) {
    let mut row = 0;
    let mut at = 0;
    for (_, chunk) in chunks.iter().take(chunks.len().saturating_sub(1)) {
        let width = chunk.chars().count();
        if col < at + width {
            break;
        }
        at += width;
        row += 1;
    }
    let (_, chunk) = chunks.get(row).copied().unwrap_or((col, ""));
    let end = chunk
        .char_indices()
        .nth(col.saturating_sub(at))
        .map_or(chunk.len(), |(i, _)| i);
    (row, visible_width(&chunk[..end]))
}

/// The characters of `row` the Visual selection covers, as `(start, end)` character offsets into
/// the row, `end` exclusive. `None` when the selection misses the row.
fn selection_span(row: &Row<'_>, from: VimPosition, to: VimPosition) -> Option<(usize, usize)> {
    if row.line < from.line || row.line > to.line {
        return None;
    }
    let length = row.text.chars().count();
    let start = if row.line == from.line {
        from.col.saturating_sub(row.offset)
    } else {
        0
    };
    let end = if row.line == to.line {
        to.col.saturating_add(1).saturating_sub(row.offset)
    } else {
        length
    };
    let start = start.min(length);
    let end = end.min(length);
    (start < end).then_some((start, end))
}

/// The colour a mode gives the frame and the mode word: the theme's `inputBorderNormal` for
/// Normal and `inputBorderVisualColour` for Visual, so the two read apart.
fn mode_colour(look: &Look, mode: VimMode) -> u8 {
    match mode {
        VimMode::Insert => look.theme.input_border,
        VimMode::Normal => look.theme.input_border_normal,
        VimMode::Visual => look.theme.input_border_visual_colour,
    }
}

/// The frame's bottom edge. The newline hint sits right-aligned in it when the frame is wide enough
/// to hold the hint with its two spaces and both corners; a narrower frame draws the bare edge.
fn bottom_rule(
    look: &Look,
    width: usize,
    border: Style,
    newline_key: &str,
    confirm_key: &str,
    cancel_key: &str,
) -> Line<'static> {
    let editing = look.input_edit_key.is_some();
    let hint = if editing {
        let keys = [("confirm", confirm_key), ("cancel", cancel_key)];
        match crate::approval_row::drop_unbound(&look.theme.input_edit_bottom, &keys) {
            std::borrow::Cow::Borrowed(template) => fill(template, &keys),
            // With the part before it left out, a part must not open on its joining word.
            std::borrow::Cow::Owned(left) => {
                let bare = left
                    .strip_prefix("or ")
                    .or_else(|| left.strip_prefix("and "));
                fill(bare.unwrap_or(&left), &keys)
            }
        }
    } else {
        let keys = [("newline", newline_key)];
        fill(&crate::approval_row::drop_unbound(&look.theme.input_newline_hint, &keys), &keys)
    };
    let hint_w = visible_width(&hint);
    // A caller with no keymap (the startup and bench screens) passes an empty key and gets no hint.
    if (!editing && newline_key.is_empty()) || hint.is_empty() || width < hint_w + 4 {
        return Line::styled(format!("╰{}╯", "─".repeat(width.saturating_sub(2))), border);
    }
    let fill = width - hint_w - 4;
    Line::from(vec![
        Span::styled(format!("╰{}", "─".repeat(fill)), border),
        Span::styled(format!(" {hint} "), border),
        Span::styled("╯", border),
    ])
}

/// The cue a `!` shell draft carries in its title, so it reads apart from a chat prompt.
const SHELL_CUE: &str = " · shell";

/// The listed border segments that have a text to draw, with their styled spans and widths.
fn border_pieces(
    look: &Look,
    data: &FooterData,
    segments: &[Segment],
) -> Vec<(Vec<Span<'static>>, usize)> {
    // The input border is the classic box under every design: its segments use the classic footer formats.
    let classic;
    let look = if look.redesign {
        classic = Look {
            redesign: false,
            ..look.clone()
        };
        &classic
    } else {
        look
    };
    segments
        .iter()
        .copied()
        .filter_map(|segment| {
            let pieces = segment_text(segment, data, look)?;
            if pieces.iter().all(|(text, _)| text.is_empty()) {
                return None;
            }
            let width = pieces.iter().map(|(text, _)| visible_width(text)).sum();
            let spans = pieces
                .into_iter()
                .map(|piece| span(segment, piece, look))
                .collect();
            Some((spans, width))
        })
        .collect()
}

/// The visible width of `pieces` joined with ` · `.
fn joined_width(pieces: &[(Vec<Span<'static>>, usize)]) -> usize {
    if pieces.is_empty() {
        return 0;
    }
    pieces.iter().map(|(_, width)| width).sum::<usize>() + (pieces.len() - 1) * 3
}

/// `pieces` joined with ` · ` into spans.
fn joined_spans(pieces: &[(Vec<Span<'static>>, usize)], style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, (piece, _)) in pieces.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", style));
        }
        spans.extend(piece.iter().cloned());
    }
    spans
}

/// The frame's top edge. A frame too narrow for every part gives them up in this order: right pieces
/// from the end, left pieces from the end, the shell cue, the vim mode word, and last the tail of the
/// edit title. Each part is kept when it fits beside the parts that outrank it, so room freed by a
/// part that does not fit goes to the ones below it. With room for only one of the two cues, frames
/// give up the shell cue and keep the mode word, unless the mode word alone does not fit.
fn top_rule(
    look: &Look,
    data: &FooterData,
    width: usize,
    border: Style,
    vim: Option<&VimView>,
    shell: bool,
) -> Line<'static> {
    let label = vim.map(VimView::label);
    let edit_title = look
        .input_edit_key
        .as_ref()
        .map(|key| fill(&look.theme.input_edit_title, &[("key", key.as_str())]));
    let left_pieces = if edit_title.is_none() {
        border_pieces(look, data, &look.input_border_left)
    } else {
        Vec::new()
    };
    let right_pieces = border_pieces(look, data, &look.input_border_right);
    let tail_width = |right: usize| if right > 0 { right + 3 } else { 2 };
    let fits =
        |left: usize, right: usize, cues: usize| 2 + left + cues + tail_width(right) <= width;
    // Parts are placed from the highest rank down, each only if it fits with those already placed.
    let title_width = edit_title.as_deref().map_or(0, visible_width);
    let mut mode_width = label.as_ref().map_or(0, |label| visible_width(label) + 3);
    if !fits(title_width, 0, mode_width) {
        mode_width = 0;
    }
    let mut shell_width = if shell { visible_width(SHELL_CUE) } else { 0 };
    if !fits(title_width, 0, mode_width + shell_width) {
        shell_width = 0;
    }
    // An edit title leaves no left pieces, so `left_width` is then the title's.
    let mut left_shown = left_pieces.len();
    while left_shown > 0
        && !fits(
            joined_width(&left_pieces[..left_shown]),
            0,
            shell_width + mode_width,
        )
    {
        left_shown -= 1;
    }
    let mut left_width = title_width + joined_width(&left_pieces[..left_shown]);
    let mut right_shown = right_pieces.len();
    while right_shown > 0
        && !fits(
            left_width,
            joined_width(&right_pieces[..right_shown]),
            shell_width + mode_width,
        )
    {
        right_shown -= 1;
    }
    let right_width = joined_width(&right_pieces[..right_shown]);
    let edit_title = edit_title.map(|title| {
        let room = width.saturating_sub(4 + shell_width + mode_width);
        let title = truncate_plain(&title, room, "…");
        left_width = visible_width(&title);
        title
    });
    let content_width = left_width + shell_width + mode_width;
    let mut spans = vec![Span::styled(
        if content_width > 0 { "╭ " } else { "╭" },
        border,
    )];
    if let Some(title) = edit_title {
        let mut title_style = Style::default().fg(Color::Indexed(look.theme.input_title_colour));
        if look.theme.input_title_bold {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }
        spans.push(Span::styled(title, title_style));
    } else {
        spans.extend(joined_spans(&left_pieces[..left_shown], border));
    }
    if shell_width > 0 {
        spans.push(Span::styled(
            SHELL_CUE,
            Style::default().fg(Color::Indexed(look.theme.input_keyword)),
        ));
    }
    if mode_width > 0
        && let (Some(label), Some(view)) = (label, vim)
    {
        let colour = match view.mode {
            VimMode::Insert => look.theme.input_title_colour,
            VimMode::Normal | VimMode::Visual => mode_colour(look, view.mode),
        };
        spans.push(Span::styled(
            format!(" · {label}"),
            Style::default()
                .fg(Color::Indexed(colour))
                .add_modifier(look.vim_mode_style),
        ));
    }
    let lead = if content_width > 0 {
        2 + content_width
    } else {
        1
    };
    let tail = if right_width > 0 { right_width + 3 } else { 1 };
    let gap = width.saturating_sub(lead + tail);
    // A space parts the left pieces from the rule, where there are some and a column for it.
    let space = content_width > 0 && gap > 0;
    if space {
        spans.push(Span::styled(" ", border));
    }
    spans.push(Span::styled("─".repeat(gap - usize::from(space)), border));
    if right_width > 0 {
        spans.push(Span::styled(" ", border));
        spans.extend(joined_spans(&right_pieces[..right_shown], border));
        spans.push(Span::styled(" ╮", border));
    } else {
        spans.push(Span::styled("╮", border));
    }
    Line::from(spans)
}

/// The row's grapheme clusters split into runs by the keyword marks and the Visual selection. A
/// selected run takes the selection style, a keyword run the keyword style, and the rest the plain
/// text style. Marks are byte ranges into the logical line. A cluster that the selection or a mark
/// touches takes its style whole, since two spans would draw a joined emoji as separate glyphs.
fn body_segments(
    row: &Row<'_>,
    marks: &[(usize, usize)],
    mark: Style,
    span: Option<(usize, usize)>,
    selection: Style,
) -> Vec<Span<'static>> {
    let mut runs: Vec<(Option<Style>, String)> = Vec::new();
    // The span is row-relative (see selection_span), so the column is too.
    let mut column = 0;
    for (index, cluster) in row.text.grapheme_indices(true) {
        let at = row.start + index;
        let next = column + cluster.chars().count();
        let chosen = if span.is_some_and(|(from, to)| from.max(column) < to.min(next)) {
            Some(selection)
        } else if marks
            .iter()
            .any(|&(from, to)| from.max(at) < to.min(at + cluster.len()))
        {
            Some(mark)
        } else {
            None
        };
        column = next;
        match runs.last_mut() {
            Some((style, text)) if *style == chosen => text.push_str(cluster),
            _ => runs.push((chosen, cluster.to_owned())),
        }
    }
    runs.into_iter()
        .map(|(style, text)| match style {
            Some(style) => Span::styled(text, style),
            None => Span::raw(text),
        })
        .collect()
}

/// One body row: the frame, the prompt, the row's text in `segments`, then padding to the width.
fn body_row(
    prefix: &str,
    prompt_style: Style,
    segments: Vec<Span<'static>>,
    pad: usize,
    border: Style,
) -> Line<'static> {
    let mut spans = vec![
        Span::styled("│", border),
        Span::styled(prefix.to_owned(), prompt_style),
    ];
    spans.extend(segments);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled("│", border));
    Line::from(spans)
}
