//! The reading pane under the Inbox tab's list: title, meta, body and the thread, which scroll, and the
//! settled line or the options pinned under them, as the mockup's `mailReading` and `mailDrawOptions` draw
//! them. Options that overflow the pane scroll in a window under the title rows. The reply box is `reply`'s.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    DIM_TEXT, DRAWN, Drawn, FG, FullBody, HOT, INPUT, InboxPane, InboxRow, OK, TITLE, lock, paint, reply,
    terminal_size, ticks_of,
};
use crate::ui::kit;

/// The reading pane of `row` in `rect`, clipped to `area`. The rows go first to the typed reply line at the
/// bottom, then to the options from the top, then to the reading view's footer (where two rows or more are left),
/// then to the body, then to the pinned sender and time header. The body, with the lane's reply box under it (not
/// on the redesign's Work page), scrolls in what is left, and the options follow it directly.
/// An option wider than the pane wraps, so the rules here count rows, and `DRAWN` records only the options whose
/// rows are all painted. Returns the last scroll offset and the page step: the body rows.
/// The pinned header and the footer draw only when `reading`: the two-pane pane cannot scroll. The footer counts
/// the body lines and options the scroll keys reach above and below (`↑A ↓B lines`, `↑C ↓D options`), then names the keys.
/// When the body does not fit the reading view, its blank line goes and its meta line moves to its end, so the
/// text opens under the title.
/// Options that do not all fit under the pane's height less the reply line get no header. The body scrolls
/// through the title rows (in the reading view two from 4 rows and one at 3; in the two-pane pane one from
/// 3 rows), the options follow, and the footer ends them (`…N more options` in the two-pane pane). Scrolling
/// past the body moves the option window, only when `reading`, and the page step is then one row. Where the
/// footer takes the only row, no option draws and it names how many there are.
/// `full` is the opened item's whole body: it takes the excerpt's place once loaded. The two-pane pane makes no
/// load, so under an excerpt that is cut it pins `enter: read all` where Enter opens the reading view.
pub(super) fn paint_reading(
    frame: &mut Frame<'_>,
    area: Rect,
    rect: Rect,
    row: &InboxRow,
    scroll: usize,
    reading: bool,
    full: Option<&FullBody>,
) -> (usize, u16) {
    let rect = rect.intersection(area);
    let width = usize::from(rect.width);
    let redesign = crate::ui::strip::is_redesign();
    let markdown = row.pane.markdown && crate::has_reply_renderer();
    let (mut body, subject_rows) = if markdown {
        (crate::render_reply(&row.pane.body, rect.width), 0)
    } else {
        let (text, note) = match full {
            Some(FullBody::Loaded(text)) => (text.as_str(), None),
            Some(FullBody::Loading) => (row.pane.body.as_str(), Some("loading the rest…")),
            Some(FullBody::Failed) => (row.pane.body.as_str(), Some("the full text could not be loaded")),
            None => (row.pane.body.as_str(), None),
        };
        pane_lines(&row.pane, row.urgent, width, reading, text, note)
    };
    let text_end = body.len();
    // The Work page does not host the lane view, which owns the composer this box stands for.
    if let (true, Some(lane)) = (row.reply && !redesign, row.lane.as_deref()) {
        body.push(Line::default());
        body.extend(reply::box_lines(lane, "", width));
    }
    let ticked = row.multi.then(|| ticks_of(row.item.as_deref().unwrap_or_default()));
    let (foot, option_ends) = foot_lines(&row.pane, row.free_text, width, ticked.as_deref());
    let typed = reply::typed_for(row).filter(|_| rect.height > 0);

    let mut left = rect.height - u16::from(typed.is_some());
    let option_ends = if width == 0 { &[][..] } else { &option_ends[..] };
    let option_rows = option_ends.last().copied().unwrap_or(0);
    let overflow = option_rows > usize::from(left);
    let more = overflow && left > 0;
    let title = match left {
        _ if !overflow => 0,
        4.. if reading => 2,
        3.. => 1,
        _ => 0,
    };
    // The option rows painted: all of them, or what the count and title rows leave.
    let window = if overflow { usize::from(left - u16::from(more) - title) } else { option_rows };
    let foot_rows = u16::try_from(foot.len()).unwrap_or(u16::MAX).min(left);
    left = if overflow { title } else { left - foot_rows };
    // One row left goes to text, not to the footer.
    let hint = !overflow && reading && left >= 2;
    left -= u16::from(hint);
    let read_all = !overflow && !reading && left > 0 && row.item.is_some() && row.pane.body.ends_with('…');
    left -= u16::from(read_all);
    // The header goes only where the body still keeps two rows.
    let header = !overflow && reading && width > 0 && usize::from(left) > body.len().min(2);
    left -= u16::from(header);
    // A short view would show only the title and meta, so the blank line under them gives way to body text, and
    // the reading view moves the meta line to the end of the body.
    if !markdown && body.len() > usize::from(left) {
        // The meta line and the blank line under it sit below the title's rows.
        body.remove(subject_rows + 1);
        if reading {
            let meta = body.remove(subject_rows);
            body.insert(text_end - 2, meta);
        }
    }
    let body_rows = u16::try_from(body.len()).unwrap_or(u16::MAX).min(left);
    let body_max = if overflow && body_rows == 0 { 0 } else { body.len() - usize::from(body_rows) };
    let max_scroll = match (overflow, reading) {
        (false, _) => body_max,
        (true, true) if window > 0 => body_max + (option_rows - window),
        (true, true) => body_max,
        (true, false) => 0,
    };

    let first = scroll.min(max_scroll);
    let body_first = first.min(body_max);
    let opt_first = (first - body_first).min(option_rows - window);
    // The options that start above the window, and those that end inside or above it.
    let starts_above = (0..option_ends.len())
        .take_while(|&index| index.checked_sub(1).map_or(0, |before| option_ends[before]) < opt_first)
        .count();
    let ends_shown = option_ends.iter().take_while(|&&end| end <= opt_first + window).count();
    let options = starts_above..ends_shown.max(starts_above);
    let not_drawn = option_ends.len() - options.len();
    *lock(&DRAWN) = row.item.clone().map(|item| Drawn { item, options, terminal: terminal_size() });

    let footer = (reading && (hint || more)).then(|| {
        let lines_below = body_max - body_first;
        // With no option row there is nothing to scroll to, so the footer gives the total alone.
        let (mut options_above, mut options_below) =
            if window == 0 { (0, 0) } else { (starts_above, option_ends.len() - ends_shown) };
        // An option cut at both ends is in both counts: it stays on the side that hides more of it, above on a tie.
        if window > 0 && starts_above > ends_shown {
            let top = ends_shown.checked_sub(1).map_or(0, |before| option_ends[before]);
            if opt_first - top >= option_ends[ends_shown] - (opt_first + window) {
                options_below -= 1;
            } else {
                options_above -= 1;
            }
        }
        let keys = match (overflow, max_scroll > 0, typed.is_some()) {
            (false, _, _) => "esc back · j/k scroll",
            (true, false, _) => "esc back",
            (true, true, false) => "j/k scroll",
            (true, true, true) => "alt+j/k scroll",
        };
        // The counts lead, so a narrow view clips the keys, not the counts.
        let mut parts: Vec<String> = [
            hidden_mark(body_first, lines_below, "line"),
            hidden_mark(options_above, options_below, "option"),
            (overflow && window == 0).then(|| {
                let plural = if option_ends.len() == 1 { "" } else { "s" };
                format!("{} option{plural}", option_ends.len())
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        parts.push(keys.to_owned());
        parts.join(" · ")
    });
    let mut lines = Vec::with_capacity(usize::from(rect.height));
    if header {
        let sender_width = width.min(12);
        let rest = width - sender_width;
        let time_width = kit::cell_width(&row.time).min(rest.saturating_sub(1));
        lines.push(Line::from(vec![
            Span::styled(kit::clip(&row.sender, sender_width), Style::default().fg(kit::DIM)),
            Span::raw(kit::clip(" ", rest.min(1))),
            Span::styled(kit::clip(&row.time, time_width), super::time::time_style(row)),
        ]));
    }
    lines.extend(body.into_iter().skip(body_first).take(usize::from(body_rows)));
    if read_all {
        lines.push(Line::from(Span::styled(kit::clip("enter: read all", width), Style::default().fg(DIM_TEXT))));
    }
    lines.extend(foot.into_iter().skip(opt_first).take(if overflow { window } else { usize::from(foot_rows) }));
    let count = (more && !reading).then(|| {
        let plural = if not_drawn == 1 { "" } else { "s" };
        format!("…{not_drawn} more option{plural}")
    });
    if let Some(text) = footer.or(count) {
        lines.push(Line::from(Span::styled(kit::clip(&text, width), Style::default().fg(DIM_TEXT))));
    }
    paint(frame, area, rect, lines);
    if let Some(text) = typed {
        let last = Rect { y: rect.bottom().saturating_sub(1), height: 1, ..rect };
        paint(frame, area, last, vec![reply::reply_line(&text, width)]);
    }
    // Overflowing options page one row at a time, so none is paged over unseen.
    let page = if overflow { 1 } else { body_rows };
    (max_scroll, page)
}

/// The footer's count of `unit` (singular) hidden above and below, without the side that hides none.
fn hidden_mark(above: usize, below: usize, unit: &str) -> Option<String> {
    let plural = if above + below == 1 { "" } else { "s" };
    match (above, below) {
        (0, 0) => None,
        (above, 0) => Some(format!("↑{above} {unit}{plural}")),
        (0, below) => Some(format!("↓{below} {unit}{plural}")),
        (above, below) => Some(format!("↑{above} ↓{below} {unit}{plural}")),
    }
}

/// The scrollable part of the pane: title, meta, a blank line, the wrapped `body`, a dim `note` about it and the
/// thread. The reading view wraps the title whole, as it wraps the body; the two-pane pane clips it to one row. Returns
/// the lines and the title's rows.
fn pane_lines(
    pane: &InboxPane,
    urgent: bool,
    width: usize,
    reading: bool,
    body: &str,
    note: Option<&str>,
) -> (Vec<Line<'static>>, usize) {
    let title_color = if urgent { HOT } else { TITLE };
    // The reading view wraps the title as a plain line: `wrap_body` would clip one that starts with `|`.
    let title: Vec<String> = if reading {
        let words = pane.subject.split_whitespace().collect::<Vec<_>>().join(" ");
        kit::wrap(Line::from(words), width, width, 0)
            .into_iter()
            .map(|row| row.spans.into_iter().map(|span| span.content).collect::<String>())
            .collect()
    } else {
        vec![kit::clip(&pane.subject, width)]
    };
    let subject_rows = title.len();
    let mut lines: Vec<Line<'static>> = title
        .into_iter()
        .map(|row| Line::from(Span::styled(row, Style::default().fg(title_color).add_modifier(Modifier::BOLD))))
        .collect();
    lines.push(Line::from(Span::styled(kit::clip(&pane.meta, width), Style::default().fg(DIM_TEXT))));
    lines.push(Line::default());
    let text = |text: String| Line::from(Span::styled(text, Style::default().fg(FG)));
    lines.extend(wrap_body(body, width).into_iter().map(text));
    if let Some(note) = note {
        lines.push(Line::from(Span::styled(kit::clip(note, width), Style::default().fg(DIM_TEXT))));
    }
    if let Some(picture) = &pane.picture {
        let label = format!("picture: {picture}");
        lines.extend(wrap_body(&label, width).into_iter().map(|line| {
            Line::from(Span::styled(line, Style::default().fg(DIM_TEXT)))
        }));
    }
    lines.extend(pane.thread.iter().flat_map(|part| wrap_body(part, width)).map(text));
    (lines, subject_rows)
}

/// The pinned part of the pane: the settled line, or each option's rows, or the free-text hint. With the lines
/// comes the row after each option's last one, in option order; it is empty without options. `ticked` is the
/// multi-select question's ticked options, which mark each option ☑ or ☐; None for a single-choice question.
fn foot_lines(
    pane: &InboxPane,
    free_text: bool,
    width: usize,
    ticked: Option<&[usize]>,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut lines = Vec::new();
    let mut option_ends = Vec::new();
    if let Some(settled) = &pane.settled {
        lines.push(Line::from(Span::styled(settled.clone(), Style::default().fg(OK))));
    } else if !pane.options.is_empty() {
        for (index, option) in pane.options.iter().enumerate() {
            let mark = match ticked {
                Some(ticked) if ticked.contains(&index) => "☑ ",
                Some(_) => "☐ ",
                None => "",
            };
            let number = format!(" {} {mark}", index + 1);
            let indent = kit::cell_width(&number);
            let mut spans = vec![Span::styled(
                number + &option.label,
                Style::default().fg(INPUT).add_modifier(Modifier::BOLD),
            )];
            if pane.default == Some(index) {
                spans.push(Span::styled("   default", Style::default().fg(OK)));
            } else if let Some(note) = &option.note {
                spans.push(Span::styled(format!("   {note}"), Style::default().fg(DIM_TEXT)));
            }
            lines.extend(kit::wrap(Line::from(spans), width, width, indent));
            option_ends.push(lines.len());
        }
    } else if free_text {
        lines.push(Line::from(Span::styled(kit::clip("free text · r to reply", width), Style::default().fg(DIM_TEXT))));
    }
    (lines, option_ends)
}

/// Word wrap to `width` cells that keeps the source's line breaks. A blank line stays blank, a
/// list item's continuation lines hang by its marker width, and a table row stays one clipped row. A
/// word wider than the line is split, so none of it is cut.
fn wrap_body(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for source in text.split('\n') {
        let trimmed = source.trim_start();
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        if trimmed.starts_with('|') {
            lines.push(kit::clip(source, width));
            continue;
        }
        let words = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        let rows = kit::wrap(Line::from(words), width, width, list_marker_width(trimmed));
        lines.extend(rows.into_iter().map(|row| row.spans.into_iter().map(|span| span.content).collect::<String>()));
    }
    lines
}

/// Width in spaces of a list marker at the start of a trimmed line (`- `, `* ` or `N. `), or 0.
fn list_marker_width(trimmed: &str) -> usize {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
        return 2;
    }
    let digits = trimmed.bytes().take_while(|byte| byte.is_ascii_digit()).count();
    if digits > 0 && trimmed[digits..].starts_with(". ") {
        return digits + 2;
    }
    0
}
