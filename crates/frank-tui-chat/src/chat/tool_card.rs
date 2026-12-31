//! Tool card painter: a bordered card per tool call. The header carries the
//! status glyph, the tool kind and its argument; the body is the card body the
//! tool produced, cut to the per-tool collapsed limit of drawn lines unless the
//! transcript is expanded.

use std::borrow::Cow;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::fold_row::{draws_one_row, kind_label, redesign_rows};
use super::footer::elapsed_text;
use super::look::Look;
use super::media;
use super::model::{
    CardBody, DecisionRow, LaneRow, LaneStatus, NoteItem, RuleCardRow, TodoRow, TodoStatus,
    ToolCard, ToolStatus,
};
use super::selection::{Join, Row, soft_joins};
use super::tool_card_status::{is_skill_read, status_look};
use super::tool_diff::diff_rows;
use super::transcript::RESULT_BODY_ROWS;
use crate::approval_row::drop_unbound;
use frank_tui::{
    normalize_terminal_output, strip_terminal_sequences, truncate_plain, visible_width,
    wrap_text_with_ansi,
};

/// Columns of space the header leaves between its title and the fill.
const HEADER_SPACER: usize = 1;
/// The cut mark for a title that does not fit.
const CUT: &str = "…";

/// The frame glyphs of one card, drawn in the card's status colour.
struct Frame<'a> {
    look: &'a Look,
    colour: u8,
    side: usize,
}

impl<'a> Frame<'a> {
    fn new(look: &'a Look, colour: u8) -> Self {
        Self {
            look,
            colour,
            side: visible_width(&look.theme.frame_vertical),
        }
    }

    /// Columns a body row spends outside its text: the side, a space, and the closing side with its space;
    /// under the redesign, the gutter its header starts after and the `│ ` rule.
    fn body_chrome(&self) -> usize {
        if self.look.redesign {
            visible_width(&super::transcript::gutter(self.look)) + 2
        } else {
            2 * self.side + 2
        }
    }

    /// `columns` of the horizontal glyph, with spaces for a remainder the glyph's width leaves.
    fn rule(&self, columns: usize) -> String {
        let glyph = &self.look.theme.frame_horizontal;
        let glyph_w = visible_width(glyph).max(1);
        format!(
            "{}{}",
            glyph.repeat(columns / glyph_w),
            " ".repeat(columns % glyph_w)
        )
    }

    fn style(&self) -> Style {
        fg(self.colour)
    }
}

/// The card's rows. The title and the body text are selectable; the frame and the bottom edge are not.
pub fn card_rows(card: &ToolCard, look: &Look, expanded: bool, width: u16) -> Vec<Row> {
    draw_card(card, look, expanded, width, None)
}

/// Classic harness turns keep the header and bottom edge, leaving two rows for a job's output.
pub(super) fn harness_card(
    card: &ToolCard,
    look: &Look,
    width: u16,
    count: &str,
) -> Vec<Row> {
    draw_card(card, look, false, width, Some(count))
}

fn draw_card(
    card: &ToolCard,
    look: &Look,
    expanded: bool,
    width: u16,
    harness_count: Option<&str>,
) -> Vec<Row> {
    let (glyph, colour) = match card.status {
        ToolStatus::Pending => (&look.theme.pending_glyph, look.theme.tool_pending),
        ToolStatus::Ok => (&look.theme.ok_glyph, look.theme.tool_ok),
        ToolStatus::Failed => (&look.theme.fail_glyph, look.theme.tool_fail),
        // A background job the user cut short is not a failure, so it takes the interrupted colour.
        ToolStatus::Cancelled if card.name == "background-job" => {
            (&look.theme.cancelled_glyph, look.theme.interrupted_colour)
        }
        ToolStatus::Cancelled => (&look.theme.cancelled_glyph, look.theme.tool_cancelled),
    };
    let (glyph, colour) = match card.body {
        CardBody::Note(_) => (&look.theme.agent_glyph, look.theme.panel_rules_card_border),
        CardBody::Rules(_) | CardBody::Decisions(_) => (glyph, look.theme.panel_rules_card_border),
        CardBody::TodoReminder(_) => (
            &look.theme.todo_reminder_glyph,
            look.theme.todo_reminder_colour,
        ),
        _ => (glyph, colour),
    };
    let frame = Frame::new(look, colour);
    let width = card_columns(card, look, width).max(frame.body_chrome());
    let inner = width - frame.body_chrome();
    let fold = look.redesign.then(|| redesign_rows(card, look, inner, expanded)).flatten();
    if let Some(pieces) = fold {
        return body(card, &frame, expanded, width, Some(pieces));
    }

    let count = harness_count.unwrap_or_default();
    let mut rows = vec![header(card, &frame, glyph, width, count)];
    if harness_count.is_some() && card.name == "background-job" {
        let mut pieces = wrapped_body(card, look, inner, false);
        if pieces.len() > RESULT_BODY_ROWS {
            let shown = RESULT_BODY_ROWS - 1;
            let hint = more_hint(look, pieces.len() - shown);
            pieces.truncate(shown);
            pieces.push(note_piece(look, truncate_plain(&hint, inner, CUT)));
        }
        rows.extend(pieces.iter().map(|piece| framed(piece, &frame, width)));
    } else {
        rows.extend(body(card, &frame, expanded, width, None));
    }
    if !look.redesign {
        let corners = visible_width(&look.theme.frame_bottom_left)
            + visible_width(&look.theme.frame_bottom_right);
        rows.push(Row::chrome(Line::from(Span::styled(
            format!(
                "{}{}{}",
                look.theme.frame_bottom_left,
                frame.rule(width.saturating_sub(corners)),
                look.theme.frame_bottom_right
            ),
            frame.style(),
        ))));
    }
    rows
}

