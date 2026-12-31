//! The redesign fold row: a tool call or an edit drawn as one line, with its status glyph, kind,
//! argument cut with an ellipsis to fit, tail facts and fold marker.

use std::borrow::Cow;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::look::Look;
use super::media::image_facts;
use super::model::{CardBody, ToolCard, ToolStatus};
use super::selection::{Join, Row};
use super::tool_card::{
    body_rows, folded_body, live_note, more_hint, one_line, piece_spans, wrap_row, Piece,
};
use frank_tui::{truncate_plain, visible_width};

/// The separator between the facts of a tail, and between the kind, the argument and the tail.
const TAIL_SEP: &str = " · ";

fn fg(colour: u8) -> Style {
    Style::default().fg(Color::Indexed(colour))
}

/// One line: the status glyph, the kind, a middle dot, the argument, the tail facts, and the fold
/// marker when it is `Some`. The kind and the argument are cut with an ellipsis to fit the width.
/// A tail token that starts with `+` takes `diffAdd` and one that starts with `-` takes
/// `diffRemove`; every other token takes `toolMore`. The row draws within `width` columns.
pub(super) fn fold_row(
    look: &Look,
    glyph: char,
    glyph_colour: u8,
    kind: &str,
    arg: &str,
    tail: &str,
    marker: Option<char>,
    width: usize,
) -> Row {
    fold_row_hinted(look, glyph, glyph_colour, kind, arg, tail, "", "", marker, width)
}

/// `fold_row` with a fold hint, such as `… 12 more lines · ctrl+x`, and its `short` form, such as
/// `… 12 · ctrl+x`. The hint is kept whole: the kind gives way only after the short form, and the
/// tail facts and the argument take what is left.
fn fold_row_hinted(
    look: &Look,
    glyph: char,
    glyph_colour: u8,
    kind: &str,
    arg: &str,
    tail: &str,
    hint: &str,
    short: &str,
    marker: Option<char>,
    width: usize,
) -> Row {
    let dot = TAIL_SEP;
    let dot_w = visible_width(dot);
    let glyph_span = Span::styled(glyph.to_string(), fg(glyph_colour));
    let glyph_w = super::transcript::painted_width(&glyph_span.content);
    let marker_w = if marker.is_some() { 2 } else { 0 };
    // The glyph, its space and the marker are reserved first. The hint and the kind share what is
    // left, then the tail fits into what the kind leaves, and the argument takes what the tail leaves.
    let room = width.saturating_sub(glyph_w + 1 + marker_w);
    let (kind, hint) =
        fit_hint_kind(kind, hint.trim(), short.trim(), room, &look.theme.ellipsis);
    let avail = room.saturating_sub(visible_width(&kind));
    let tail = fit_tail(tail.trim(), &hint, avail.saturating_sub(dot_w), &look.theme.ellipsis);
    let tail_w = if tail.is_empty() {
        0
    } else {
        dot_w + visible_width(&tail)
    };
    let arg_w = if arg.is_empty() { 0 } else { dot_w };
    let arg = truncate_plain(
        arg,
        avail.saturating_sub(tail_w + arg_w),
        &look.theme.ellipsis,
    );

    // The redesign's 2-column margin starts the row, so its text begins at that column.
    let margin = if look.redesign {
        super::transcript::gutter(look)
    } else {
        String::new()
    };
    let start = visible_width(&margin);
    let mut spans = Vec::new();
    if !margin.is_empty() {
        spans.push(Span::raw(margin));
    }
    spans.push(glyph_span);
    spans.push(Span::styled(format!(" {kind}"), fg(look.theme.tool_kind)));
    if !arg.is_empty() {
        spans.push(Span::styled(dot, fg(look.theme.rule_colour)));
        spans.push(Span::styled(arg, fg(look.theme.tool_arg)));
    }
    if !tail.is_empty() {
        spans.push(Span::styled(dot, fg(look.theme.rule_colour)));
        let mut first = true;
        for part in tail.split(' ') {
            if part.is_empty() {
                continue;
            }
            if !first {
                spans.push(Span::styled(" ".to_owned(), fg(look.theme.tool_more)));
            }
            first = false;
            let colour = if part.starts_with('+') {
                look.theme.diff_add
            } else if part.starts_with('-') {
                look.theme.diff_remove
            } else {
                look.theme.tool_more
            };
            spans.push(Span::styled(part.to_owned(), fg(colour)));
        }
    }
    if let Some(marker) = marker {
        spans.push(Span::styled(format!(" {marker}"), fg(look.theme.tool_more)));
    }
    let line = Line::from(spans);
    Row::text(line, start, Join::Line)
}