/// One line of plain text: each escape-shaped span shown as caret text (see
/// `approval_row::show_controls`) and every run of whitespace, line breaks included, a single
/// space, so a header never draws a control byte or breaks onto a second row.
pub(super) fn one_line(text: &str) -> String {
    crate::approval_row::show_controls(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn header(card: &ToolCard, frame: &Frame, glyph: &str, width: usize, count: &str) -> Row {
    let look = frame.look;
    let redesign = look.redesign;
    let margin = if redesign {
        super::transcript::gutter(look)
    } else {
        String::new()
    };
    let left = if redesign {
        super::transcript::painted_width(&margin)
    } else {
        super::transcript::painted_width(&look.theme.frame_top_left)
            + super::transcript::painted_width(&look.theme.frame_horizontal)
            + 1
    };
    let right = if redesign {
        0
    } else {
        super::transcript::painted_width(&look.theme.frame_top_right)
    };
    let glyph_w = super::transcript::painted_width(glyph);
    let rule = if redesign {
        0
    } else {
        super::transcript::painted_width(&look.theme.frame_horizontal).max(1)
    };
    let spacer = if redesign { 0 } else { HEADER_SPACER };
    let room = width.saturating_sub(left + glyph_w + 1 + spacer + rule + right);

    let title = if look.skill_cards && is_skill_read(card) {
        "Skill".to_owned()
    } else if matches!(card.body, CardBody::Rules(_) | CardBody::Decisions(_)) {
        look.theme.panel_rules_card_title.clone()
    } else if matches!(card.body, CardBody::TodoReminder(_)) {
        look.theme.todo_reminder_title.clone()
    } else if matches!(card.body, CardBody::Note(_)) {
        card.name.clone()
    } else {
        kind_label(&card.name)
    };
    let note = one_line(&live_note(card, look));
    // The tool count is reserved ahead of the kind, argument and note, so a narrow header cuts
    // the note rather than the count, and the argument before the note. Its leading separator
    // matches `{note} · {count}` in full.
    let count_full = if count.is_empty() {
        String::new()
    } else if note.is_empty() {
        format!(" {count}")
    } else {
        format!(" · {count}")
    };
    let count_full_w = super::transcript::painted_width(&count_full);
    if !count_full.is_empty() && count_full_w > room {
        let count = super::transcript::truncate_painted(&count_full, width, CUT);
        return Row::within(
            Line::from(Span::styled(count, fg(look.theme.tool_more))),
            0,
            width,
            Join::Line,
        );
    }
    let count = count_full.clone();
    let avail = room.saturating_sub(count_full_w);
    let kind = super::transcript::truncate_painted(&title, avail, CUT);
    let after_kind = avail.saturating_sub(super::transcript::painted_width(&kind));
    let args = one_line(&card.args);
    let args_room = after_kind.saturating_sub(1);
    let args = if args.is_empty() || args_room == 0 {
        String::new()
    } else {
        format!(" {}", super::transcript::truncate_painted(&args, args_room, CUT))
    };
    let note_room = after_kind.saturating_sub(super::transcript::painted_width(&args) + 1);
    let note = if note.is_empty() || note_room == 0 {
        String::new()
    } else {
        format!(" {}", super::transcript::truncate_painted(&note, note_room, CUT))
    };
    let title_w = super::transcript::painted_width(&kind)
        + super::transcript::painted_width(&args)
        + super::transcript::painted_width(&note)
        + super::transcript::painted_width(&count);
    let fill = width.saturating_sub(left + glyph_w + 1 + title_w + spacer + right);

    let mut spans = Vec::new();
    if redesign {
        spans.push(Span::raw(margin));
    }
    if !redesign {
        spans.push(Span::styled(
            format!(
                "{}{} ",
                look.theme.frame_top_left, look.theme.frame_horizontal
            ),
            frame.style(),
        ));
    }
    spans.extend([
        Span::styled(glyph.to_owned(), fg(frame.colour)),
        Span::styled(" ", frame.style()),
        Span::styled(kind, fg(look.theme.tool_kind)),
        Span::styled(args, fg(look.theme.tool_arg)),
        Span::styled(note, fg(look.theme.tool_more)),
        Span::styled(count, fg(look.theme.tool_more)),
    ]);
    if !redesign {
        spans.push(Span::styled(
            format!(" {}{}", frame.rule(fill), look.theme.frame_top_right),
            frame.style(),
        ));
    }
    let line = Line::from(spans);
    let line_w: usize = line
        .spans
        .iter()
        .map(|span| super::transcript::painted_width(&span.content))
        .sum();
    if !count_full.is_empty() && line_w > width {
        let count = if count_full_w > width {
            super::transcript::truncate_painted(&count_full, width, CUT)
        } else {
            count_full
        };
        return Row::within(
            Line::from(Span::styled(count, fg(look.theme.tool_more))),
            0,
            width,
            Join::Line,
        );
    }
    Row::within(line, left, left + glyph_w + 1 + title_w, Join::Line)
}

/// The header's dim note: a pending call's note, such as the bytes its arguments have streamed,
/// then the seconds it has run; a settled call's note alone.
pub(super) fn live_note(card: &ToolCard, look: &Look) -> String {
    match card.started {
        Some(started) if card.status == ToolStatus::Pending => {
            let elapsed = elapsed_text(started.elapsed().as_secs(), &look.footer);
            if card.note.is_empty() {
                elapsed
            } else {
                format!("{} · {elapsed}", card.note)
            }
        }
        _ => card.note.clone(),
    }
}

/// The fold row for `hidden` lines.
pub(super) fn more_hint(look: &Look, hidden: usize) -> String {
    if look.redesign {
        let word = if hidden == 1 { "line" } else { "lines" };
        let key = &look.expand_key_label;
        let separator = if key.is_empty() { "" } else { " · " };
        return format!("… {hidden} more {word}{separator}{key}");
    }
    let template = if hidden == 1 {
        &look.theme.more_line_one
    } else {
        &look.theme.more_lines
    };
    drop_unbound(template, &[("key", &look.expand_key_label)])
        .replace("{count}", &hidden.to_string())
        .replace("{key}", &look.expand_key_label)
}

/// The `collapseHint` template under an open fold, without its key part when the expand key is
/// unbound. `None` when nothing is left, so no empty row is drawn or counted.
fn collapse_template(look: &Look) -> Option<Cow<'_, str>> {
    let key = &look.expand_key_label;
    let template = drop_unbound(&look.theme.collapse_hint, &[("key", key)]);
    (!key.is_empty() || !template.is_empty()).then_some(template)
}

/// A task row's fold hint with the expand key filled in. `None` when an unbound key leaves nothing.
pub(super) fn lane_hint(hint: &str, look: &Look) -> Option<String> {
    let key = &look.expand_key_label;
    let text = drop_unbound(hint, &[("key", key)]).replace("{key}", key);
    (!key.is_empty() || !text.is_empty()).then_some(text)
}

/// A fold hint or more row: a piece with no lead, drawn in the more colour, which a copy leaves out.
fn note_piece(look: &Look, text: String) -> Piece {
    Piece {
        lead: String::new(),
        lead_colour: look.theme.tool_more,
        text,
        needle: None,
        gutter: 0,
        colour: look.theme.tool_more,
        bg: None,
        join: Join::Skip,
        indent: 0,
        context: false,
        target: None,
        row: None,
    }
}

/// One drawn line of a body row: its text, colours, and how it joins the line above in a copy.
pub(super) struct Piece {
    /// The row's lead on the first line, drawn in `lead_colour`; empty on later lines.
    pub(super) lead: String,
    pub(super) lead_colour: u8,
    pub(super) text: String,
    pub(super) colour: u8,
    pub(super) bg: Option<u8>,
    /// The text drawn as a match wherever it occurs in the piece, past `gutter`.
    pub(super) needle: Option<String>,
    /// Bytes at the start of `text` the needle never paints: a grep match row's `  {line}: ` gutter.
    pub(super) gutter: usize,
    pub(super) join: Join,
    /// Columns at the start of the text a copy leaves out, the hanging indent of a wrapped row.
    pub(super) indent: usize,
    /// A diff context line, which a fold drops before it drops a changed line.
    pub(super) context: bool,
    /// The child id a click on this piece opens.
    pub(super) target: Option<std::sync::Arc<str>>,
    /// A finished redesign row, drawn instead of the framed piece.
    pub(super) row: Option<Row>,
}

/// The most context lines either side of a change a folded diff keeps.
/// Look-changing floor: moving it changes the folded diff. Not config unless the user asks.
const DIFF_CONTEXT_MAX: usize = 3;

/// The columns a row's text wraps into: `inner` less its lead, which hangs on the first line.
fn row_room(row: &BodyRow, inner: usize) -> usize {
    let hang = visible_width(&row.lead);
    if hang == 0 {
        inner
    } else {
        inner.saturating_sub(hang).max(1)
    }
}

/// How many pieces `wrap_row` makes of `row`, without making them.
fn wrapped_len(row: &BodyRow, inner: usize) -> usize {
    wrap_text_with_ansi(&row.text, row_room(row, inner)).len()
}

pub(super) fn wrap_row(row: BodyRow, inner: usize) -> Vec<Piece> {
    let hang = visible_width(&row.lead);
    let pieces = wrap_text_with_ansi(&row.text, row_room(&row, inner));
    let joins = soft_joins(&row.text, &pieces);
    pieces
        .into_iter()
        .zip(joins)
        .enumerate()
        .map(|(index, (piece, join))| Piece {
            lead: if index == 0 {
                row.lead.clone()
            } else {
                " ".repeat(hang)
            },
            lead_colour: row.lead_colour,
            text: piece,
            needle: None,
            gutter: 0,
            colour: row.colour,
            bg: row.bg,
            join,
            indent: if index == 0 { 0 } else { hang },
            context: row.context,
            target: row.target.clone(),
            row: None,
        })
        .collect()
}

/// Which rows a fold keeps, given each row's `context` flag (`true` for a context line): the widest
/// context, up to `DIFF_CONTEXT_MAX` lines, that still fits `limit` rows, and none when even a
/// changed row alone does not fit.
fn context_keep(context: &[bool], limit: usize) -> Vec<bool> {
    let changed: Vec<usize> = context
        .iter()
        .enumerate()
        .filter(|(_, context)| !**context)
        .map(|(index, _)| index)
        .collect();
    let keeps = |radius: usize| -> Vec<bool> {
        context
            .iter()
            .enumerate()
            .map(|(index, context)| {
                !*context || changed.iter().any(|at| at.abs_diff(index) <= radius)
            })
            .collect()
    };
    let radius = (0..=DIFF_CONTEXT_MAX)
        .rev()
        .find(|radius| keeps(*radius).iter().filter(|keep| **keep).count() <= limit)
        .unwrap_or(0);
    keeps(radius)
}

/// `pieces` with the context lines far from a change dropped, as `context_keep` decides.
fn prune_context(pieces: Vec<Piece>, limit: usize) -> Vec<Piece> {
    let flags: Vec<bool> = pieces.iter().map(|piece| piece.context).collect();
    let keep = context_keep(&flags, limit);
    pieces
        .into_iter()
        .zip(keep)
        .filter_map(|(piece, keep)| keep.then_some(piece))
        .collect()
}

/// The card's body pieces at `inner` columns, folded to the collapsed limit with their hint or fold
/// row. `body` draws them; `folded_len` is their counting twin, which `card_height` uses. `fold` is
/// the redesign rows already built by the caller, if any, so `redesign_rows` runs once per card.
pub(super) fn folded_body(
    card: &ToolCard,
    look: &Look,
    inner: usize,
    expanded: bool,
    fold: Option<Vec<Piece>>,
) -> Vec<Piece> {
    if let Some(mut pieces) = fold {
        pieces.extend(media::media_pieces(card, look));
        return pieces;
    }
    let drawn = wrapped_body(card, look, inner, expanded);
    let limit = collapsed_limit(card, look) + live_rows(card);
    let total = drawn.len();
    let lanes = matches!(card.body, CardBody::Lanes(_));
    let folds = !lanes && total > limit + look.theme.collapsed_slack_lines;
    let tail = look.theme.collapsed_tail_tools.contains(&card.name);
    let mut kept = drawn;
    if folds && expanded {
        if let Some(template) = collapse_template(look) {
            kept.push(note_piece(look, template.replace("{key}", &look.expand_key_label)));
        }
    } else if folds {
        if kept.iter().any(|piece| piece.context) {
            kept = prune_context(kept, limit);
        }
        let over = kept.len().saturating_sub(limit);
        let hidden = total - (kept.len() - over);
        let more = note_piece(look, more_hint(look, hidden));
        if tail {
            kept.drain(..over);
            kept.insert(0, more);
        } else {
            kept.truncate(limit);
            kept.push(more);
        }
    }
    kept
}

fn wrapped_body(card: &ToolCard, look: &Look, inner: usize, expanded: bool) -> Vec<Piece> {
    let needle = match &card.body {
        CardBody::Matches { needle, .. } => Some(needle.as_str()),
        _ => None,
    };
    body_rows(card, look, inner, expanded)
        .into_iter()
        .flat_map(|row| {
            let gutter = needle.and_then(|_| match_gutter(&row.text));
            wrap_row(row, inner)
                .into_iter()
                .enumerate()
                .map(move |(index, piece)| {
                    // A first piece wrapped inside the gutter is shorter than it; the gutter stops there.
                    let piece_gutter = if index == 0 {
                        gutter.unwrap_or(0).min(piece.text.len())
                    } else {
                        0
                    };
                    Piece {
                        needle: gutter.and(needle).map(str::to_owned),
                        gutter: piece_gutter,
                        ..piece
                    }
                })
        })
        .collect()
}

/// The number of body rows `folded_body` keeps, counted without building the pieces. It is the
/// counting twin of `folded_body`; keep the two arms in step.
fn folded_len(card: &ToolCard, look: &Look, inner: usize, expanded: bool) -> usize {
    // A closed note is one cut row, counted without building its words.
    if let CardBody::Note(items) = &card.body
        && !expanded
    {
        return usize::from(!items.is_empty());
    }
    if look.redesign {
        if let Some(pieces) = redesign_rows(card, look, inner, expanded) {
            return pieces.len() + media::media_pieces(card, look).len();
        }
    }
    let rows = body_rows(card, look, inner, expanded);
    if matches!(card.body, CardBody::Lanes(_)) {
        return rows.iter().map(|row| wrapped_len(row, inner)).sum();
    }
    let limit = collapsed_limit(card, look) + live_rows(card);
    let slack = look.theme.collapsed_slack_lines;
    if !expanded && rows.iter().all(|row| !row.context) {
        // Without diff context the fold is decided once the count passes limit + slack, and the
        // kept rows are then limit plus the more row.
        let mut total = 0;
        for row in &rows {
            total += wrapped_len(row, inner);
            if total > limit + slack {
                return limit + 1;
            }
        }
        return total;
    }
    let context: Vec<bool> = rows
        .iter()
        .flat_map(|row| std::iter::repeat_n(row.context, wrapped_len(row, inner)))
        .collect();
    let total = context.len();
    if total <= limit + slack {
        return total;
    }
    if expanded {
        return total + usize::from(collapse_template(look).is_some());
    }
    context_keep(&context, limit)
        .iter()
        .filter(|keep| **keep)
        .count()
        .min(limit)
        + 1
}

/// The columns `card` draws at within `width`: the Rules card stops at `panelRulesCardMaxCols`.
fn card_columns(card: &ToolCard, look: &Look, width: u16) -> usize {
    match card.body {
        CardBody::Rules(_) | CardBody::Decisions(_) => {
            usize::from(width).min(look.theme.panel_rules_card_max_cols)
        }
        _ => usize::from(width),
    }
}

/// The rows `card_rows` gives for `card` at `width`, counted without building the frame. Keep in
/// step with `card_rows`: the header and bottom edge unless the redesign draws its fold row alone,
/// plus the folded body rows. It counts through `folded_len`, not `folded_body`.
pub fn card_height(card: &ToolCard, look: &Look, expanded: bool, width: u16) -> usize {
    let chrome = Frame::new(look, 0).body_chrome();
    let width = card_columns(card, look, width).max(chrome);
    let inner = width - chrome;
    let edges = if draws_one_row(card, look, inner, expanded) { 0 } else if look.redesign { 1 } else { 2 };
    edges + folded_len(card, look, inner, expanded)
}

fn body(
    card: &ToolCard,
    frame: &Frame,
    expanded: bool,
    width: usize,
    fold: Option<Vec<Piece>>,
) -> Vec<Row> {
    let inner = width - frame.body_chrome();
    folded_body(card, frame.look, inner, expanded, fold)
        .iter()
        .map(|piece| framed(piece, frame, width))
        .collect()
}

/// The card's body lines as the rows painter folds them, for the native surface's `tool` node. The folded body is
/// the rows path's own, at no column limit: each drawn row is one line, because Tern wraps the text itself.
pub fn body_lines(card: &ToolCard, look: &Look, expanded: bool) -> Vec<String> {
    let fold = look.redesign.then(|| redesign_rows(card, look, usize::MAX, expanded)).flatten();
    folded_body(card, look, usize::MAX, expanded, fold)
        .into_iter()
        .map(|piece| format!("{}{}", piece.lead, piece.text))
        .collect()
}

/// The lines of raw `git diff` hunk rows in the tool card's diff colours, for overlays outside the
/// chat body.
pub fn diff_lines(text: &str, look: &Look) -> Vec<ratatui::text::Line<'static>> {
    diff_rows(&clean_with(&super::tool_diff::mark_raw_rows(text), diff_gutter), look)
        .into_iter()
        .map(|row| {
            let mut style = fg(row.colour);
            if let Some(bg) = row.bg {
                style = style.bg(Color::Indexed(bg));
            }
            ratatui::text::Line::from(ratatui::text::Span::styled(row.text, style))
        })
        .collect()
}

/// One body row: the text it draws, the colour it draws in and the background behind it.
pub(super) struct BodyRow {
    /// Drawn before the text on the first line; a wrapped row's later lines indent to its width.
    pub(super) lead: String,
    pub(super) lead_colour: u8,
    pub(super) text: String,
    pub(super) colour: u8,
    pub(super) bg: Option<u8>,
    pub(super) context: bool,
    /// The child id a click on this row opens.
    pub(super) target: Option<std::sync::Arc<str>>,
}

impl BodyRow {
    fn plain(text: impl Into<String>, colour: u8) -> Self {
        Self {
            lead: String::new(),
            lead_colour: colour,
            text: text.into(),
            colour,
            bg: None,
            context: false,
            target: None,
        }
    }
}

/// The body rows of `card`. A `todo` card takes the rows its tool produced, so no row's status or
/// colour depends on the text of a task, which the model writes and may hold anything.
pub(super) fn body_rows(card: &ToolCard, look: &Look, inner: usize, expanded: bool) -> Vec<BodyRow> {
    match &card.body {
        CardBody::Text(text) if card.status == ToolStatus::Failed => {
            plain_rows(&clean(text), look.theme.tool_fail)
        }
        CardBody::Text(text) | CardBody::Matches { text, .. } => {
            plain_rows(&clean_with(text, gutter_of(&card.name)), look.theme.tool_body)
        }
        CardBody::Image(image) => plain_rows(&clean(&image.text), look.theme.tool_body),
        CardBody::Failure { output, error } => {
            let mut rows = plain_rows(&clean(output), look.theme.tool_body);
            rows.extend(plain_rows(&clean(error), look.theme.tool_fail));
            rows
        }
        CardBody::Diff(text) => diff_rows(&clean_with(text, diff_gutter), look),
        CardBody::Todo(rows) | CardBody::TodoReminder(rows) => todo_rows(rows, look, inner, expanded),
        CardBody::Note(items) => note_rows(items, look, inner, expanded),
        CardBody::Rules(rows) => rules_rows(rows, look, expanded),
        CardBody::Decisions(rows) => decision_rows(rows, look),
        CardBody::Lanes(rows) => lane_rows(rows, look, expanded, inner),
    }
}