/// The tail facts that fit in `budget` columns. Facts are the parts of the tail split on the fact
/// separator, so a cut keeps whole facts and never leaves a separator with nothing after it. A tail
/// that fits is returned as it is. Otherwise the whole facts that fit are kept from the front, as a
/// prefix of `tail` so its spaces and colours stay as they were; when not even the first fact fits,
/// it is cut by display width with `ellipsis`, so a wide character is never split.
fn fit_facts<'a>(tail: &'a str, budget: usize, ellipsis: &str) -> Cow<'a, str> {
    if visible_width(tail) <= budget {
        return Cow::Borrowed(tail);
    }
    let sep_w = visible_width(TAIL_SEP);
    let mut kept_end = None;
    let mut width = 0;
    let mut start = 0;
    for fact in tail.split(TAIL_SEP) {
        let end = start + fact.len();
        let sep = if kept_end.is_some() { sep_w } else { 0 };
        let next = width + sep + visible_width(fact);
        if next > budget {
            break;
        }
        width = next;
        kept_end = Some(end);
        start = end + TAIL_SEP.len();
    }
    match kept_end {
        Some(end) => Cow::Borrowed(&tail[..end]),
        None => {
            let first = tail.split(TAIL_SEP).next().unwrap_or("");
            Cow::Owned(truncate_plain(first, budget, ellipsis))
        }
    }
}

/// The hint and the kind that fit `room` columns. The whole hint stays with the whole kind when both
/// fit. Otherwise the short form takes the hint's place, and only when the short form does not fit
/// beside the whole kind is the kind cut. A hint that is empty leaves the kind as it always was.
fn fit_hint_kind(
    kind: &str,
    hint: &str,
    short: &str,
    room: usize,
    ellipsis: &str,
) -> (String, String) {
    if hint.is_empty() {
        return (truncate_plain(kind, room, ellipsis), String::new());
    }
    let kind_w = visible_width(kind);
    let sep_w = visible_width(TAIL_SEP);
    for chosen in [hint, short] {
        if kind_w + sep_w + visible_width(chosen) <= room {
            return (kind.to_owned(), chosen.to_owned());
        }
    }
    let short_w = visible_width(short);
    if room >= sep_w + short_w {
        let kind = truncate_plain(kind, room - sep_w - short_w, ellipsis);
        (kind, short.to_owned())
    } else {
        // Not even the short form fits beside a kind: the kind goes and the hint is cut to the room.
        let hint = truncate_plain(short, room.saturating_sub(sep_w), ellipsis);
        (String::new(), hint)
    }
}

/// The short fold hint, `… 12 · ctrl+x`: the count and the same key as `more_hint`, without the
/// word `lines`. It keeps the open key whole when the full hint does not fit beside the kind.
fn short_hint(look: &Look, hidden: usize) -> String {
    let key = &look.expand_key_label;
    if key.is_empty() {
        format!("… {hidden}")
    } else {
        format!("… {hidden}{TAIL_SEP}{key}")
    }
}

/// The tail that fits in `budget` columns beside the fold `hint`, which the caller has already fitted
/// whole. The hint goes after the facts that fit beside it, so a long note never pushes the count and
/// the key out of the row.
fn fit_tail<'a>(tail: &'a str, hint: &str, budget: usize, ellipsis: &str) -> Cow<'a, str> {
    if hint.is_empty() {
        return fit_facts(tail, budget, ellipsis);
    }
    let note_budget = budget.saturating_sub(visible_width(hint) + visible_width(TAIL_SEP));
    let note: Cow<'a, str> = if note_budget == 0 {
        Cow::Borrowed("")
    } else {
        fit_facts(tail, note_budget, ellipsis)
    };
    if note.is_empty() {
        Cow::Owned(hint.to_owned())
    } else {
        Cow::Owned(format!("{note}{TAIL_SEP}{hint}"))
    }
}