/// The rows of a live `task` card: each child's glyph and facts, its brief under it when expanded,
/// or its hint when collapsed. The glyph and colour come from the child's status and elapsed time,
/// never from the text it holds.
fn lane_rows(rows: &[LaneRow], look: &Look, expanded: bool, inner: usize) -> Vec<BodyRow> {
    // A collapsed multi-child batch draws as one summary line, not a row per child, with the hint
    // the first child's brief would draw: the batch's briefs are what expanding shows. A failed or
    // cancelled child keeps its own row under it, so its reason is read without expanding.
    if !expanded && rows.len() > 1 {
        let mut line = lane_summary(rows, look);
        if let Some(hint) = rows.iter().find_map(|row| row.hint.as_deref())
            && let Some(hint) = lane_hint(hint, look)
        {
            line.push_str(&look.theme.task_lane_separator);
            line.push_str(&hint);
        }
        let mut out = vec![BodyRow::plain(line, look.theme.tool_body)];
        out.extend(
            rows.iter()
                .filter(|row| matches!(row.status, LaneStatus::Failed | LaneStatus::Cancelled))
                .map(|row| lane_row(row, look)),
        );
        return out;
    }
    let mut out = Vec::new();
    for row in rows {
        let head = lane_row(row, look);
        let target = head.target.clone();
        out.push(head);
        out.extend(row.tail.iter().map(|line| BodyRow {
            lead: "  ".to_owned(),
            lead_colour: look.theme.tool_more,
            text: truncate_plain(&clean(line), inner.saturating_sub(visible_width("  ")), CUT),
            colour: look.theme.tool_body,
            bg: None,
            context: false,
            target: target.clone(),
        }));
        if expanded {
            out.extend(row.brief.iter().map(|line| BodyRow {
                lead: "  ".to_owned(),
                lead_colour: look.theme.tool_more,
                text: line.clone(),
                colour: look.theme.tool_more,
                bg: None,
                context: false,
                target: target.clone(),
            }));
        } else if let Some(hint) = row.hint.as_deref().and_then(|hint| lane_hint(hint, look)) {
            let mut hint_row = BodyRow::plain(hint, look.theme.tool_more);
            hint_row.target = target;
            out.push(hint_row);
        }
    }
    out
}

/// One child's own row: its status glyph, name and facts.
fn lane_row(row: &LaneRow, look: &Look) -> BodyRow {
    let (glyph, glyph_colour) = match row.status {
        LaneStatus::Running => {
            let glyph = if look.spinner_frames.is_empty() {
                look.theme.pending_glyph.clone()
            } else {
                let frame = if look.static_spinner {
                    0
                } else {
                    (row.elapsed_ms / look.theme.spinner_interval_ms.max(1)) as usize
                        % look.spinner_frames.len()
                };
                look.spinner_frames[frame].clone()
            };
            (glyph, look.theme.busy_spinner_colour)
        }
        LaneStatus::Done => (look.theme.ok_glyph.clone(), look.theme.tool_ok),
        LaneStatus::Failed => (look.theme.fail_glyph.clone(), look.theme.tool_fail),
        LaneStatus::Cancelled => (look.theme.cancelled_glyph.clone(), look.theme.tool_cancelled),
    };
    BodyRow {
        lead: format!("{glyph} "),
        lead_colour: glyph_colour,
        text: format!("{}{}{}", row.name, look.theme.task_lane_separator, row.lead),
        colour: look.theme.tool_body,
        bg: None,
        context: false,
        target: (!row.id.is_empty()).then(|| std::sync::Arc::from(row.id.as_str())),
    }
}