/// The redesign's one-line fold row for an ordinary tool or edit card, plus its body rows when the
/// card is expanded, a diff card's folded diff body, or a failed card's first error row while it is
/// folded. `None` for a card whose structured body stays, and for classic. `inner` is the text room
/// of a framed body row; the fold row and a flat body row draw no `│ ` rule, so they have its two
/// columns more.
pub(super) fn redesign_rows(
    card: &ToolCard,
    look: &Look,
    inner: usize,
    expanded: bool,
) -> Option<Vec<Piece>> {
    if matches!(
        card.body,
        CardBody::Lanes(_)
            | CardBody::Note(_)
            | CardBody::Rules(_)
            | CardBody::Decisions(_)
            | CardBody::Todo(_)
            | CardBody::TodoReminder(_)
    ) {
        return None;
    }
    let (glyph, glyph_colour) = match card.status {
        ToolStatus::Pending => (&look.theme.pending_glyph, look.theme.tool_pending),
        ToolStatus::Ok => (&look.theme.ok_glyph, look.theme.tool_ok),
        ToolStatus::Failed => (&look.theme.fail_glyph, look.theme.tool_fail),
        ToolStatus::Cancelled if card.name == "background-job" => {
            (&look.theme.cancelled_glyph, look.theme.interrupted_colour)
        }
        ToolStatus::Cancelled => (&look.theme.cancelled_glyph, look.theme.tool_cancelled),
    };
    // `body_lines` passes `usize::MAX`, so the sum saturates.
    let flat_room = inner.saturating_add(2);
    // The body rows come first: the marker opens whenever any of them is drawn. An expanded card
    // draws its whole body, through the same helper as the classic path.
    let body: Vec<Piece> = if expanded || matches!(card.body, CardBody::Diff(_)) {
        folded_body(card, look, flat_room, expanded, None)
            .into_iter()
            .map(|piece| flat_piece(piece, look))
            .collect()
    } else if card.status == ToolStatus::Failed {
        body_rows(card, look, inner, false)
            .into_iter()
            .next()
            .and_then(|mut row| {
                // One row only, so a longer error ends with the ellipsis. A failed card's rows
                // carry no lead, so the whole of `inner` is the text's.
                row.text = truncate_plain(row.text.trim_end(), inner, &look.theme.ellipsis);
                wrap_row(row, inner).into_iter().next()
            })
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let marker = if expanded || !body.is_empty() {
        &look.theme.fold_open
    } else {
        &look.theme.thinking_toggle
    };
    let glyph = glyph.chars().next().unwrap_or(' ');
    let marker = marker.chars().next().unwrap_or(' ');
    let arg = one_line(&card.args);
    let (tail, marker) = match &card.body {
        CardBody::Image(image) => (image_facts(image), None),
        _ => (one_line(&live_note(card, look)), Some(marker)),
    };
    // A folded card that draws no body row says how many lines it hides and how to open them.
    let hidden = if body.is_empty() && !expanded && !matches!(card.body, CardBody::Image(_)) {
        body_rows(card, look, flat_room, true).len()
    } else {
        0
    };
    let (hint, short) = if hidden == 0 {
        (String::new(), String::new())
    } else {
        (more_hint(look, hidden), short_hint(look, hidden))
    };
    let row = fold_row_hinted(
        look,
        glyph,
        glyph_colour,
        &card.name,
        &arg,
        &tail,
        &hint,
        &short,
        marker,
        flat_room,
    );
    // The redesign's margin span is drawn by the row, not part of the piece's text.
    let text: String = row
        .line
        .spans
        .iter()
        .skip(usize::from(look.redesign))
        .map(|span| span.content.to_string())
        .collect();
    let mut pieces = vec![Piece {
        lead: String::new(),
        lead_colour: glyph_colour,
        text,
        colour: glyph_colour,
        bg: None,
        needle: None,
        gutter: 0,
        join: Join::Line,
        indent: 0,
        context: false,
        target: None,
        row: Some(row),
    }];
    pieces.extend(body);
    Some(pieces)
}

/// A redesign body piece drawn with no frame side, so no `│` rule: the gutter its header starts
/// after, then its lead and its text. The row selects from its hanging indent to the end of the text,
/// so a copy leaves the gutter out.
fn flat_piece(piece: Piece, look: &Look) -> Piece {
    let mut text_style = fg(piece.colour);
    if let Some(index) = piece.bg {
        text_style = text_style.bg(Color::Indexed(index));
    }
    let margin = super::transcript::gutter(look);
    let start = visible_width(&margin);
    let mut spans = vec![Span::raw(margin)];
    if !piece.lead.is_empty() {
        spans.push(Span::styled(piece.lead.clone(), fg(piece.lead_colour)));
    }
    spans.extend(piece_spans(&piece, text_style, look.theme.select_match));
    let end = start + visible_width(&piece.lead) + visible_width(&piece.text);
    let row = Row::within(Line::from(spans), start + piece.indent, end, piece.join);
    let row = match &piece.target {
        Some(id) => row.with_target(id.clone()),
        None => row,
    };
    Piece {
        row: Some(row),
        ..piece
    }
}

/// Whether the redesign draws the card through `redesign_rows`, with no frame header and no edge.
pub(super) fn draws_one_row(card: &ToolCard, look: &Look, inner: usize, expanded: bool) -> bool {
    look.redesign && redesign_rows(card, look, inner, expanded).is_some()
}

/// The title a tool's card carries: its name with the first letter upper-cased and `_` read as a
/// space. A name of the form `server__tool` (an MCP or extension tool) reads `Tool (server)`.
pub(super) fn kind_label(name: &str) -> String {
    let (server, tool) = match name.rsplit_once("__") {
        Some((server, tool)) => (Some(server.strip_prefix("mcp__").unwrap_or(server)), tool),
        None => (None, name),
    };
    let mut chars = tool.chars();
    let label: String = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(chars)
        .map(|c| if c == '_' { ' ' } else { c })
        .collect();
    match server {
        Some(server) => format!("{label} ({server})"),
        None => label,
    }
}