/// The one-line summary of a collapsed multi-child batch: `{n} children`, then each state some
/// child is in, joined by the lane separator. The native surface's batch node draws the same line.
pub fn lane_summary(rows: &[LaneRow], look: &Look) -> String {
    let count = |status: LaneStatus| rows.iter().filter(|row| row.status == status).count();
    let mut parts = vec![format!("{} children", rows.len())];
    for (n, word) in [
        (count(LaneStatus::Running), "running"),
        (count(LaneStatus::Done), "done"),
        (count(LaneStatus::Failed), "failed"),
        (count(LaneStatus::Cancelled), "cancelled"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {word}"));
        }
    }
    parts.join(&look.theme.task_lane_separator)
}

fn plain_rows(text: &str, colour: u8) -> Vec<BodyRow> {
    text.lines()
        .map(|row| BodyRow::plain(row, colour))
        .collect()
}

/// The least columns a capped blocker keeps.
const BLOCKER_MIN_COLUMNS: usize = 12;

/// The blocked suffix of a task row. A blocker the task text already holds is not said twice. A
/// collapsed card cuts the reason to the row's remaining width, and an expanded one shows it whole.
fn blocker_suffix(look: &Look, text: &str, reason: &str, room: usize, expanded: bool) -> String {
    let reason = one_line(reason);
    if reason.is_empty() || text.contains(&reason) {
        return String::new();
    }
    let reason = if expanded {
        reason
    } else {
        let fixed = visible_width(&look.theme.todo_blocked_suffix.replace("{reason}", ""));
        let available = room
            .saturating_sub(visible_width(text) + fixed)
            .max(BLOCKER_MIN_COLUMNS);
        truncate_plain(&reason, available, CUT)
    };
    look.theme.todo_blocked_suffix.replace("{reason}", &reason)
}

/// The rows of a `todo` card, each in the colour of the status the tool set on it. A task row hangs
/// its wrapped lines under its text.
fn todo_rows(rows: &[TodoRow], look: &Look, inner: usize, expanded: bool) -> Vec<BodyRow> {
    rows.iter()
        .map(|row| match row {
            TodoRow::Phase(name) => BodyRow::plain(
                format!("{}{}", look.theme.todo_heading_prefix, clean(name)),
                look.theme.tool_body,
            ),
            TodoRow::Task {
                status,
                text,
                blocker,
            } => {
                let (marker, colour) = status_look(*status, look);
                let lead = format!("{marker} ");
                let text = clean(text);
                let suffix = match (status, blocker.as_deref()) {
                    (TodoStatus::Blocked, Some(reason)) => blocker_suffix(
                        look,
                        &text,
                        reason,
                        inner.saturating_sub(visible_width(&lead)),
                        expanded,
                    ),
                    _ => String::new(),
                };
                BodyRow {
                    text: format!("{text}{suffix}"),
                    lead,
                    lead_colour: colour,
                    colour,
                    bg: None,
                    context: false,
                    target: None,
                }
            }
        })
        .collect()
}

/// The rows of a harness message card. Closed, it is one row: the first item's `DO NOW` action, or its
/// text's first line, cut to `inner`, with the expand hint after it whenever anything is hidden.
/// Expanded, each item draws its `DO NOW` row, then its text under its label, line by line.
fn note_rows(items: &[NoteItem], look: &Look, inner: usize, expanded: bool) -> Vec<BodyRow> {
    if !expanded {
        let Some(first) = items.first() else {
            return Vec::new();
        };
        let shown = one_line(
            first
                .action
                .as_deref()
                .or_else(|| first.text.lines().next())
                .or(first.label.as_deref())
                .unwrap_or_default(),
        );
        let more = items.len() > 1
            || first.label.is_some()
            || match &first.action {
                Some(_) => !first.text.is_empty(),
                None => first.text.lines().count() > 1,
            };
        let key = &look.expand_key_label;
        let hint = if key.is_empty() {
            String::new()
        } else {
            format!(" ({key}: Expand)")
        };
        let text = if more || visible_width(&shown) > inner {
            let room = inner.saturating_sub(visible_width(&hint));
            let cut = truncate_plain(&shown, room, CUT);
            truncate_plain(&format!("{cut}{hint}"), inner, CUT)
        } else {
            shown
        };
        return vec![BodyRow::plain(text, look.theme.body)];
    }
    let mut out = Vec::new();
    for item in items {
        let mut text_lead = "• ";
        if let Some(action) = &item.action {
            out.push(BodyRow {
                lead: "• ".to_owned(),
                lead_colour: look.theme.tool_more,
                ..BodyRow::plain(format!("Do now: {}", clean(action)), look.theme.body)
            });
            text_lead = "  ";
        }
        let mut lines: Vec<String> = clean(&item.text).lines().map(str::to_owned).collect();
        if let Some(label) = &item.label {
            match lines.first_mut() {
                Some(first) => *first = format!("{label}: {first}"),
                None => lines.push(label.clone()),
            }
        }
        for (index, line) in lines.into_iter().enumerate() {
            let lead = if index == 0 { text_lead } else { "  " };
            out.push(BodyRow {
                lead: lead.to_owned(),
                lead_colour: look.theme.tool_more,
                ..BodyRow::plain(line, look.theme.tool_body)
            });
        }
    }
    out
}

/// The rows of the Rules card: each rule's name, its count and its last matched text. Expanded, the
/// rule's body follows its row, indented.
fn rules_rows(rows: &[RuleCardRow], look: &Look, expanded: bool) -> Vec<BodyRow> {
    let mut out = Vec::new();
    for row in rows.iter().filter(|row| row.count > row.stops) {
        out.push(BodyRow::plain(
            format!("{} ×{} {}", one_line(&row.rule), row.count, one_line(&row.last_matched)),
            look.theme.tool_body,
        ));
        if expanded {
            out.extend(clean(&row.body).lines().map(|line| BodyRow {
                lead: "  ".to_owned(),
                ..BodyRow::plain(line, look.theme.tool_more)
            }));
        }
    }
    out
}

/// The rows of the Decisions card: `decision <name>: <detail>` for a decision-model call and
/// `code <name>: <detail>` for a regex or code check, so the two are never confused.
fn decision_rows(rows: &[DecisionRow], look: &Look) -> Vec<BodyRow> {
    rows.iter()
        .map(|row| {
            BodyRow::plain(
                format!(
                    "{} {}: {}",
                    row.kind.label(),
                    one_line(&row.name),
                    one_line(&row.detail)
                ),
                look.theme.tool_body,
            )
        })
        .collect()
}

/// Body text with terminal escape sequences removed, as every card row is drawn. Tabs expand
/// after the escapes are gone, so an escape before a tab does not count towards its column.
pub(super) fn clean(text: &str) -> String {
    clean_with(text, no_gutter)
}

/// [`clean`] for rows that start with a gutter: `gutter` gives its length in bytes, and the
/// line's tab stops are counted from the source text after it.
fn clean_with(text: &str, gutter: fn(&str) -> usize) -> String {
    if !text.contains('\t') {
        return strip_terminal_sequences(&normalize_terminal_output(text));
    }
    normalize_terminal_output(&tab_stops(&strip_terminal_sequences(text), gutter))
}

/// The gutter of a successful text body: `read` and `write` number their lines and `grep` its
/// rows. Other tools' output, such as `bash`, has none.
fn gutter_of(tool: &str) -> fn(&str) -> usize {
    match tool {
        "read" | "write" => numbered_gutter,
        "grep" => grep_gutter,
        _ => no_gutter,
    }
}

fn no_gutter(_: &str) -> usize {
    0
}

/// The bytes of the right-aligned line number at the start of `row`, its padding included, and
/// the number's length, or `None` when no number is there.
fn line_number(row: &str) -> Option<usize> {
    let pad = row.len() - row.trim_start_matches(' ').len();
    let digits = row[pad..].bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0).then_some(pad + digits)
}

/// A numbered file row's `{line}  ` gutter.
fn numbered_gutter(row: &str) -> usize {
    line_number(row)
        .filter(|&end| row[end..].starts_with("  "))
        .map_or(0, |end| end + 2)
}

/// A grep row's indented `{line}: ` gutter, or `{line}- ` for a context row.
fn grep_gutter(row: &str) -> usize {
    line_number(row)
        .filter(|&end| {
            let rest = &row[end..];
            row.starts_with("  ") && (rest.starts_with(": ") || rest.starts_with("- "))
        })
        .map_or(0, |end| end + 2)
}

/// A display-diff row's sign, and the `{line} ` number after it when the row carries one. A row
/// marked as carrying no number has everything up to and including the marker.
fn diff_gutter(row: &str) -> usize {
    if let Some((_, line)) = super::tool_diff::marked_row(row) {
        return row.len() - line.len();
    }
    if !row.starts_with(['+', '-', ' ']) {
        return 0;
    }
    line_number(&row[1..])
        .filter(|&end| row[1 + end..].starts_with(' '))
        .map_or(1, |end| 1 + end + 1)
}

/// Replaces each tab with spaces up to the next four-column stop, the stops code blocks and
/// errors use. Columns count from the end of the line's gutter, and again from each carriage
/// return, which starts a new drawn row.
fn tab_stops(text: &str, gutter: fn(&str) -> usize) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (lead, source) = line.split_at(gutter(line));
        out.push_str(lead);
        for run in source.split_inclusive('\r') {
            let mut parts = run.split('\t');
            let first = parts.next().unwrap_or_default();
            out.push_str(first);
            let mut column = visible_width(first);
            for part in parts {
                let pad = 4 - column % 4;
                out.extend(std::iter::repeat_n(' ', pad));
                out.push_str(part);
                column += pad + visible_width(part);
            }
        }
    }
    out
}

/// One drawn row: the side, a space, the text, padding, and the closing side. The frame takes the
/// card's status colour and the text its own, with the row's background behind the text and its
/// padding. The text is selectable from after the opening side and its space, less its hanging
/// indent, to before the padding.
fn framed(piece: &Piece, frame: &Frame, width: usize) -> Row {
    let side = &frame.look.theme.frame_vertical;
    let lead_w = visible_width(&piece.lead);
    let text_w = lead_w + visible_width(&piece.text);
    let mut text_style = fg(piece.colour);
    let mut spans = vec![Span::styled(format!("{side} "), frame.style())];
    if !piece.lead.is_empty() {
        spans.push(Span::styled(piece.lead.clone(), fg(piece.lead_colour)));
    }
    if frame.look.redesign {
        if let Some(row) = &piece.row {
            return row.clone();
        }
        if let Some(index) = piece.bg {
            text_style = text_style.bg(Color::Indexed(index));
        }
        spans.extend(piece_spans(piece, text_style, frame.look.theme.select_match));
        // The gutter the header starts after; a copy leaves it out with the rule.
        let margin = super::transcript::gutter(frame.look);
        let start = visible_width(&margin) + 2;
        spans.insert(0, Span::raw(margin));
        let line = Line::from(spans);
        let row = Row::within(line, start + piece.indent, start + text_w, piece.join);
        return match &piece.target {
            Some(id) => row.with_target(id.clone()),
            None => row,
        };
    }
    let pad = width.saturating_sub(2 * frame.side + 1 + text_w);
    match piece.bg {
        Some(index) => {
            let fill = Style::default().bg(Color::Indexed(index));
            text_style = text_style.bg(Color::Indexed(index));
            spans.extend(piece_spans(
                piece,
                text_style,
                frame.look.theme.select_match,
            ));
            spans.push(Span::styled(" ".repeat(pad), fill));
            spans.push(Span::styled(side.clone(), frame.style()));
        }
        None => {
            spans.extend(piece_spans(
                piece,
                text_style,
                frame.look.theme.select_match,
            ));
            spans.push(Span::styled(
                format!("{}{side}", " ".repeat(pad)),
                frame.style(),
            ));
        }
    }
    let line = Line::from(spans);
    let start = frame.side + 1 + piece.indent;
    let row = Row::within(line, start, frame.side + 1 + text_w, piece.join);
    match &piece.target {
        Some(id) => row.with_target(id.clone()),
        None => row,
    }
}

/// A piece's text in `style`: its gutter plain, the rest through `text_spans`.
pub(super) fn piece_spans(piece: &Piece, style: Style, select: u8) -> Vec<Span<'static>> {
    let (gutter, text) = piece.text.split_at(piece.gutter);
    let mut spans = Vec::new();
    if !gutter.is_empty() {
        spans.push(Span::styled(gutter.to_owned(), style));
    }
    spans.extend(text_spans(text, style, piece.needle.as_deref(), select));
    spans
}

/// The bytes of a grep match row's `  {line}: ` gutter, `None` for any other row. Context rows use `-`.
fn match_gutter(row: &str) -> Option<usize> {
    let indent = row.len() - row.trim_start_matches(' ').len();
    let digits = row[indent..].bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && row[indent + digits..].starts_with(": ")).then_some(indent + digits + 2)
}

/// `text` in `style`, with each occurrence of `needle` drawn in the match colour, bold.
fn text_spans(text: &str, style: Style, needle: Option<&str>, select: u8) -> Vec<Span<'static>> {
    let Some(needle) = needle.filter(|needle| !needle.is_empty()) else {
        return vec![Span::styled(text.to_owned(), style)];
    };
    let matched = style
        .fg(Color::Indexed(select))
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(needle) {
        if at > 0 {
            spans.push(Span::styled(rest[..at].to_owned(), style));
        }
        spans.push(Span::styled(needle.to_owned(), matched));
        rest = &rest[at + needle.len()..];
    }
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_owned(), style));
    }
    spans
}

/// The live tail lines a running `task` card draws. The chat keeps at most `collapsedBodyLines` of
/// them per child, so they do not count against the fold.
fn live_rows(card: &ToolCard) -> usize {
    match &card.body {
        CardBody::Lanes(rows) => rows.iter().map(|row| row.tail.len()).sum(),
        _ => 0,
    }
}

fn collapsed_limit(card: &ToolCard, look: &Look) -> usize {
    if matches!(card.body, CardBody::Rules(_) | CardBody::Decisions(_)) {
        return look.theme.panel_rules_card_max_rows;
    }
    match card.name.as_str() {
        "bash" => look.theme.collapsed_bash_lines,
        // A `task` card never folds its child rows (see `folded_body`): a folded child is a child
        // the operator cannot see.
        "read" | "write" | "edit" | "grep" | "find" | "ls" | "todo" | "task" | "background-job" => {
            look.theme.collapsed_body_lines
        }
        _ => look.theme.collapsed_default_lines,
    }
}

fn fg(colour: u8) -> Style {
    Style::default().fg(Color::Indexed(colour))
}

