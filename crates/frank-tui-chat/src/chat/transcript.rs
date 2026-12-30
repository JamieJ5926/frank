//! Transcript painter: turns chat entries into styled rows, oldest first. Each
//! message is a label row (`▍ name  time`) followed by body rows behind the
//! rail; entries are separated by the look's `transcript_gap` blank rows.

use std::borrow::Cow;
use std::sync::Arc;

use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::fold_row::{fold_row, kind_label};
use super::look::Look;
use crate::approval_row::drop_unbound;
use super::markdown::markdown_rows;
use super::media::image_rows;
use super::model::{
    AgentMessage, AgentNote, CardBody, Entry, MailPointer, PastedImage, StartupBlock, ToolCard,
    ToolStatus, TurnFold, script_notice_body,
};
use super::select_list::cut;
use super::tool_card::{harness_card, live_note, one_line};
use super::selection::{
    Join, LinkRun, Row, RowMap, Selection, clamp_col, copy_text, slice, soft_joins, text_len,
};
use super::table::table_height;
use super::rules_draw::{card_height, card_rows};
use frank_fmt::headline::headline;
use frank_tui::image_cap::{ImageCap, image_cap};
use frank_tui::kitty_image::fits;
use frank_tui::markdown::{self, Align, Block, Marker};
use frank_tui::scroll::Anchor;
use frank_tui::utils::fill_template;
use frank_tui::{
    normalize_terminal_output, strip_terminal_sequences, truncate_plain, visible_width,
    wrap_text_with_ansi,
};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

use self::transcript_moved::{error_block, error_height, expand_tabs};

#[path = "transcript_moved.rs"]
mod transcript_moved;

/// The colours one block paints with.
#[derive(Clone, Copy)]
pub(super) struct Ink {
    pub(super) label: u8,
    pub(super) text: u8,
    pub(super) code: u8,
    pub(super) text_style: Modifier,
}

/// One character of a paragraph and the styling it carries. `url` is the OSC 8 target the cell
/// is part of, kept in the plan and painted only when hyperlinks are on.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Cell {
    pub(super) ch: char,
    style: markdown::InlineStyle,
    url: Option<Arc<str>>,
}

/// Fallback space when wrapping finds no source space.
const SEPARATOR: Cell = Cell {
    ch: ' ',
    style: markdown::InlineStyle::plain(),
    url: None,
};

/// What [`pack_cells`] reports: a cell to keep, or the start of a new row
/// with the join that row begins with.
enum Emit<'a> {
    Cell(&'a Cell),
    Row(Join),
}

/// The blank rows before an entry: the look's `transcript_gap` when an entry is drawn above it,
/// none before the first. Every row map reads the gap through here, so the rule lives in one place.
pub(super) fn gap_rows(look: &Look, preceded: bool, prev: Option<GapKind>, next: GapKind) -> usize {
    if !preceded {
        return 0;
    }
    if look.redesign {
        if next == GapKind::User {
            2
        } else if prev == Some(GapKind::Compact) && next == GapKind::Compact {
            0
        } else {
            1
        }
    } else {
        look.theme.transcript_gap
    }
}

/// The entry kinds the redesign's gap rule tells apart: a user turn opens after two blank rows,
/// and consecutive one-line blocks (a folded thinking row, a tool row) keep tight.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GapKind {
    User,
    Compact,
    Other,
}

/// The kind of `entry`, whose block draws `height` rows. A tool card is compact while it is one
/// row, a thinking block while it is its name and one row under it.
fn gap_kind(entry: &Entry, height: usize) -> GapKind {
    match entry {
        Entry::User { .. } => GapKind::User,
        Entry::Tool(_) if height <= 1 => GapKind::Compact,
        Entry::Thinking { .. } if height <= 2 => GapKind::Compact,
        _ => GapKind::Other,
    }
}

/// Whole-entry lines, for callers that need the transcript as plain lines.
pub fn entry_lines(
    entries: &[Entry],
    look: &Look,
    expanded_thinking: bool,
    expanded_bodies: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut prev = None;
    for entry in entries {
        let plan = Plan::of(entry);
        let block = entry_block(
            entry,
            plan.as_ref(),
            look,
            &look.theme.user_name,
            expanded_thinking,
            expanded_bodies,
            TurnFold::Plain,
            width,
        );
        if block.is_empty() {
            continue;
        }
        let kind = gap_kind(entry, block.len());
        let gap = gap_rows(look, prev.is_some(), prev, kind);
        prev = Some(kind);
        lines.extend(std::iter::repeat_n(Line::default(), gap));
        lines.extend(block.into_iter().map(|row| row.line));
    }
    lines
}

/// The rows an assistant reply's markdown draws at `width`, without the label row: the text the
/// `/plan-review` overlay shows, drawn as the transcript draws the same reply.
pub fn reply_lines(text: &str, look: &Look, width: u16) -> Vec<Line<'static>> {
    markdown_rows(
        &markdown_plan(text),
        look,
        assistant_ink(look),
        width,
        false,
    )
    .into_iter()
    .map(|row| row.line)
    .collect()
}

/// The first user block's label: its row and text, or `None` when the block has no label.
pub type UserLabel<'a> = Option<(usize, &'a str)>;

/// The width and expansion the cache's rows are laid out for.
#[derive(Clone, Copy, PartialEq)]
pub struct Layout {
    pub width: u16,
    pub expanded_thinking: bool,
    pub expanded_bodies: bool,
}

/// Each entry's height at the current layout, kept between frames, and its rows once a window
/// has drawn it. Heights are kept for every entry; rows are built only for the entries a window draws.
#[derive(Default)]
struct BlockCache {
    key: Option<(Layout, bool, Option<(usize, String)>, Look)>,
    /// Counts the layouts the cache has held. A row number means the same text only within one.
    generation: u64,
    slots: Vec<Slot>,
    /// The entries drawn outside the transcript, which take no rows in it.
    pinned: Vec<usize>,
    /// The closed turns' stats rows: each closing entry's index and its row, sorted by index.
    stats: Vec<(usize, Line<'static>)>,
    /// The entry tops of the last painted frame, the rows a new selection was pressed on.
    shown: Vec<usize>,
    /// What the selection covered when it was last checked.
    held: Option<Held>,
    /// Counts the slot changes; see `Slot::stamp`.
    edits: u64,
    /// The last `text_place` found for a top row, keyed by what its rows were built from: the
    /// generation, the slot's stamp and the row.
    placed: Option<Placed>,
    /// The scrollbar answer the last frame was painted with.
    settled: Option<Settled>,
}

/// A frame's scrollbar answer and what its layout came from: the generation, and the total rows
/// and view height the paint recorded.
#[derive(Clone, Copy)]
struct Settled {
    bar: bool,
    generation: u64,
    rows: (usize, usize),
}

/// The key of a `text_place` and its answer; see `BlockCache::placed`.
type Placed = ((u64, u64, usize), Option<(usize, usize, usize)>);

/// A selection and what it was made on: the anchor's entry and row in it, the text before the
/// anchor on that row, and the text covered. `from`, `tops` and `stamp` name the covered entries
/// as they were then, so the text is built again only when one of them moved or changed. `seen`
/// is the cache's `edits` then, which tells an edited entry from a running card's next second.
struct Held {
    selection: Selection,
    /// The first covered entry, the tops of the covered entries and their newest stamp.
    from: usize,
    tops: Vec<usize>,
    stamp: u64,
    seen: u64,
    place: (usize, usize),
    lead: String,
    text: String,
}

/// The rev a slot holds when it was built without one, from the entry compare of a caller that
/// passed no revs. A real rev never takes this value.
const NO_REV: u64 = u64::MAX;

/// One entry, its height at the cache's layout, and its rows.
struct Slot {
    entry: Entry,
    /// The rev of `entry` when the slot was built, from the caller's revs; see `sync`.
    rev: u64,
    /// The entry's turn fold as the caller gave it. The rows use `effective_fold` of it at the layout.
    fold: TurnFold,
    /// The cache's `edits` count when the slot's rows last changed at one layout. No two changes
    /// share a count, also for a caller that passes no revs.
    stamp: u64,
    /// The `stamp` of the last change to the entry itself. A running card's next second moves
    /// `stamp` alone.
    edit: u64,
    /// The entry's text as a width-free plan, kept only while the entry is near the painted
    /// window (or while it is streaming, whose splice keeps its plan). `None` for the entries
    /// that draw without text — a tool card, an error, a notice, a message card — and for the
    /// entries whose plan is not built yet: it is built on the entry's first paint, not on its
    /// first sight, so a long session does not hold a plan for every entry.
    plan: Option<Plan>,
    /// Rows this entry takes at the cache's width, counted without building them.
    height: usize,
    /// The entry's rows, built the first time the window draws the entry.
    rows: Option<Vec<Row>>,
    /// The whole seconds a pending tool card has run when its rows were last due; see `pending_secs`.
    tick: u64,
    /// For a streaming reply, the rows of its finished blocks, so the next frame paints only
    /// the text after them.
    splice: Option<Splice>,
}

/// The whole seconds a pending tool card has run, else 0. Its header draws that count, so its rows
/// go stale each second; `sync` rebuilds them when it moves.
fn pending_secs(entry: &Entry) -> u64 {
    match entry {
        Entry::Tool(card) if card.status == ToolStatus::Pending => card
            .started
            .map_or(0, |started| started.elapsed().as_secs()),
        _ => 0,
    }
}

/// The width-free plan of an entry's text. It is built from the text alone, so a width or look
/// change keeps it.
enum Plan {
    /// An assistant reply's or a thinking block's markdown blocks.
    Markdown(Vec<PlanBlock>),
    /// A user message's paragraphs.
    Text(Vec<PlanParagraph>),
}

/// A paragraph of plain message text: whether it is a `- ` bullet, and its styled cells.
struct PlanParagraph {
    bullet: bool,
    cells: Vec<Cell>,
    /// The text is drawn as written: its spaces are kept and only an overflowing space breaks a row.
    literal: bool,
}

/// One line of a block quote: how many `>` markers opened it, and its styled cells.
pub(super) struct PlanQuoteLine {
    pub(super) depth: usize,
    /// A list item's indent level, marker and the digits its run's numbers are padded to.
    pub(super) item: Option<(usize, Marker, usize)>,
    /// The level of a heading line, whose cells are bold.
    pub(super) heading: Option<u8>,
    pub(super) cells: Vec<Cell>,
}

/// A markdown block with its text already styled into cells.
pub(super) enum PlanBlock {
    Blank,
    Rule,
    Heading {
        level: u8,
        cells: Vec<Cell>,
        /// Whether a blank row follows the heading: the block after it is not a blank line.
        blank_after: bool,
        /// The level, marker and padded digits of the list item the block hangs under.
        item: Option<(usize, Marker, usize)>,
    },
    Paragraph {
        rows: Vec<Vec<Cell>>,
        /// The level, marker and padded digits of the list item the block hangs under.
        item: Option<(usize, Marker, usize)>,
    },
    Item {
        indent: usize,
        marker: Marker,
        /// The digits every number of this item's run is padded to.
        digits: usize,
        /// One row per source line: the marker line, then its continuation lines.
        rows: Vec<Vec<Cell>>,
    },
    Quote {
        /// The quote's lines, without the trailing empty ones.
        rows: Vec<PlanQuoteLine>,
        blank_after: bool,
        /// The level, marker and padded digits of the list item the block hangs under.
        item: Option<(usize, Marker, usize)>,
    },
    /// A code block's lines, tabs already expanded.
    Code {
        lang: Option<String>,
        lines: Vec<String>,
        /// The level, marker and padded digits of the list item the block hangs under.
        item: Option<(usize, Marker, usize)>,
    },
    Table {
        table: PlanTable,
        /// The level, marker and padded digits of the list item the block hangs under.
        item: Option<(usize, Marker, usize)>,
    },
}

/// A pipe table's cells, and the raw `a | b` text of its header, drawn when the table has no body
/// rows and the pane is too narrow for its columns.
pub(super) struct PlanTable {
    pub(super) aligns: Vec<Align>,
    pub(super) headers: Vec<Vec<Cell>>,
    pub(super) body: Vec<Vec<Vec<Cell>>>,
    pub(super) header_text: String,
}

/// A streaming reply's finished part: `text[..end]`, where `end` is a `markdown::block_end`
/// offset, the rows of `text[..end - 1]`, and how many plan blocks those rows took.
struct Splice {
    end: usize,
    blocks: usize,
    rows: Vec<Row>,
}

impl Plan {
    /// The plan of `entry`'s text, or `None` for the entries that draw without one.
    fn of(entry: &Entry) -> Option<Self> {
        match entry {
            Entry::User { text, .. } => Some(Self::Text(text_plan(text, true))),
            Entry::Assistant { text, .. } | Entry::Thinking { text, .. } => {
                Some(Self::Markdown(markdown_plan(text)))
            }
            Entry::Handover { full, .. } => Some(Self::Markdown(markdown_plan(full))),
            Entry::Tool(_)
            | Entry::Error { .. }
            | Entry::Notice(_)
            | Entry::Interrupt { .. }
            | Entry::Message(_)
            | Entry::Pointers(_)
            | Entry::AgentNotes(_) => None,
        }
    }
}

/// The paragraphs of plain message text, one per line. A user's text is literal: every
/// character is drawn as written and no `- ` prefix makes a bullet. Other text keeps the `- `
/// bullet and the inline styling.
fn text_plan(text: &str, literal: bool) -> Vec<PlanParagraph> {
    text.split('\n')
        .map(|paragraph| {
            let (bullet, body) = match paragraph.strip_prefix("- ").filter(|_| !literal) {
                Some(body) => (true, body),
                None => (false, paragraph),
            };
            let cells = if literal {
                expand_tabs(body).chars().map(plain_cell).collect()
            } else {
                cells(body)
            };
            PlanParagraph {
                bullet,
                cells,
                literal,
            }
        })
        .collect()
}

/// The text `markdown::parse_blocks` and `markdown::block_end` both read, so a fence opens in
/// one only if it opens in the other. Each source line expands its tabs from its own start, as
/// `error_pieces` does: ratatui drops a raw tab from the row. The lines stay one for one.
fn markdown_source(text: &str) -> Cow<'_, str> {
    if !text.contains('\t') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.split('\n')
            .map(expand_tabs)
            .collect::<Vec<String>>()
            .join("\n"),
    )
}

/// The blocks of an assistant reply's markdown, each with its text styled into cells.
fn markdown_plan(text: &str) -> Vec<PlanBlock> {
    source_plan(&markdown_source(text))
}

/// `markdown_plan` of text that `markdown_source` already gave.
fn source_plan(source: &str) -> Vec<PlanBlock> {
    let blocks = markdown::parse_blocks(source);
    let digits = number_digits(&blocks, |block| match block {
        Block::Item { indent, marker, .. } => Some((*indent, *marker)),
        _ => None,
    });
    let after = blank_after(&blocks);
    // The last item seen at each indent level, which the parser caps at 8.
    let mut owners: [Option<(usize, Marker, usize)>; 9] = [None; 9];
    blocks
        .into_iter()
        .enumerate()
        .map(|(index, block)| match block {
            Block::Blank => PlanBlock::Blank,
            Block::Rule => PlanBlock::Rule,
            Block::Heading { level, spans, item } => PlanBlock::Heading {
                level,
                cells: span_cells(&spans, true, false),
                blank_after: after[index],
                item: item.and_then(|level| owners[level]),
            },
            Block::Paragraph { lines, item } => PlanBlock::Paragraph {
                rows: lines
                    .iter()
                    .map(|row| span_cells(row, false, false))
                    .collect(),
                item: item.and_then(|level| owners[level]),
            },
            Block::Item {
                indent,
                marker,
                lines,
            } => {
                owners[indent] = Some((indent, marker, digits[index]));
                PlanBlock::Item {
                    indent,
                    marker,
                    digits: digits[index],
                    rows: lines
                        .iter()
                        .map(|row| span_cells(row, false, false))
                        .collect(),
                }
            }
            Block::Quote { lines, item } => {
                let kept = lines
                    .iter()
                    .rposition(|row| {
                        row.item.is_some() || row.heading.is_some() || !row.spans.is_empty()
                    })
                    .map_or(1, |last| last + 1);
                // A change of quote depth ends a numbered run.
                let digits = lines[..kept]
                    .chunk_by(|a, b| a.depth == b.depth)
                    .flat_map(|run| number_digits(run, |row| row.item));
                PlanBlock::Quote {
                    rows: lines[..kept]
                        .iter()
                        .zip(digits)
                        .map(|(row, digits)| PlanQuoteLine {
                            depth: row.depth,
                            item: row.item.map(|(indent, marker)| (indent, marker, digits)),
                            heading: row.heading,
                            cells: match row.heading {
                                Some(_) => span_cells(&row.spans, true, false),
                                None => span_cells(&row.spans, false, true),
                            },
                        })
                        .collect(),
                    blank_after: after[index],
                    item: item.and_then(|level| owners[level]),
                }
            }
            Block::Code { lang, lines, item } => PlanBlock::Code {
                lang,
                lines: lines.iter().map(|code| expand_tabs(code)).collect(),
                item: item.and_then(|level| owners[level]),
            },
            Block::Table {
                headers,
                aligns,
                rows,
                item,
            } => PlanBlock::Table {
                table: table_plan(&headers, aligns, &rows),
                item: item.and_then(|level| owners[level]),
            },
        })
        .collect()
}

/// A pipe table's cells, styled inline, and the raw text of its header.
fn table_plan(headers: &[String], aligns: Vec<Align>, rows: &[Vec<String>]) -> PlanTable {
    let inline = |text: &String| span_cells(&markdown::parse_inline(text), false, false);
    PlanTable {
        aligns,
        headers: headers.iter().map(inline).collect(),
        body: rows
            .iter()
            .map(|row| row.iter().map(inline).collect())
            .collect(),
        header_text: headers.join(" | "),
    }
}

impl Slot {
    /// A slot that holds no entry: the placeholder a real slot is built over.
    fn blank() -> Self {
        Self {
            entry: Entry::Notice(String::new()),
            rev: NO_REV,
            fold: TurnFold::Plain,
            stamp: 0,
            edit: 0,
            height: 0,
            rows: None,
            plan: None,
            splice: None,
            tick: 0,
        }
    }

    /// The slot for `entry`. A streaming reply that only grew past `previous`'s finished part
    /// keeps that part's plan, its painted rows and its text buffer, and paints the new finished
    /// blocks and the open tail; every other entry is planned and measured now and painted when a
    /// window draws it. A rebuild therefore costs the text that arrived since the last frame, not
    /// the whole reply: laying the reply out again per frame left the allocator holding hundreds of
    /// megabytes of freed-but-uncoalesced rows during a fast stream.
    fn new(
        entry: &Entry,
        rev: u64,
        fold: TurnFold,
        previous: Option<Slot>,
        look: &Look,
        expanded_thinking: bool,
        expanded_bodies: bool,
        width: u16,
    ) -> Self {
        let shown = effective_fold(fold, look, expanded_bodies);
        let (
            TurnFold::Plain,
            Entry::Assistant {
                text,
                streaming: true,
                time,
                interrupted: false,
            },
        ) = (shown, entry)
        else {
            // The plan is built only to measure the height and dropped again; `rows` rebuilds it
            // on the entry's first paint. Keeping one per entry held ~75 KB per entry for the
            // life of the process.
            let plan = Plan::of(entry);
            return Self {
                entry: entry.clone(),
                rev,
                fold,
                stamp: 0,
                edit: 0,
                height: entry_height(
                    entry,
                    plan.as_ref(),
                    look,
                    expanded_thinking,
                    expanded_bodies,
                    shown,
                    width,
                ),
                plan: None,
                rows: None,
                splice: None,
                tick: pending_secs(entry),
            };
        };
        let ink = assistant_ink(look);
        // The rows above the reply's finished part: the label.
        let head = 1;
        let mut splice = Splice {
            end: 0,
            blocks: 0,
            rows: Vec::new(),
        };
        let mut blocks: Vec<PlanBlock> = Vec::new();
        let mut painted: Option<Vec<Row>> = None;
        let mut reply = text.clone();
        let kept =
            previous.and_then(
                |slot| match (slot.entry, slot.splice, slot.plan, slot.rows) {
                    (
                        Entry::Assistant {
                            text: before,
                            streaming: true,
                            time: was,
                            ..
                        },
                        Some(kept),
                        Some(Plan::Markdown(blocks)),
                        rows,
                    ) if text.as_bytes().get(..kept.end) == before.as_bytes().get(..kept.end)
                        && was.as_deref() == time.as_deref() =>
                    {
                        Some((before, kept, blocks, rows))
                    }
                    _ => None,
                },
            );
        if let Some((mut before, kept, mut kept_blocks, rows)) = kept {
            kept_blocks.truncate(kept.blocks);
            blocks = kept_blocks;
            painted = rows.filter(|painted| painted.len() > kept.rows.len());
            if let Some(painted) = &mut painted {
                painted.truncate(head + kept.rows.len());
            }
            before.clear();
            before.push_str(text);
            reply = before;
            splice = kept;
        }
        let finished_before = splice.rows.len();
        let (cut, finished, tail) = streaming_markdown(&text[splice.end..]);
        if cut > 0 {
            splice
                .rows
                .extend(markdown_rows(&finished, look, ink, width, false));
            blocks.extend(finished);
            splice.blocks = blocks.len();
            splice.end += cut;
        }
        let tail_rows = markdown_rows(&tail, look, ink, width, true);
        let height = head + splice.rows.len() + tail_rows.len();
        let mut rows = match painted {
            Some(rows) => rows,
            None => {
                let mut rows = vec![label_row(
                    look,
                    ink.label,
                    &look.theme.assistant_name,
                    time.as_deref(),
                )];
                rows.extend(splice.rows[..finished_before].iter().cloned());
                rows
            }
        };
        rows.extend(splice.rows[finished_before..].iter().cloned());
        rows.extend(tail_rows);
        blocks.extend(tail);
        Self {
            entry: Entry::Assistant {
                text: reply,
                streaming: true,
                time: time.clone(),
                interrupted: false,
            },
            rev,
            fold,
            stamp: 0,
            edit: 0,
            plan: Some(Plan::Markdown(blocks)),
            height,
            rows: Some(rows),
            splice: Some(splice),
            tick: 0,
        }
    }

    /// The entry's rows at this layout, built the first time they are asked for. The plan is
    /// built with them, so an entry that has never been painted costs its text and its height,
    /// not its plan.
    fn rows(
        &mut self,
        look: &Look,
        user_name: &str,
        expanded_thinking: bool,
        expanded_bodies: bool,
        width: u16,
    ) -> &mut Vec<Row> {
        if self.plan.is_none() {
            self.plan = Plan::of(&self.entry);
        }
        let shown = effective_fold(self.fold, look, expanded_bodies);
        self.rows.get_or_insert_with(|| {
            entry_block(
                &self.entry,
                self.plan.as_ref(),
                look,
                user_name,
                expanded_thinking,
                expanded_bodies,
                shown,
                width,
            )
        })
    }

    /// Measures the slot again for a new layout. A kept plan is width-free and reused; a dropped
    /// one is built again for the measurement alone. The rows and finished blocks were built at
    /// the old width, so they are dropped and built again when a window draws them.
    fn restyle(&mut self, look: &Look, expanded_thinking: bool, expanded_bodies: bool, width: u16) {
        let shown = effective_fold(self.fold, look, expanded_bodies);
        self.height = match &self.plan {
            Some(plan) => entry_height(
                &self.entry,
                Some(plan),
                look,
                expanded_thinking,
                expanded_bodies,
                shown,
                width,
            ),
            None => {
                let plan = Plan::of(&self.entry);
                entry_height(
                    &self.entry,
                    plan.as_ref(),
                    look,
                    expanded_thinking,
                    expanded_bodies,
                    shown,
                    width,
                )
            }
        };
        self.rows = None;
        self.splice = None;
    }
}

/// A finished diagram's cut lines, keyed by source, column width, code room and ellipsis.
type DiagramCache = std::collections::HashMap<(String, usize, usize, String), Vec<String>>;

thread_local! {
    /// One block cache per view, so two chats on one thread keep their own layout.
    static BLOCKS: std::cell::RefCell<std::collections::HashMap<u64, BlockCache>> =
        std::cell::RefCell::default();
    /// The view whose transcript is being laid out, so `diagram_lines` caches under it.
    static CURRENT_VIEW: std::cell::Cell<u64> =
        std::cell::Cell::new(super::screen::MAIN_VIEW);
    /// Finished mermaid diagrams, one cache per view. See `diagram_lines`.
    static DIAGRAM_CACHE: std::cell::RefCell<std::collections::HashMap<u64, DiagramCache>> =
        std::cell::RefCell::default();
}

/// The path `FRANK_MERMAID_RENDER_LOG` names, read once. Each real `mermaid::render` call appends a
/// `render` line to it, so a test can count renders.
static RENDER_LOG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// The transcript rows inside a scroll window, and where each one's text sits.
pub struct Window {
    /// The transcript row painted first.
    pub top: usize,
    pub lines: Vec<Line<'static>>,
    pub maps: Vec<RowMap>,
    /// The OSC 8 links of each row in `lines`.
    pub links: Vec<Vec<LinkRun>>,
    /// The click target of each row in `lines`.
    pub targets: Vec<Option<std::sync::Arc<str>>>,
    /// The entries that show in the window, oldest first.
    pub spans: Vec<EntrySpan>,
    /// Names the row layout the rows came from, for `Selection::generation`.
    pub generation: u64,
    /// The transcript row each entry's first row sits at, parallel to the entries `window` held.
    pub tops: Vec<usize>,
}

/// The rows of one entry that show in a [`Window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntrySpan {
    /// Index into the entries slice given to `window`.
    pub entry: usize,
    /// Index into `Window::lines` of the entry's first visible row.
    pub first: usize,
    /// How many of the entry's rows show.
    pub rows: usize,
    /// Whether the entry's own first row is `first`, not scrolled off above the window.
    pub head: bool,
}

/// Brings the cache up to `entries` for one width, expansion and look. An entry keeps its place
/// across a layout change and is measured again for the new layout; it is read again only when
/// it changed. `revs` names each entry's state: an entry whose rev matches its slot's is unchanged.
/// When `revs` does not cover `entries`, the entries are compared instead, so a caller that
/// passes no revs cannot skip a change.
fn sync(
    view: u64,
    cache: &mut BlockCache,
    entries: &[Entry],
    revs: &[u64],
    folds: &[TurnFold],
    look: &Look,
    layout: Layout,
    leading: bool,
    user_label: UserLabel<'_>,
) {
    CURRENT_VIEW.with(|current| current.set(view));
    let label = user_label.map(|(at, name)| (at, name.to_owned()));
    let same_key = cache.key.as_ref().is_some_and(|(lay, lead, cached, l)| {
        *lay == layout && *lead == leading && *cached == label && l == look
    });
    cache.slots.truncate(entries.len());
    if !same_key {
        cache.key = Some((layout, leading, label, look.clone()));
        cache.generation += 1;
        DIAGRAM_CACHE.with(|diagrams| {
            diagrams.borrow_mut().remove(&view);
        });
        for slot in &mut cache.slots {
            slot.restyle(look, layout.expanded_thinking, layout.expanded_bodies, layout.width);
        }
    }
    let by_rev = revs.len() == entries.len();
    let by_fold = folds.len() == entries.len();
    for (index, entry) in entries.iter().enumerate() {
        let rev = by_rev.then(|| revs[index]);
        let fold = if by_fold { folds[index] } else { TurnFold::Plain };
        match cache.slots.get_mut(index) {
            Some(slot) if same_entry(slot, entry, rev) && slot.fold == fold => {
                let secs = pending_secs(entry);
                if secs != slot.tick {
                    slot.rows = None;
                    slot.tick = secs;
                    cache.edits += 1;
                    slot.stamp = cache.edits;
                }
            }
            Some(slot) => {
                let previous = std::mem::replace(slot, Slot::blank());
                *slot = Slot::new(
                    entry,
                    rev.unwrap_or(NO_REV),
                    fold,
                    Some(previous),
                    look,
                    layout.expanded_thinking,
                    layout.expanded_bodies,
                    layout.width,
                );
                cache.edits += 1;
                slot.stamp = cache.edits;
                slot.edit = cache.edits;
            }
            None => {
                let mut slot = Slot::new(
                    entry,
                    rev.unwrap_or(NO_REV),
                    fold,
                    None,
                    look,
                    layout.expanded_thinking,
                    layout.expanded_bodies,
                    layout.width,
                );
                cache.edits += 1;
                slot.stamp = cache.edits;
                slot.edit = cache.edits;
                cache.slots.push(slot);
            }
        }
    }
    for &index in &cache.pinned {
        if let Some(slot) = cache.slots.get_mut(index) {
            slot.height = 0;
        }
    }
}

/// Whether `slot` still holds `entry`: by its rev when the caller gave one, else by comparing the
/// entries.
fn same_entry(slot: &Slot, entry: &Entry, rev: Option<u64>) -> bool {
    match rev {
        Some(rev) => slot.rev == rev,
        None => slot.entry == *entry,
    }
}

/// The transcript rows inside `scroll`'s window, the same rows `entry_lines`
/// would give. Every entry keeps its height, so the window is found without building any rows;
/// only the entries the window shows are built and cloned, so a frame costs the window, not the
/// session. Entries farther than `chat.transcriptKeepRows` rows outside the window also drop the
/// plan and rows a past frame built for them.
#[allow(clippy::too_many_arguments)]
pub fn window(
    view: u64,
    entries: &[Entry],
    revs: &[u64],
    folds: &[TurnFold],
    look: &Look,
    expanded_thinking: bool,
    expanded_bodies: bool,
    width: u16,
    scroll: &frank_tui::scroll::ScrollView,
    height: usize,
    startup: Option<StartupBlock<'_>>,
    user_label: UserLabel<'_>,
) -> Window {
    BLOCKS.with_borrow_mut(|blocks| {
        let cache = blocks.entry(view).or_default();
        sync(
            view,
            cache,
            entries,
            revs,
            folds,
            look,
            Layout {
                width,
                expanded_thinking,
                expanded_bodies,
            },
            startup.is_some(),
            user_label,
        );
        let block = startup_rows(startup, width, height, look.startup_lettering);
        let block_rows = block.len();
        let anchor = scroll.anchor();
        let (total, tops, found) = entry_tops(
            &cache.slots,
            look,
            block_rows,
            anchor.map(|anchor| anchor.rev),
            &cache.stats,
        );
        // A detached view follows its top row's entry to wherever the rows above now put it. The
        // entry is the one with the anchor's rev, else (it changed in place) the one at its index.
        if let Some(anchor) = anchor {
            let same = |at: usize| {
                cache
                    .slots
                    .get(at)
                    .is_some_and(|slot| slot.rev == anchor.rev)
            };
            let item = if same(anchor.item) {
                Some(anchor.item)
            } else {
                found.or((anchor.item < cache.slots.len()).then_some(anchor.item))
            };
            if let Some(item) = item {
                let slot = &mut cache.slots[item];
                let size = slot.height;
                let mut row = anchor.row;
                // Another width wraps the text anew, so the row is found again by its text.
                if anchor.width != width
                    && size > 0
                    && let Some(place) = anchor.text
                {
                    let rows = slot.rows(
                        look,
                        user_name(user_label, item, look),
                        expanded_thinking,
                        expanded_bodies,
                        width,
                    );
                    row = placed_row(&rows, place).unwrap_or(row);
                }
                scroll.reanchor(if anchor.gap > 0 {
                    tops[item].saturating_sub(anchor.gap)
                } else {
                    tops[item] + row.min(size.saturating_sub(1))
                });
            }
        }
        let range = scroll.visible(total, height);
        let mut lines = Vec::with_capacity(range.len());
        let mut maps = Vec::with_capacity(range.len());
        let mut links = Vec::with_capacity(range.len());
        let mut targets = Vec::with_capacity(range.len());
        let mut spans = Vec::new();
        // The startup block is leading rows, so every entry row sits below it.
        for (index, line) in block.into_iter().enumerate() {
            if range.contains(&index) {
                lines.push(line);
                maps.push(RowMap::SKIP);
                links.push(Vec::new());
                targets.push(None);
            }
        }
        let mut row = block_rows;
        let mut prev = None;
        let stats = &cache.stats;
        for (entry, slot) in cache.slots.iter_mut().enumerate() {
            let size = slot.height;
            if size == 0 {
                continue;
            }
            let kind = gap_kind(&slot.entry, slot.height);
            let gap = gap_rows(look, row > 0, prev, kind);
            prev = Some(kind);
            // Every gap row under the startup block is not a transcript row.
            let under_block = row == block_rows && block_rows > 0;
            for blank in row..row + gap {
                if range.contains(&blank) {
                    lines.push(Line::default());
                    maps.push(if under_block {
                        RowMap::SKIP
                    } else {
                        RowMap::BLANK
                    });
                    links.push(Vec::new());
                    targets.push(None);
                }
            }
            row += gap;
            if row >= range.end {
                break;
            }
            let end = row + size;
            if end > range.start {
                let lo = range.start.saturating_sub(row);
                let hi = (range.end - row).min(size);
                let block = slot.rows(
                    look,
                    user_name(user_label, entry, look),
                    expanded_thinking,
                    expanded_bodies,
                    width,
                );
                spans.push(EntrySpan {
                    entry,
                    first: lines.len(),
                    rows: hi - lo,
                    head: lo == 0,
                });
                for painted in &block[lo..hi] {
                    lines.push(painted.line.clone());
                    maps.push(painted.map);
                    links.push(painted.links.clone());
                    targets.push(painted.target.clone());
                }
            }
            row = end;
            if let Some(line) = stats_of(stats, entry) {
                if range.contains(&row) {
                    lines.push(line.clone());
                    maps.push(RowMap::SKIP);
                    links.push(Vec::new());
                    targets.push(None);
                }
                row += 1;
            }
        }
        if height > 0 {
            let top = spans
                .first()
                .filter(|_| !scroll.is_following() && range.start >= block_rows);
            scroll.hold(top.map(|span| {
                let slot = &cache.slots[span.entry];
                let gap = tops[span.entry].saturating_sub(range.start);
                let row = range.start.saturating_sub(tops[span.entry]);
                let text = slot.rows.as_ref().filter(|_| gap == 0).and_then(|rows| {
                    // Counting the text above the row walks the whole entry, so the last
                    // answer is kept while the rows and the row are the same.
                    let key = (cache.generation, slot.stamp, row);
                    match cache.placed {
                        Some((placed, place)) if placed == key => place,
                        _ => {
                            // The place this entry was already held at stays while it still
                            // names the top row. A place taken from the row another width
                            // found would name that row's first character, which creeps up
                            // on every resize.
                            let rows = &rows[..];
                            let place = anchor
                                .filter(|anchor| anchor.rev == slot.rev)
                                .and_then(|anchor| anchor.text)
                                .filter(|&kept| placed_row(rows, kept) == Some(row))
                                .or_else(|| text_place(rows, row));
                            cache.placed = Some((key, place));
                            place
                        }
                    }
                });
                Anchor {
                    item: span.entry,
                    rev: slot.rev,
                    gap,
                    row,
                    width,
                    text,
                }
            }));
        }
        // Slots outside the kept neighbourhood drop their plan and rows again, so a long session
        // holds full plans only near the painted window (`chat.transcriptKeepRows` rows on each
        // side). Heights stay, so scrolling and the scrollbar do not move; a dropped entry rebuilds
        // its plan and rows on the frame that paints it again. A streaming reply's slot keeps its
        // plan: its splice continues from it. A keep of 0 keeps every built plan and row — the
        // setting's off value.
        if look.transcript_keep_rows > 0 {
            let lo = range.start.saturating_sub(look.transcript_keep_rows);
            let hi = range.end + look.transcript_keep_rows;
            let mut gaps = vec![0usize; cache.slots.len()];
            let mut next = None;
            for (index, slot) in cache.slots.iter().enumerate().rev() {
                if slot.height == 0 {
                    continue;
                }
                let kind = gap_kind(&slot.entry, slot.height);
                gaps[index] = gap_rows(look, true, Some(kind), next.unwrap_or(kind));
                next = Some(kind);
            }
            let mut row = block_rows;
            for (index, (slot, gap)) in cache.slots.iter_mut().zip(gaps).enumerate() {
                if slot.height == 0 {
                    continue;
                }
                let stat = usize::from(stats_of(&cache.stats, index).is_some());
                let end = row + slot.height + stat + gap;
                if slot.splice.is_none() && (end <= lo || row >= hi) {
                    slot.plan = None;
                    slot.rows = None;
                }
                row = end;
            }
        }
        Window {
            top: range.start,
            lines,
            maps,
            links,
            targets,
            spans,
            generation: cache.generation,
            tops,
        }
    })
}

/// Names the entries of `view` that are drawn outside its transcript. They take no rows in it until a later call leaves
/// them out. A change moves the rows under them, so it starts a new generation and a selection taken before it is void.
pub(super) fn pin(view: u64, pinned: &[usize]) {
    BLOCKS.with_borrow_mut(|blocks| {
        let cache = blocks.entry(view).or_default();
        if cache.pinned == pinned {
            return;
        }
        for index in &cache.pinned {
            if let Some(slot) = cache.slots.get_mut(*index) {
                // Measured again by the next `sync`: a blank slot matches no entry.
                *slot = Slot::blank();
            }
        }
        cache.pinned = pinned.to_vec();
        cache.generation += 1;
    });
}

/// Names the stats rows of `view`'s closed turns, sorted by closing entry. A stats row is a row of
/// its entry, so a change to them starts a new generation the way `pin` does.
pub(super) fn set_stats(view: u64, stats: Vec<(usize, Line<'static>)>) {
    BLOCKS.with_borrow_mut(|blocks| {
        let cache = blocks.entry(view).or_default();
        if cache.stats == stats {
            return;
        }
        cache.stats = stats;
        cache.generation += 1;
    });
}

/// Whether the last frame of `view` was painted with a scrollbar; `None` before its first frame.
pub(super) fn settled_bar(view: u64) -> Option<bool> {
    BLOCKS.with_borrow(|blocks| Some(blocks.get(&view)?.settled?.bar))
}

/// Whether the layout of `view`, with `rows` just recorded, is still the one the last frame
/// settled on.
pub(super) fn still_settled(view: u64, rows: (usize, usize)) -> bool {
    BLOCKS.with_borrow(|blocks| {
        blocks.get(&view).is_some_and(|cache| {
            cache
                .settled
                .is_some_and(|last| last.generation == cache.generation && last.rows == rows)
        })
    })
}

/// Keeps the scrollbar answer a frame of `view` was painted with, and what its layout came from.
pub(super) fn settle(view: u64, bar: bool, rows: (usize, usize)) {
    BLOCKS.with_borrow_mut(|blocks| {
        let cache = blocks.entry(view).or_default();
        cache.settled = Some(Settled {
            bar,
            generation: cache.generation,
            rows,
        });
    });
}

/// The rows that move entry `anchor` of `view` down when the next frame pins only `pinned`: those of each card that
/// leaves the strip above it, measured from `entries` at the last frame's layout. 0 when no card returns above it.
pub fn rows_returning(view: u64, entries: &[Entry], pinned: &[usize], anchor: usize) -> usize {
    BLOCKS.with_borrow(|blocks| {
        let Some(cache) = blocks.get(&view) else {
            return 0;
        };
        let returns = |index: usize| {
            index <= anchor && cache.pinned.contains(&index) && !pinned.contains(&index)
        };
        let Some((layout, _, _, look)) = cache
            .key
            .as_ref()
            .filter(|_| cache.pinned.iter().any(|&index| returns(index)))
        else {
            return 0;
        };
        // The anchor's first row, with the returning cards in place or not.
        let first_row = |returned: bool| {
            let mut row = 0;
            let mut prev = None;
            for (index, slot) in cache.slots.iter().enumerate().take(anchor.saturating_add(1)) {
                // A pinned entry is a tool card, so it has no plan.
                let height = if returned && returns(index) {
                    entries.get(index).map_or(0, |entry| {
                        entry_height(
                            entry,
                            None,
                            look,
                            layout.expanded_thinking,
                            layout.expanded_bodies,
                            effective_fold(slot.fold, look, layout.expanded_bodies),
                            layout.width,
                        )
                    })
                } else {
                    slot.height
                };
                if height == 0 {
                    continue;
                }
                let kind = gap_kind(&slot.entry, height);
                row += gap_rows(look, prev.is_some(), prev, kind);
                if index == anchor {
                    break;
                }
                row += height;
                prev = Some(kind);
            }
            row
        };
        first_row(true).saturating_sub(first_row(false))
    })
}

/// The stats row of the closing entry `entry`, when a closed turn sits on it.
fn stats_of<'a>(stats: &'a [(usize, Line<'static>)], entry: usize) -> Option<&'a Line<'static>> {
    stats
        .binary_search_by_key(&entry, |(at, _)| *at)
        .ok()
        .map(|at| &stats[at].1)
}

/// The transcript's row total, and the row each entry's first row sits at. An entry with no rows
/// sits where the rows above it end, and a closing entry's stats row follows its rows. Also the
/// first entry whose slot holds `rev`.
fn entry_tops(
    slots: &[Slot],
    look: &Look,
    block_rows: usize,
    rev: Option<u64>,
    stats: &[(usize, Line<'static>)],
) -> (usize, Vec<usize>, Option<usize>) {
    let mut total = block_rows;
    let mut prev = None;
    let mut found = None;
    let mut tops = Vec::with_capacity(slots.len());
    for (index, slot) in slots.iter().enumerate() {
        if found.is_none() && rev == Some(slot.rev) {
            found = Some(index);
        }
        if slot.height == 0 {
            tops.push(total);
            continue;
        }
        let kind = gap_kind(&slot.entry, slot.height);
        total += gap_rows(look, prev.is_some() || block_rows > 0, prev, kind);
        tops.push(total);
        total += slot.height;
        total += usize::from(stats_of(stats, index).is_some());
        prev = Some(kind);
    }
    (total, tops, found)
}

/// Where row `at` of an entry's `rows` sits in its text: the rows of chrome from `at` to the next
/// text row, that row's logical line, and the characters of the line above it. Wrapping at
/// another width keeps all three. A table row is one logical line however many rows it paints.
/// `None` when only chrome is left.
fn text_place(rows: &[Row], at: usize) -> Option<(usize, usize, usize)> {
    let (mut line, mut chars) = (0, 0);
    for (index, row) in rows.iter().enumerate() {
        if row.map.join == Join::Skip {
            continue;
        }
        if row.map.join == Join::Line && !row.continued {
            line += 1;
            chars = 0;
        }
        if index >= at {
            return Some((index - at, line, chars));
        }
        chars += text_len(&row.line, row.map);
    }
    None
}

/// The row of `rows` that is at the `text_place` given.
fn placed_row(rows: &[Row], (chrome, line, chars): (usize, usize, usize)) -> Option<usize> {
    let (mut at_line, mut at_chars, mut found) = (0, 0, None);
    for (index, row) in rows.iter().enumerate() {
        if row.map.join == Join::Skip {
            continue;
        }
        if row.map.join == Join::Line && !row.continued {
            at_line += 1;
            at_chars = 0;
        }
        if at_line > line {
            break;
        }
        if at_line == line && at_chars <= chars {
            found = Some(index);
        }
        at_chars += text_len(&row.line, row.map);
    }
    found.map(|index| index.saturating_sub(chrome))
}

/// The text `selection` covers, while it is still on what it was made on. Its points are
/// transcript rows, so when rows above or inside it moved or changed, a new generation starts,
/// which voids it. A running card's clock is not such a change: the selection keeps its cells and
/// takes the text now in them. Only the entries the selection covers are built, and only when the
/// selection or one of them moved or changed since the last check.
fn held_text<'c>(
    cache: &'c mut BlockCache,
    look: &Look,
    layout: Layout,
    startup: Option<StartupBlock<'_>>,
    height: usize,
    tops: &[usize],
    user_label: UserLabel<'_>,
    selection: &Selection,
) -> Option<&'c str> {
    if cache.generation != selection.generation {
        return None;
    }
    let (first, last) = selection.ordered();
    let from = tops
        .partition_point(|top| *top <= first.row)
        .saturating_sub(1);
    let to = tops.partition_point(|top| *top <= last.row);
    let covered = &tops[from..to];
    let stamp = cache
        .slots
        .iter()
        .take(to)
        .skip(from)
        .map(|slot| slot.stamp)
        .max()
        .unwrap_or(0);
    if cache.held.as_ref().is_some_and(|held| {
        held.selection == *selection
            && held.from == from
            && held.tops == covered
            && held.stamp == stamp
    }) {
        return cache.held.as_ref().map(|held| held.text.as_str());
    }
    for (index, slot) in cache.slots.iter_mut().enumerate().take(to).skip(from) {
        if slot.height > 0 {
            slot.rows(
                look,
                user_name(user_label, index, look),
                layout.expanded_thinking,
                layout.expanded_bodies,
                layout.width,
            );
        }
    }
    // The entry at or above a row, counted from 1 (0: none), and the row's place in it.
    let place = |tops: &[usize], row: usize| {
        let entry = tops.partition_point(|top| *top <= row);
        (entry, row - entry.checked_sub(1).map_or(0, |at| tops[at]))
    };
    let first_entry = cache
        .slots
        .iter()
        .position(|slot| slot.height > 0)
        .map(|at| tops[at]);
    let block = startup_rows(startup, layout.width, height, look.startup_lettering);
    let blank = Line::default();
    let slots = &cache.slots;
    let stats = &cache.stats;
    let row_at = |row: usize| {
        let (entry, at) = place(tops, row);
        // A closing entry's stats row sits just past its rows and copies as nothing.
        if entry
            .checked_sub(1)
            .is_some_and(|index| at == slots[index].height && stats_of(stats, index).is_some())
        {
            return (&blank, RowMap::SKIP);
        }
        let painted = entry
            .checked_sub(1)
            .and_then(|index| slots[index].rows.as_ref())
            .and_then(|rows| rows.get(at));
        if let Some(painted) = painted {
            return (&painted.line, painted.map);
        }
        match block.get(row) {
            Some(line) => (line, RowMap::SKIP),
            // Every gap row under the startup block is not a transcript row.
            None if !block.is_empty() && first_entry.is_some_and(|top| row < top) => {
                (&blank, RowMap::SKIP)
            }
            None => (&blank, RowMap::BLANK),
        }
    };
    let text = copy_text((first.row..=last.row).map(row_at), selection);
    let anchor = selection.anchor;
    let at = place(tops, anchor.row);
    let (line, map) = row_at(anchor.row);
    let lead = slice(
        line,
        map,
        usize::from(map.start),
        usize::from(anchor.col.min(map.end)),
    );
    let moved = match cache.held.as_ref().filter(|held| {
        held.selection.generation == selection.generation && held.selection.anchor == anchor
    }) {
        Some(held) => {
            // The rows of an entry not edited since then differ only by a running card's
            // clock, which keeps them where they are. The startup block has no slot.
            let kept = |slot: &Slot| slot.edit <= held.seen;
            let anchor_kept = at.0.checked_sub(1).is_some_and(|index| kept(&slots[index]));
            held.place != at
                || (held.lead != lead && !anchor_kept)
                || (held.selection.head == selection.head
                    && held.text != text
                    && !(first.row >= block.len() && slots[from..to].iter().all(kept)))
        }
        // First sight: the press landed on the rows of the last paint.
        None => !cache.shown.is_empty() && place(&cache.shown, anchor.row) != at,
    };
    if moved {
        cache.generation += 1;
        cache.held = None;
        return None;
    }
    let held = cache.held.insert(Held {
        selection: *selection,
        from,
        tops: covered.to_vec(),
        stamp,
        seen: cache.edits,
        place: at,
        lead,
        text,
    });
    Some(&held.text)
}

/// Checks `selection` against the frame `window` just laid out, whose entry tops are `tops`, and
/// returns the generation a selection must carry to still be painted and copied.
pub(super) fn hold_selection(
    view: u64,
    look: &Look,
    startup: Option<StartupBlock<'_>>,
    height: usize,
    user_label: UserLabel<'_>,
    tops: &[usize],
    selection: Option<&Selection>,
) -> u64 {
    BLOCKS.with_borrow_mut(|blocks| {
        let cache = blocks.entry(view).or_default();
        match (selection, cache.key.as_ref().map(|key| key.0)) {
            (Some(selection), Some(layout)) => {
                held_text(
                    cache, look, layout, startup, height, tops, user_label, selection,
                );
            }
            _ => cache.held = None,
        }
        cache.shown.clear();
        cache.shown.extend_from_slice(tops);
        cache.generation
    })
}

/// Frees the transcript cache and finished diagrams of `view`.
pub fn drop_view(view: u64) {
    BLOCKS.with_borrow_mut(|blocks| {
        blocks.remove(&view);
    });
    DIAGRAM_CACHE.with(|diagrams| {
        diagrams.borrow_mut().remove(&view);
    });
}

/// The startup wordmark's rows for an area `width` cells wide and `rows` rows tall, which lead the
/// transcript. Empty when no block is shown. `window` and `selection_text` both lay out through
/// this, so their rows agree.
fn startup_rows(
    startup: Option<StartupBlock<'_>>,
    width: u16,
    rows: usize,
    lettering: frank_tui::wordmark::Lettering,
) -> Vec<Line<'static>> {
    startup
        .map(|b| lettering.lines(width, rows, &b.header, &b.palette))
        .unwrap_or_default()
}

/// The text `selection` covers in the transcript laid out for `width`, `expanded`, `look`,
/// `height` and `startup`. Only the slots the selection's rows cover are built, so a copy costs the
/// selection, not the session. `None` when the selection was taken in another layout, or when the
/// rows it was made on have since moved or changed.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub fn selection_text(
    view: u64,
    entries: &[Entry],
    revs: &[u64],
    folds: &[TurnFold],
    look: &Look,
    layout: Layout,
    startup: Option<StartupBlock<'_>>,
    height: usize,
    user_label: UserLabel<'_>,
    selection: &Selection,
) -> Option<String> {
    BLOCKS.with_borrow_mut(|blocks| {
        let cache = blocks.entry(view).or_default();
        sync(
            view,
            cache,
            entries,
            revs,
            folds,
            look,
            layout,
            startup.is_some(),
            user_label,
        );
        let block_rows = startup_rows(startup, layout.width, height, look.startup_lettering).len();
        let (_, tops, _) = entry_tops(&cache.slots, look, block_rows, None, &cache.stats);
        held_text(
            cache, look, layout, startup, height, &tops, user_label, selection,
        )
        .map(str::to_owned)
    })
}

/// The name a user block at `index` draws: the lane view's label on the entry it is set on, else
/// the theme's `userName`.
fn user_name<'a>(label: UserLabel<'a>, index: usize, look: &'a Look) -> &'a str {
    match label {
        Some((at, name)) if at == index => name,
        _ => &look.theme.user_name,
    }
}

/// The fold a row draws under at this look. Only classic folds a turn, and only while its bodies
/// are folded: the redesign and an expanded transcript draw every row as they always did.
fn effective_fold(fold: TurnFold, look: &Look, expanded_bodies: bool) -> TurnFold {
    if look.redesign || expanded_bodies {
        TurnFold::Plain
    } else {
        fold
    }
}

/// One-line opener for a reminder without a card. Cut the headline before the hint or count.
fn fold_row_text(entry: &Entry, look: &Look, width: u16, count: &str) -> String {
    let key = &look.expand_key_label;
    // A hand-over's row is its own words alone.
    let hint = if key.is_empty() || matches!(entry, Entry::Handover { .. }) {
        String::new()
    } else {
        format!("({key}: Expand)")
    };
    let headline: Cow<str> = match entry {
        Entry::Tool(card) => {
            let args = one_line(&card.args);
            if args.is_empty() {
                Cow::Borrowed(card.name.as_str())
            } else {
                Cow::Owned(format!("{} {args}", card.name))
            }
        }
        Entry::Interrupt { head, closed, .. } => Cow::Borrowed(closed.as_deref().unwrap_or(head)),
        Entry::Handover { head, .. } => Cow::Borrowed(head.as_str()),
        Entry::Message(_) | Entry::Pointers(_) => unreachable!("drawn as cards"),
        Entry::User { text, .. }
        | Entry::Assistant { text, .. }
        | Entry::Thinking { text, .. }
        | Entry::Error { text, .. }
        | Entry::Notice(text) => Cow::Borrowed(text.as_str()),
        Entry::AgentNotes(notes) => notes.first().map_or(Cow::Borrowed(""), |note| {
            Cow::Owned(format!("{} to {}: {}", note.from, note.to, note.text))
        }),
    };
    let headline = headline.trim().lines().next().unwrap_or("");
    let left = if hint.is_empty() {
        String::new()
    } else if headline.is_empty() {
        hint.clone()
    } else {
        format!("{hint} · ")
    };
    let right = if count.is_empty() {
        String::new()
    } else if headline.is_empty() && hint.is_empty() {
        count.to_owned()
    } else {
        format!(" · {count}")
    };
    let text = format!("{left}{headline}{right}");
    let room = usize::from(width)
        .saturating_sub(visible_width(&look.theme.notice_lead))
        .max(1);
    if visible_width(&text) <= room || headline.is_empty() {
        return truncate_plain(&text, room, &look.theme.ellipsis);
    }
    let fixed = visible_width(&left) + visible_width(&right);
    let Some(head_room) = room.checked_sub(fixed) else {
        return truncate_plain(&text, room, &look.theme.ellipsis);
    };
    if head_room == 0 {
        return truncate_plain(&text, room, &look.theme.ellipsis);
    }
    format!(
        "{left}{}{right}",
        truncate_plain(headline, head_room, &look.theme.ellipsis)
    )
}

/// Columns the ratatui painter draws `text` in: per-grapheme `CellWidth`, dropping control
/// characters the way `Span::styled_graphemes` does.
pub(super) fn painted_width(text: &str) -> usize {
    text.graphemes(true)
        .map(|g| {
            if g.contains(char::is_control) {
                0
            } else {
                usize::from(g.cell_width())
            }
        })
        .sum()
}

/// Painted columns of every span in `line`, summed as `Paragraph` lays them out.
fn painted_line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| painted_width(&span.content))
        .sum()
}

/// Truncate plain text to `max_width` painted cells, ending in `ellipsis` when cut. Strips
/// terminal sequences first, measures by per-grapheme `CellWidth` (the metric `Paragraph` paints
/// with) and never splits a grapheme.
pub(super) fn truncate_painted(text: &str, max_width: usize, ellipsis: &str) -> String {
    let stripped = strip_terminal_sequences(text);
    let text = stripped.as_str();
    if painted_width(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis_w = painted_width(ellipsis);
    if ellipsis_w > max_width {
        return String::new();
    }
    let room = max_width - ellipsis_w;
    let mut out = String::new();
    let mut width = 0;
    for g in text.graphemes(true) {
        let w = if g.contains(char::is_control) {
            0
        } else {
            usize::from(g.cell_width())
        };
        if width + w > room {
            break;
        }
        out.push_str(g);
        width += w;
    }
    out.push_str(ellipsis);
    out
}

/// The one-row stand-in for a running tool when a classic harness fold replaces or hides its
/// row (`Member` or `Opener`). A `Plain` fold draws the normal card as before.
fn pending_tool_row(card: &ToolCard, look: &Look, width: u16, count: &str) -> Row {
    let glyph = look.theme.pending_glyph.chars().next().unwrap_or(' ');
    let args = one_line(&card.args);
    let tail = one_line(&live_note(card, look));
    let width = usize::from(width);
    if count.is_empty() {
        return fold_row(
            look,
            glyph,
            look.theme.tool_pending,
            &kind_label(&card.name),
            &args,
            &tail,
            None,
            width,
        );
    }
    let suffix = truncate_painted(&format!(" · {count}"), width, &look.theme.ellipsis);
    let suffix_w = painted_width(&suffix);
    // Reserve the suffix's painted width ahead of fold_row, which always paints at least its glyph
    // and space. Drop that prefix only when fold_row's minimum still pushes past width.
    let room = width.saturating_sub(suffix_w);
    let mut row = fold_row(
        look,
        glyph,
        look.theme.tool_pending,
        &kind_label(&card.name),
        &args,
        &tail,
        None,
        room,
    );
    if painted_line_width(&row.line) + suffix_w > width {
        row = Row::text(Line::default(), 0, Join::Line);
    }
    if !suffix.is_empty() {
        row.line
            .spans
            .push(Span::styled(suffix, fg(look.theme.tool_more)));
    }
    row
}

/// Four rows less the header and a more row (message) or bottom edge (job).
pub(super) const RESULT_BODY_ROWS: usize = 2;

/// A result keeps its own card even when it joins an earlier result's turn.
fn harness_block(entry: &Entry, fold: TurnFold, look: &Look, width: u16) -> Vec<Row> {
    let count = match fold {
        TurnFold::Opener { tools } if tools > 0 => {
            let template = if tools == 1 {
                &look.theme.fold_tools_one
            } else {
                &look.theme.fold_tools
            };
            one_line(&fill_template(template, &[("count", &tools.to_string())]))
        }
        _ => String::new(),
    };
    let suffix = if count.is_empty() {
        String::new()
    } else {
        format!(" · {count}")
    };
    match entry {
        Entry::Message(message) => message_block(message, look, false, width, Some(&suffix)),
        Entry::Pointers(rows) if !suffix.is_empty() && !rows.is_empty() => {
            let width_usize = usize::from(width);
            let suffix = truncate_painted(&suffix, width_usize, &look.theme.ellipsis);
            let suffix_w = painted_width(&suffix);
            let room = width_usize.saturating_sub(suffix_w) as u16;
            // A zero-column room would make pointer_block draw a one-column cut beside the suffix.
            let mut first = if room == 0 {
                vec![Row::text(Line::default(), 0, Join::Line)]
            } else {
                pointer_block(&rows[..1], look, room)
            };
            if let Some(row) = first.first_mut() {
                if painted_line_width(&row.line) + suffix_w > width_usize {
                    *row = Row::text(Line::default(), 0, Join::Line);
                }
                row.line
                    .spans
                    .push(Span::styled(suffix, fg(look.theme.tool_more)));
            }
            first.extend(pointer_block(&rows[1..], look, width));
            first
        }
        Entry::Pointers(rows) => pointer_block(rows, look, width),
        Entry::Tool(card) if matches!(card.body, CardBody::TodoReminder(_)) => {
            notice_block(&fold_row_text(entry, look, width, &count), look, width)
        }
        Entry::Tool(card) if card.status == ToolStatus::Pending => {
            vec![pending_tool_row(card, look, width, &count)]
        }
        Entry::Tool(card) if card.name == "background-job" || !count.is_empty() => {
            if super::rules_draw::hidden(card, look) {
                return Vec::new();
            }
            harness_card(card, look, width, &count)
        }
        Entry::Tool(card) => card_rows(card, look, false, width),
        Entry::User { .. } | Entry::Assistant { .. } | Entry::Thinking { .. }
            if fold == TurnFold::Member =>
        {
            Vec::new()
        }
        _ => notice_block(&fold_row_text(entry, look, width, &count), look, width),
    }
}

fn entry_block(
    entry: &Entry,
    plan: Option<&Plan>,
    look: &Look,
    user_name: &str,
    expanded_thinking: bool,
    expanded_bodies: bool,
    fold: TurnFold,
    width: u16,
) -> Vec<Row> {
    if let Entry::User { text, .. } = entry
        && let Some(body) = script_notice_body(text)
    {
        return notice_block(body, look, width);
    }
    if matches!(fold, TurnFold::Member | TurnFold::Opener { .. }) {
        return harness_block(entry, fold, look, width);
    }
    match (entry, plan) {
        (Entry::User { time, images, .. }, Some(Plan::Text(paragraphs))) => {
            let ink = Ink {
                label: look.theme.user_label,
                text: look.theme.body,
                code: look.theme.inline_code,
                text_style: Modifier::empty(),
            };
            let mut lines = vec![label_row(look, ink.label, user_name, Some(time.as_str()))];
            if look.redesign {
                lines.extend(user_bar_rows(paragraphs, look, ink, usize::from(width)));
            } else {
                lines.extend(body_rows(paragraphs, look, ink, width, false));
            }
            let text_rows = lines.len();
            lines.extend(image_rows(images, look, width));
            if let Some(bg) = look.user_bg {
                // The fill reaches the pane's right edge: a line style stops at its last span, so
                // each row is padded with blank cells that carry the fill. Image rows keep their
                // pixel colours; a fill there would paint over the thumbnail.
                let fill = Style::default().bg(Color::Indexed(bg));
                for row in &mut lines[..text_rows] {
                    row.line.style = row.line.style.patch(fill);
                    for span in &mut row.line.spans {
                        span.style = span.style.patch(fill);
                    }
                    let pad = usize::from(width).saturating_sub(row.line.width());
                    if pad > 0 {
                        row.line.spans.push(Span::styled(" ".repeat(pad), fill));
                    }
                }
            }
            lines
        }
        (
            Entry::Assistant {
                text,
                streaming,
                time,
                interrupted,
            },
            Some(Plan::Markdown(blocks)),
        ) => {
            let ink = assistant_ink(look);
            let mut lines = vec![label_row(
                look,
                ink.label,
                &look.theme.assistant_name,
                time.as_deref(),
            )];
            if !text.is_empty() || !*interrupted {
                if *streaming && !text.is_empty() {
                    let (_, finished, tail) = streaming_markdown(text);
                    if !finished.is_empty() {
                        lines.extend(markdown_rows(&finished, look, ink, width, false));
                    }
                    lines.extend(markdown_rows(&tail, look, ink, width, true));
                } else {
                    lines.extend(markdown_rows(blocks, look, ink, width, *streaming));
                }
            }
            if *interrupted {
                let ink = uniform(look.theme.interrupted_colour);
                if !text.is_empty() {
                    lines.push(gutter_row(look, ink.label));
                }
                lines.extend(body_rows(
                    &text_plan(&look.theme.interrupted_notice, false),
                    look,
                    ink,
                    width,
                    false,
                ));
            }
            lines
        }
        (Entry::Thinking { .. }, _) if look.hide_thinking => {
            if look.theme.thinking_hidden_label.is_empty() {
                Vec::new()
            } else {
                let ink = uniform(look.theme.thinking);
                body_rows(
                    &text_plan(&look.theme.thinking_hidden_label, false),
                    look,
                    ink,
                    width,
                    false,
                )
            }
        }
        (
            Entry::Thinking {
                streaming,
                seconds,
                tokens,
                cut: halted,
                ..
            },
            Some(Plan::Markdown(blocks)),
        ) => {
            let ink = uniform(look.theme.thinking);
            let mut lines = vec![label_row(look, ink.label, &look.theme.thinking_name, None)];
            if *streaming || *halted || expanded_thinking {
                lines.extend(markdown_rows(blocks, look, ink, width, false));
            } else {
                let label = match (look.redesign, *seconds, *tokens) {
                    (true, Some(secs), Some(tokens)) => {
                        super::footer_text::thinking_text(secs as f64, tokens)
                    }
                    _ => {
                        let timed = seconds.filter(|&s| s > 0);
                        let template = match timed {
                            Some(_) => &look.theme.thinking_timed_label,
                            None => &look.theme.thinking_collapsed_label,
                        };
                        drop_unbound(template, &[("key", &look.thinking_expand_key_label)])
                            .replace("{seconds}", &timed.unwrap_or_default().to_string())
                    }
                };
                let rail = gutter(look);
                let room = usize::from(width)
                    .saturating_sub(
                        visible_width(&rail) + visible_width(&look.theme.thinking_toggle) + 1,
                    )
                    .max(1);
                let text = if look.redesign {
                    format!(
                        "{rail}{} {}",
                        cut(
                            &label.replace("{key}", &look.thinking_expand_key_label),
                            room,
                            &look.theme.ellipsis,
                        ),
                        look.theme.thinking_toggle
                    )
                } else {
                    format!(
                        "{rail}{} {}",
                        look.theme.thinking_toggle,
                        thinking_label_fit(
                            &label,
                            &look.thinking_expand_key_label,
                            room,
                            &look.theme.ellipsis,
                        )
                    )
                };
                lines.push(Row::chrome(Line::from(Span::styled(
                    text,
                    fg(look.theme.thinking),
                ))));
            }
            lines
        }
        (Entry::Tool(card), None) => card_rows(card, look, expanded_bodies, width),
        (Entry::Error { text, count }, None) => {
            error_block(text, *count, look, expanded_bodies, width)
        }
        (Entry::Message(message), None) => message_block(message, look, expanded_bodies, width, None),
        (Entry::Pointers(rows), None) => pointer_block(rows, look, width),
        (Entry::AgentNotes(notes), None) => agent_notes_block(notes, look, expanded_bodies, width),
        (Entry::Notice(text), None) => notice_block(text, look, width),
        (Entry::Interrupt { closed: Some(_), .. }, None) if !expanded_bodies => {
            notice_block(&fold_row_text(entry, look, width, ""), look, width)
        }
        (Entry::Interrupt { head, body, .. }, None) => {
            notice_block(&interrupt_text(head, body, look, expanded_bodies), look, width)
        }
        (Entry::Handover { more, waits, full, .. }, _) if !expanded_bodies || full.is_empty() => {
            let count = if *more == 0 {
                String::new()
            } else {
                format!("{more} more")
            };
            let color = if *waits {
                look.theme.body
            } else {
                look.theme.notice
            };
            painted_notice(&fold_row_text(entry, look, width, &count), color, look, width)
        }
        (Entry::Handover { .. }, Some(Plan::Markdown(blocks))) => {
            markdown_rows(blocks, look, assistant_ink(look), width, false)
        }
        _ => unreachable!("an entry's plan is the one `Plan::of` gives its kind"),
    }
}

/// A classic thinking label or an error fold row cut to `room`, from its `template` with `{key}`
/// still unfilled. The expand key, at the last `{key}` slot, and what follows it stay whole, so the
/// hint survives a narrow pane; the stem before it takes the cut. A template with no slot, or one
/// too narrow to keep its hint, cuts as a whole. A cut that leaves no words draws one ellipsis; a
/// blank template draws nothing.
fn thinking_label_fit(template: &str, key: &str, room: usize, ellipsis: &str) -> String {
    let fill = |text: &str| text.replace("{key}", key);
    let label = fill(template);
    if label.trim().is_empty() {
        return String::new();
    }
    let wordless =
        |text: &str| text.replace(ellipsis, " ").chars().all(|c| c == '…' || c.is_whitespace());
    let whole = || {
        let text = cut(&label, room, ellipsis);
        if visible_width(&label) > room && wordless(&text) {
            cut(ellipsis, room, "")
        } else {
            text
        }
    };
    match template.rfind("{key}") {
        Some(at) if !key.is_empty() => {
            let at = if template[..at].ends_with('(') {
                at - 1
            } else {
                at
            };
            let hint = fill(&template[at..]);
            let Some(stem_room) = room.checked_sub(visible_width(&hint)) else {
                return whole();
            };
            let head = fill(&template[..at]);
            let stem = cut(&head, stem_room, ellipsis);
            if visible_width(&head) <= stem_room || !wordless(&stem) {
                return format!("{stem}{hint}");
            }
            let mark = visible_width(ellipsis);
            if mark > stem_room {
                return hint;
            }
            let gap = if mark < stem_room { " " } else { "" };
            format!("{ellipsis}{gap}{hint}")
        }
        _ => whole(),
    }
}

/// A notice's rows: its text wrapped under the notice lead, every row in the notice style.
fn notice_block(text: &str, look: &Look, width: u16) -> Vec<Row> {
    painted_notice(text, look.theme.notice, look, width)
}

/// `notice_block`'s rows in `color`.
fn painted_notice(text: &str, colour: u8, look: &Look, width: u16) -> Vec<Row> {
    let hang = visible_width(&look.theme.notice_lead);
    let room = usize::from(width).saturating_sub(hang).max(1);
    let pieces = wrap_text_with_ansi(text, room);
    let joins = soft_joins(text, &pieces);
    let blank = " ".repeat(hang);
    pieces
        .into_iter()
        .zip(joins)
        .enumerate()
        .map(|(at, (row, join))| {
            let lead = if at == 0 {
                &look.theme.notice_lead
            } else {
                &blank
            };
            if row.is_empty() && at > 0 {
                return Row::text(Line::default(), 0, join);
            }
            Row::text(
                Line::from(Span::styled(format!("{lead}{row}"), fg(colour))),
                hang,
                join,
            )
        })
        .collect()
}

/// The rows `notice_block` gives for `text`, counted without building them.
fn notice_height(text: &str, look: &Look, width: u16) -> usize {
    let hang = visible_width(&look.theme.notice_lead);
    let room = usize::from(width).saturating_sub(hang).max(1);
    wrap_text_with_ansi(text, room).len()
}

/// The text a rule interrupt draws: its head, then either the expand hint (collapsed, with a body)
/// or the body lines below the head (expanded). The hint is the one `error_block` draws for its fold.
pub(super) fn interrupt_text(head: &str, body: &str, look: &Look, expanded: bool) -> String {
    if body.is_empty() {
        head.to_owned()
    } else if expanded {
        format!("{head}\n{body}")
    } else {
        let hidden = body.lines().count();
        let template = if hidden == 1 {
            &look.theme.more_line_one
        } else {
            &look.theme.more_lines
        };
        let hint = drop_unbound(template, &[("key", &look.expand_key_label)])
            .replace("{count}", &hidden.to_string())
            .replace("{key}", &look.expand_key_label);
        if hint.is_empty() {
            head.to_owned()
        } else {
            format!("{head} · {hint}")
        }
    }
}

/// Measure compact results with their painter. Ordinary tools keep their counting fast path.
fn entry_height(
    entry: &Entry,
    plan: Option<&Plan>,
    look: &Look,
    expanded_thinking: bool,
    expanded_bodies: bool,
    fold: TurnFold,
    width: u16,
) -> usize {
    if matches!(fold, TurnFold::Member | TurnFold::Opener { .. }) {
        return match entry {
            Entry::Tool(card) if matches!(card.body, CardBody::TodoReminder(_)) => 1,
            Entry::Tool(card) if card.status == ToolStatus::Pending => 1,
            Entry::Tool(card) if card.name != "background-job" => {
                card_height(card, look, false, width)
            }
            Entry::Pointers(rows) => rows.len(),
            _ => harness_block(entry, fold, look, width).len(),
        };
    }
    if let Entry::User { text, .. } = entry
        && let Some(body) = script_notice_body(text)
    {
        return notice_height(body, look, width);
    }
    match (entry, plan) {
        (Entry::User { images, .. }, Some(Plan::Text(paragraphs))) => {
            let body = if look.redesign {
                1 + user_bar_height(paragraphs, look, usize::from(width))
            } else {
                1 + body_height(paragraphs, look, usize::from(width))
            };
            body + image_height(images, look)
        }
        (
            Entry::Assistant {
                text,
                streaming,
                interrupted,
                ..
            },
            Some(Plan::Markdown(blocks)),
        ) => {
            let mut rows = 1;
            if !text.is_empty() || !*interrupted {
                if *streaming && !text.is_empty() {
                    let (_, finished, tail) = streaming_markdown(text);
                    if !finished.is_empty() {
                        rows += markdown_height(&finished, look, width, true);
                    }
                    rows += markdown_height(&tail, look, width, false);
                } else {
                    rows += markdown_height(blocks, look, width, true);
                }
            }
            if *interrupted {
                if !text.is_empty() {
                    rows += 1;
                }
                rows += body_height(
                    &text_plan(&look.theme.interrupted_notice, false),
                    look,
                    usize::from(width),
                );
            }
            rows
        }
        (Entry::Thinking { .. }, _) if look.hide_thinking => {
            if look.theme.thinking_hidden_label.is_empty() {
                0
            } else {
                body_height(
                    &text_plan(&look.theme.thinking_hidden_label, false),
                    look,
                    usize::from(width),
                )
            }
        }
        (
            Entry::Thinking {
                streaming,
                cut: halted,
                ..
            },
            Some(Plan::Markdown(blocks)),
        ) => {
            if *streaming || *halted || expanded_thinking {
                1 + markdown_height(blocks, look, width, true)
            } else {
                2
            }
        }
        (Entry::Tool(card), None) => card_height(card, look, expanded_bodies, width),
        (Entry::Error { text, count }, None) => {
            error_height(text, *count, look, expanded_bodies, width)
        }
        (Entry::Message(message), None) => message_height(message, look, expanded_bodies, width),
        (Entry::Pointers(rows), None) => rows.len(),
        (Entry::AgentNotes(notes), None) => agent_notes_height(notes, look, expanded_bodies, width),
        (Entry::Notice(text), None) => notice_height(text, look, width),
        (Entry::Interrupt { closed: Some(_), .. }, None) if !expanded_bodies => 1,
        (Entry::Interrupt { head, body, .. }, None) => {
            notice_height(&interrupt_text(head, body, look, expanded_bodies), look, width)
        }
        (Entry::Handover { full, .. }, _) if !expanded_bodies || full.is_empty() => 1,
        (Entry::Handover { .. }, Some(Plan::Markdown(blocks))) => {
            markdown_height(blocks, look, width, true)
        }
        _ => unreachable!("an entry's plan is the one `Plan::of` gives its kind"),
    }
}

fn assistant_ink(look: &Look) -> Ink {
    Ink {
        label: look.theme.assistant_label,
        text: look.theme.body,
        code: look.theme.inline_code,
        text_style: Modifier::empty(),
    }
}

/// Whether a pasted image draws its thumbnail as half-cell rows. Otherwise it draws one dim line.
pub(super) fn half_cell(image: &PastedImage) -> bool {
    image_cap() != ImageCap::Placeholder && !image.rgb.is_empty() && image.thumb_h > 0
}

/// The thumbnail's rows, the same count the half-cell path draws.
pub(super) fn thumb_rows(image: &PastedImage) -> u16 {
    image.thumb_h.div_ceil(2)
}

/// Whether a pasted image draws with kitty Unicode placeholders: the terminal is kitty, the card
/// holds PNG bytes, and the thumbnail fits the placeholder grid.
pub(super) fn kitty_placed(image: &PastedImage) -> bool {
    image_cap() == ImageCap::Kitty
        && !image.png_base64.is_empty()
        && fits(image.thumb_w, thumb_rows(image))
}

/// The rows `image_rows` gives for `images`, counted without building them.
fn image_height(images: &[PastedImage], look: &Look) -> usize {
    if look.redesign {
        // One facts line plus the six-row size card each image draws under the redesign.
        return images.len() * 7;
    }
    images
        .iter()
        .map(|image| {
            1 + if kitty_placed(image) || half_cell(image) {
                usize::from(thumb_rows(image))
            } else {
                1
            }
        })
        .sum()
}

/// A pasted image's caption: `1280×800 · 240 KB · png`.
pub(super) fn image_caption(image: &PastedImage) -> String {
    let kind = image.mime.strip_prefix("image/").unwrap_or(&image.mime);
    format!(
        "{}×{} · {} · {kind}",
        image.width,
        image.height,
        byte_size(image.bytes)
    )
}

/// `bytes` in whole B, KB or MB.
fn byte_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * KB;
    if bytes >= MB {
        format!("{} MB", bytes / MB)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} B")
    }
}

fn label_row(look: &Look, colour: u8, name: &str, time: Option<&str>) -> Row {
    let rail = gutter(look);
    let start = visible_width(&rail);
    let mut spans = vec![Span::styled(
        format!("{rail}{name}"),
        fg(colour).add_modifier(look.name_style),
    )];
    if let Some(time) = time {
        spans.push(Span::styled(format!("  {time}"), fg(look.theme.timestamp)));
    }
    Row::text(Line::from(spans), start, Join::Line)
}

fn body_rows(
    paragraphs: &[PlanParagraph],
    look: &Look,
    ink: Ink,
    width: u16,
    cursor: bool,
) -> Vec<Row> {
    let mut lines = paragraph_rows(paragraphs, look, ink, usize::from(width));
    if let Some(last) = lines.last_mut().filter(|_| cursor) {
        last.line
            .spans
            .push(Span::styled(look.theme.stream_cursor.clone(), fg(ink.text)));
    }
    lines
}

/// The rows `body_rows` gives for `paragraphs` at `width`, counted without building them.
fn body_height(paragraphs: &[PlanParagraph], look: &Look, width: usize) -> usize {
    paragraph_height(paragraphs, look, width)
}

/// The rows a user message draws under the redesign: each row starts with the gutter, then the
/// `userQuoteBar` in `userLabel`, the text wraps under it in `body`, and no label row is drawn.
fn user_bar_rows(paragraphs: &[PlanParagraph], look: &Look, ink: Ink, width: usize) -> Vec<Row> {
    let bar = user_bar_prefix(look);
    let start = visible_width(&bar);
    let head = [Span::styled(bar.clone(), fg(ink.label))];
    paragraphs
        .iter()
        .flat_map(|paragraph| {
            wrapped_rows(
                &paragraph.cells,
                &head,
                &bar,
                start,
                look,
                ink,
                width,
                paragraph.literal,
            )
        })
        .collect()
}

/// The redesign's user-row prefix: the gutter, the `userQuoteBar` and one space.
fn user_bar_prefix(look: &Look) -> String {
    format!("{}{} ", gutter(look), look.theme.user_bar)
}

/// The rows `user_bar_rows` gives for `paragraphs` at `width`, counted without building them.
fn user_bar_height(paragraphs: &[PlanParagraph], look: &Look, width: usize) -> usize {
    let bar = user_bar_prefix(look);
    paragraphs
        .iter()
        .map(|paragraph| wrapped_height(&paragraph.cells, look, &bar, width, paragraph.literal))
        .sum()
}

/// The colours a settled result's card paints with: `agentLabel` for the rail and head, `body` for the text.
fn message_ink(look: &Look) -> Ink {
    Ink {
        label: look.theme.agent_label,
        text: look.theme.body,
        code: look.theme.inline_code,
        text_style: Modifier::empty(),
    }
}

/// A message's text without terminal escapes, as the plain path strips them.
fn message_text(message: &AgentMessage) -> String {
    strip_terminal_sequences(&normalize_terminal_output(&message.body))
}

/// The body rows of a message card: the same markdown an assistant reply draws, hung on the
/// card's rail.
fn message_rows(message: &AgentMessage, look: &Look, width: u16) -> Vec<Row> {
    let body = message_text(message);
    if body.trim().is_empty() {
        return Vec::new();
    }
    let mut frame = look.clone();
    frame.theme.rail = look.theme.agent_rail.clone();
    markdown_rows(
        &markdown_plan(&body),
        &frame,
        message_ink(look),
        width,
        false,
    )
}

/// How many body rows a message card draws: all of them when expanded, else `hubCardLines`.
fn message_shown(total: usize, expanded: bool, look: &Look) -> usize {
    if expanded {
        total
    } else {
        look.theme.hub_card_lines.max(1).min(total)
    }
}

/// The header row of a message card: the rail, `{glyph} {head}`, the verdict badge, the time and,
/// for a turn opener, the tool-count `suffix`. The head is cut so the header stays one row and keeps
/// the suffix whole; at widths too narrow for the time too, the time gives way to the count. The row
/// copies as `head BADGE  time`, without the rail.
fn message_header(
    message: &AgentMessage,
    look: &Look,
    width: usize,
    suffix: &str,
) -> Row {
    let rail = agent_gutter(look);
    let head_start = painted_width(&rail) + painted_width(&look.theme.agent_glyph) + 1;
    let badge = message
        .badge
        .as_ref()
        .map(|badge| format!(" {}", strip_terminal_sequences(&badge.word)))
        .unwrap_or_default();
    let badge_w = painted_width(&badge);
    let stripped_suffix = strip_terminal_sequences(suffix);
    let suffix = stripped_suffix.as_str();
    let suffix_w = painted_width(suffix);
    if !suffix.is_empty() && width < head_start + suffix_w {
        let suffix = truncate_painted(suffix, width, &look.theme.ellipsis);
        return Row::within(
            Line::from(Span::styled(suffix, fg(look.theme.tool_more))),
            0,
            width,
            Join::Line,
        );
    }
    // Budget the tool-count suffix whole first: when the row cannot hold the badge beside it,
    // drop the badge before cutting into the count.
    let badge = if !suffix.is_empty() && badge_w >= width.saturating_sub(head_start + suffix_w) {
        String::new()
    } else {
        badge
    };
    let badge_w = painted_width(&badge);
    let base = head_start + badge_w + suffix_w;
    let time = format!("  {}", strip_terminal_sequences(&message.time));
    let time = if !suffix.is_empty() && width < base + painted_width(&time) + 1 {
        String::new()
    } else {
        time
    };
    let room = width.saturating_sub(base + painted_width(&time));
    let head = truncate_painted(&message.head, room, &look.theme.ellipsis);
    let mut spans = vec![
        Span::styled(rail, fg(look.theme.agent_label)),
        Span::styled(
            format!("{} {head}", look.theme.agent_glyph),
            fg(look.theme.agent_label).add_modifier(look.name_style),
        ),
    ];
    if let Some(verdict) = message.badge.as_ref().filter(|_| !badge.is_empty()) {
        let colour = if verdict.failed {
            look.theme.tool_fail
        } else {
            look.theme.tool_ok
        };
        spans.push(Span::styled(
            badge,
            fg(colour).add_modifier(Modifier::BOLD),
        ));
    }
    if !time.is_empty() {
        spans.push(Span::styled(time, fg(look.theme.timestamp)));
    }
    if !suffix.is_empty() {
        spans.push(Span::styled(suffix.to_owned(), fg(look.theme.tool_more)));
    }
    Row::within(Line::from(spans), head_start, width, Join::Line)
}

/// The bold row under the header of a message whose `total` body rows are more than a folded card
/// draws: the first sentence of it that says something. Expanding the card keeps the row. It is
/// chrome, so a copy takes the sentence from the body alone. `None` for a shorter message, and for
/// one with no such sentence.
fn message_headline(
    message: &AgentMessage,
    total: usize,
    look: &Look,
    width: usize,
) -> Option<Row> {
    if message_shown(total, false, look) == total {
        return None;
    }
    let rail = agent_gutter(look);
    let room = width.saturating_sub(visible_width(&rail)).max(1);
    let text = headline(
        &message_text(message),
        room,
        &look.theme.ellipsis,
        visible_width,
    )?;
    Some(Row::chrome(Line::from(vec![
        Span::styled(rail, fg(look.theme.agent_label)),
        Span::styled(text, fg(look.theme.body).add_modifier(Modifier::BOLD)),
    ])))
}

/// A chrome row under a message card: the rail, then `text` cut to the pane in `tool_more`.
fn message_fold(text: &str, look: &Look, width: usize) -> Row {
    let rail = agent_gutter(look);
    let room = width.saturating_sub(visible_width(&rail)).max(1);
    Row::chrome(Line::from(vec![
        Span::styled(rail, fg(look.theme.agent_label)),
        Span::styled(
            cut(text, room, &look.theme.ellipsis),
            fg(look.theme.tool_more),
        ),
    ]))
}

/// The template of a message card's fold row for `hidden` body rows: `hubCardMoreOne` for one,
/// else `hubCardMore`, without its key part when the expand key is unbound. `None` when nothing is
/// hidden or that text is empty.
fn message_more(hidden: usize, look: &Look) -> Option<Cow<'_, str>> {
    let template = if hidden == 1 {
        &look.theme.hub_card_more_one
    } else {
        &look.theme.hub_card_more
    };
    let template = drop_unbound(template, &[("key", &look.expand_key_label)]);
    (hidden > 0 && !template.is_empty()).then_some(template)
}

/// A settled child's result card: the header, the `message_headline` of a long message, the body
/// drawn as the transcript's markdown and folded to `hubCardLines` rows, and the `message_more`
/// fold row when rows are hidden. Keep `message_height` in step with it.
fn message_block(
    message: &AgentMessage,
    look: &Look,
    expanded: bool,
    width: u16,
    compact_suffix: Option<&str>,
) -> Vec<Row> {
    let rows = message_rows(message, look, width);
    let mut shown = message_shown(rows.len(), expanded, look);
    let mut out = vec![message_header(
        message,
        look,
        usize::from(width),
        compact_suffix.unwrap_or(""),
    )];
    if compact_suffix.is_some() {
        shown = shown.min(RESULT_BODY_ROWS);
    } else {
        out.extend(message_headline(message, rows.len(), look, usize::from(width)));
    }
    let hidden = rows.len() - shown;
    out.extend(rows.into_iter().take(shown));
    if let Some(template) = message_more(hidden, look) {
        let more = template
            .replace("{count}", &hidden.to_string())
            .replace("{key}", &look.expand_key_label);
        out.push(message_fold(&more, look, usize::from(width)));
    }
    match message
        .id
        .strip_prefix("task-result:")
        .filter(|id| !id.is_empty())
    {
        Some(id) => out.into_iter().map(|row| row.with_target(id)).collect(),
        None => out,
    }
}

/// The rows `message_block` gives, counted by building the same body rows, so block and height
/// cannot drift.
fn message_height(message: &AgentMessage, look: &Look, expanded: bool, width: u16) -> usize {
    let total = message_rows(message, look, width).len();
    let shown = message_shown(total, expanded, look);
    let more = message_more(total - shown, look).is_some();
    let headline = message_headline(message, total, look, usize::from(width)).is_some();
    1 + usize::from(headline) + shown + usize::from(more)
}

/// The rail and pad that start every row of a message.
pub(super) fn gutter(look: &Look) -> String {
    if look.redesign {
        return "  ".to_string();
    }
    format!("{}{}", look.theme.rail, look.theme.gutter_pad)
}

/// The rail and pad that start every row of an agent message card.
fn agent_gutter(look: &Look) -> String {
    if look.redesign {
        return "  ".to_string();
    }
    format!("{}{}", look.theme.agent_rail, look.theme.gutter_pad)
}

/// An empty line of the message: the rail and nothing after it.
pub(super) fn gutter_row(look: &Look, colour: u8) -> Row {
    let gutter = gutter(look);
    let start = visible_width(&gutter);
    Row::text(
        Line::from(Span::styled(gutter, fg(colour))),
        start,
        Join::Line,
    )
}

pub(super) fn rule_row(look: &Look, width: usize, rail_colour: u8) -> Row {
    let rail = gutter(look);
    let room = width
        .saturating_sub(visible_width(&rail))
        .min(look.theme.rule_max_width);
    Row::chrome(Line::from(vec![
        Span::styled(rail, fg(rail_colour)),
        Span::styled(
            rule_text(&look.theme.rule_glyph, room),
            fg(look.theme.rule_colour),
        ),
    ]))
}

fn rule_text(glyph: &str, width: usize) -> String {
    let glyph_width = visible_width(glyph);
    if glyph_width == 0 {
        return String::new();
    }
    glyph.repeat(width / glyph_width)
}

/// The lines a fenced `mermaid` block draws as a diagram at `width`, cut to the code room. `None`
/// when the block draws as code: `chat.diagrams` is off, the fence names another language, or the
/// source does not render. `markdown_rows` paints these lines and `markdown_height` counts them.
/// An open streaming fence (`!complete`) is not laid out: it returns `None` and paints as a code
/// fence. A finished diagram is kept in `DIAGRAM_CACHE` by source, width, code room and ellipsis,
/// so the next frame reuses it without rendering it again. A flowchart wider than the code room
/// re-lays-out in the other direction (TD/LR); when neither fits, rows clip plain and one marker
/// row names the dropped columns.
pub(super) fn diagram_lines(
    look: &Look,
    lang: Option<&str>,
    code: &[String],
    width: usize,
    complete: bool,
) -> Option<Vec<String>> {
    if !look.diagrams || !lang.is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid")) {
        return None;
    }
    if !complete {
        return None;
    }
    let room = code_room(look, width);
    let key = (
        code.join("\n"),
        width,
        room,
        look.theme.ellipsis.to_string(),
    );
    let view = CURRENT_VIEW.with(|current| current.get());
    if let Some(lines) = DIAGRAM_CACHE.with(|diagrams| {
        diagrams
            .borrow()
            .get(&view)
            .and_then(|view| view.get(&key).cloned())
    }) {
        return Some(lines);
    }
    let options = frank_tui::mermaid::RenderOptions {
        // The donor default padding (5) is a full-screen diagram. A chat column keeps one cell
        // of gap so a short flowchart fits beside the line chart in the gallery snap.
        padding_x: 2,
        padding_y: 1,
        box_border_padding: 0,
        ..Default::default()
    };
    let render = |options: &frank_tui::mermaid::RenderOptions| {
        if let Some(path) = RENDER_LOG
            .get_or_init(|| std::env::var("FRANK_MERMAID_RENDER_LOG").ok())
            .as_deref()
        {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = file.write_all(b"render\n");
            }
        }
        frank_tui::mermaid::render(&key.0, options)
    };
    let text = render(&options).ok()?;
    // An empty Ok (a header with no body) is not a diagram: keep the code fence.
    if text.trim().is_empty() {
        return None;
    }
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect();
    let mut widest = lines.iter().map(|line| visible_width(line)).max().unwrap_or(0);
    // A flowchart wider than the pane re-lays-out in the other direction before anything is
    // cut: TD and LR of one source rarely overflow together.
    if widest > room
        && frank_tui::mermaid::detect_diagram_kind(&key.0)
            == frank_tui::mermaid::DiagramKind::Flowchart
    {
        let flip = match frank_tui::mermaid::header_direction(&key.0) {
            Some(frank_tui::mermaid::Direction::LR | frank_tui::mermaid::Direction::RL) => {
                frank_tui::mermaid::Direction::TD
            }
            _ => frank_tui::mermaid::Direction::LR,
        };
        let flipped = render(&frank_tui::mermaid::RenderOptions {
            direction: Some(flip),
            ..options.clone()
        })
        .ok()
        .filter(|text| !text.trim().is_empty())
        .map(|text| {
            let lines: Vec<String> = text
                .lines()
                .map(|line| line.trim_end().to_string())
                .collect();
            let widest = lines.iter().map(|line| visible_width(line)).max().unwrap_or(0);
            (lines, widest)
        });
        if let Some((flip_lines, flip_widest)) = flipped {
            // Take the flipped layout when it fits, or when it still drops fewer columns.
            if flip_widest <= room || flip_widest < widest {
                lines = flip_lines;
                widest = flip_widest;
            }
        }
    }
    // Rows clip plain (no per-row ellipsis, as the ported clipper does for diagram rows); the marker row
    // below names the loss, so no node disappears silently.
    let mut rows: Vec<String> = lines.iter().map(|line| cut(line, room, "")).collect();
    if widest > room {
        let dropped = widest - room;
        // The marker clips like every row, so a narrow pane cannot cut the one row that says
        // what was cut.
        let marker = format!(
            "{} {} {} cut to fit the pane",
            look.theme.ellipsis,
            dropped,
            if dropped == 1 { "column" } else { "columns" }
        );
        rows.push(cut(&marker, room, ""));
    }
    let lines = rows;
    if complete {
        DIAGRAM_CACHE.with(|diagrams| {
            diagrams
                .borrow_mut()
                .entry(view)
                .or_default()
                .insert(key, lines.clone());
        });
    }
    Some(lines)
}

/// A streaming reply's markdown split at its last finished block: the byte offset of the split
/// in `text`, the finished blocks, then the open tail. `entry_block` and `entry_height` paint and
/// count the two parts apart.
fn streaming_markdown(text: &str) -> (usize, Vec<PlanBlock>, Vec<PlanBlock>) {
    let source = markdown_source(text);
    let end = markdown::block_end(&source, 0);
    let finished = if end > 0 {
        source_plan(&source[..end - 1])
    } else {
        Vec::new()
    };
    // The split follows a line break, and `source` has the line breaks of `text`.
    let lines = source[..end].matches('\n').count();
    let cut = lines
        .checked_sub(1)
        .and_then(|last| text.match_indices('\n').nth(last))
        .map_or(0, |(at, _)| at + 1);
    (cut, finished, source_plan(&source[end..]))
}

/// The rows `markdown_rows` gives for `blocks` at `width`, counted without building them. Keep
/// this in step with `markdown_rows`, block for block. `complete` is whether the reply's last
/// fence is closed; an open mermaid fence is counted as code, as `markdown_rows` paints it.
fn markdown_height(blocks: &[PlanBlock], look: &Look, width: u16, complete: bool) -> usize {
    let width = usize::from(width);
    let total: usize = blocks
        .iter()
        .map(|block| match block {
            PlanBlock::Blank | PlanBlock::Rule => 1,
            PlanBlock::Heading {
                level,
                cells,
                blank_after,
                item,
            } => {
                let marks = heading_marks(look, usize::from(*level));
                let (_, rest) = hanging(look, &(item_indent(look, *item) + &marks));
                wrapped_height(cells, look, &rest, width, false)
                    + usize::from(look.theme.heading_blank_after && *blank_after)
            }
            PlanBlock::Paragraph { rows, item } => {
                let (_, rest) = hanging(look, &item_indent(look, *item));
                rows.iter()
                    .map(|row| wrapped_height(row, look, &rest, width, false))
                    .sum::<usize>()
            }
            PlanBlock::Item {
                indent,
                marker,
                digits,
                rows,
            } => {
                let prefix = item_prefix(look, *indent, marker, *digits);
                let (_, rest) = hanging(look, &prefix);
                rows.iter()
                    .map(|row| wrapped_height(row, look, &rest, width, false))
                    .sum::<usize>()
            }
            PlanBlock::Quote {
                rows,
                blank_after,
                item,
            } => {
                let indent = item_indent(look, *item);
                let body: usize = rows
                    .iter()
                    .map(|row| {
                        let (_, rest) = quote_prefixes(look, &indent, row);
                        wrapped_height(&row.cells, look, &rest, width, false)
                    })
                    .sum();
                body + usize::from(look.theme.quote_blank_after && *blank_after)
            }
            PlanBlock::Code { lang, lines, item } => {
                let width = width.saturating_sub(item_indent(look, *item).len());
                match diagram_lines(look, lang.as_deref(), lines, width, complete) {
                    Some(diagram) => diagram.len(),
                    None => {
                        let room = code_room(look, width);
                        2 + lines
                            .iter()
                            .map(|code| code_chunks(code, room).len())
                            .sum::<usize>()
                    }
                }
            }
            PlanBlock::Table { table, item } => {
                table_height(table, look, width.saturating_sub(item_indent(look, *item).len()))
            }
        })
        .sum();
    total.max(1)
}

/// Whether each block is followed by a non-blank block, so the painter leaves a blank row
/// after a heading or quote only when more text comes.
fn blank_after(blocks: &[Block]) -> Vec<bool> {
    (0..blocks.len())
        .map(|index| {
            blocks
                .get(index + 1)
                .is_some_and(|next| *next != Block::Blank)
        })
        .collect()
}

/// The width in digits every number of an ordered list item's run is padded to, so the dots
/// and the text line up. A run is the numbered items at the item's depth and the deeper items of
/// any kind around it, and the width is the widest source number at the item's own depth. Zero
/// for any other row. `item` gives a row's indent level and marker when it is a list item.
fn number_digits<T>(rows: &[T], item: impl Fn(&T) -> Option<(usize, Marker)>) -> Vec<usize> {
    let digits = |row: &T, level: usize| match item(row) {
        Some((indent, Marker::Number(n, _))) if indent == level => n.to_string().len(),
        _ => 0,
    };
    let in_run = |row: &&T, level: usize| match item(row) {
        Some((indent, marker)) => {
            indent > level || (indent == level && matches!(marker, Marker::Number(..)))
        }
        None => false,
    };
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let Some((indent, Marker::Number(..))) = item(row) else {
                return 0;
            };
            let before = rows[..index]
                .iter()
                .rev()
                .take_while(|r| in_run(r, indent))
                .map(|r| digits(r, indent));
            let after = rows[index..]
                .iter()
                .take_while(|r| in_run(r, indent))
                .map(|r| digits(r, indent));
            before.chain(after).max().unwrap_or(0)
        })
        .collect()
}

pub(super) fn heading_marks(look: &Look, level: usize) -> String {
    if level >= usize::from(look.heading_marks_from) {
        format!("{} ", "#".repeat(level))
    } else {
        String::new()
    }
}

/// The blank space, as wide as a list item's marker prefix, that the item's other blocks hang
/// after. Empty outside an item.
pub(super) fn item_indent(look: &Look, item: Option<(usize, Marker, usize)>) -> String {
    item.map_or_else(String::new, |(indent, marker, digits)| {
        " ".repeat(visible_width(&item_prefix(look, indent, &marker, digits)))
    })
}

/// The marker and indent that open a list item's first row.
pub(super) fn item_prefix(look: &Look, indent: usize, marker: &Marker, digits: usize) -> String {
    let glyph = match marker {
        Marker::Bullet => format!("{} ", look.theme.bullet),
        Marker::Number(n, delimiter) => format!("{n:>digits$}{delimiter} ", digits = digits),
        Marker::Task { done } => format!(
            "{} ",
            if *done {
                &look.theme.list_task_done
            } else {
                &look.theme.list_task_open
            }
        ),
    };
    let pad = " ".repeat(look.theme.list_margin + look.theme.list_indent * indent);
    format!("{pad}{glyph}")
}

/// What precedes a quote line's text: the gutter, its list item's indent and one bar per depth.
pub(super) fn quote_bar(look: &Look, indent: &str, depth: usize) -> String {
    format!(
        "{}{indent}{}",
        gutter(look),
        look.theme.quote_bar.repeat(depth)
    )
}

/// The first-row and continuation prefixes of a quote line: its rail, then a list item's marker
/// on the first row and blank space of the marker's width on the rest. A heading's `#` marks,
/// which the painter colours apart, are in the second prefix only.
pub(super) fn quote_prefixes(look: &Look, indent: &str, row: &PlanQuoteLine) -> (String, String) {
    let mut head = quote_bar(look, indent, row.depth);
    let mut rest = head.clone();
    if let Some((indent, marker, digits)) = &row.item {
        let prefix = item_prefix(look, *indent, marker, *digits);
        rest.push_str(&" ".repeat(visible_width(&prefix)));
        head.push_str(&prefix);
    }
    if let Some(level) = row.heading {
        let marks = heading_marks(look, usize::from(level));
        rest.push_str(&" ".repeat(visible_width(&marks)));
    }
    (head, rest)
}

/// The first-row and continuation prefixes of a block: the gutter, then `marker` on the first
/// row and blank space of the marker's width on the rest.
pub(super) fn hanging(look: &Look, marker: &str) -> (String, String) {
    (
        format!("{}{marker}", gutter(look)),
        format!("{}{}", gutter(look), " ".repeat(visible_width(marker))),
    )
}

/// The width a code row's text may take: the pane less the widest code prefix.
pub(super) fn code_room(look: &Look, width: usize) -> usize {
    let body_gutter = format!("{}{}", gutter(look), look.theme.code_gutter);
    let continuation = format!("{}{}", gutter(look), look.theme.code_continuation);
    width
        .saturating_sub(visible_width(&body_gutter).max(visible_width(&continuation)))
        .max(1)
}

/// Splits one line of code into rows of at most `room` display columns, breaking inside words.
/// An empty line is one empty row.
pub(super) fn code_chunks(code: &str, room: usize) -> Vec<String> {
    let mut chunks = vec![String::new()];
    let mut used = 0;
    let mut chars = code.chars();
    while !chars.as_str().is_empty() {
        let (len, w) = cluster(chars.clone());
        if used > 0 && used + w > room {
            chunks.push(String::new());
            used = 0;
        }
        chunks.last_mut().expect("one chunk").extend(chars.by_ref().take(len));
        used += w;
    }
    chunks
}

/// The rows of one wrapped paragraph. Its text starts at column `first` on the first row, and
/// after `rest` on the rows that follow. Each row carries the hyperlinks of its cells.
pub(super) fn wrapped_rows(
    cells: &[Cell],
    head: &[Span<'static>],
    rest: &str,
    first: usize,
    look: &Look,
    ink: Ink,
    width: usize,
    literal: bool,
) -> Vec<Row> {
    let cells = visible_cells(cells, look);
    let room = wrap_room(width, rest);
    let head_width: usize = head.iter().map(Span::width).sum();
    wrap_cells(&cells, room, literal)
        .into_iter()
        .enumerate()
        .map(|(index, (row, join))| {
            let (mut spans, start, text_at) = if index == 0 {
                (head.to_vec(), first, head_width)
            } else {
                (
                    vec![Span::styled(rest.to_owned(), fg(ink.label))],
                    visible_width(rest),
                    visible_width(rest),
                )
            };
            spans.extend(runs(&row, look, ink));
            Row::text(Line::from(spans), start, join)
                .with_links(link_runs(&row, text_at, look))
                .with_verbatim(literal)
        })
        .collect()
}

/// The rows `wrapped_rows` gives for `cells` at `width`, counted without building them.
pub(super) fn wrapped_height(
    cells: &[Cell],
    look: &Look,
    rest: &str,
    width: usize,
    literal: bool,
) -> usize {
    count_cells(&visible_cells(cells, look), wrap_room(width, rest), literal)
}

/// Width available to the text after `rest` is painted at the row start.
fn wrap_room(width: usize, rest: &str) -> usize {
    width.saturating_sub(visible_width(rest)).max(1)
}

/// The cells as they paint: with hyperlinks on, the visible ` (url)` after a link is dropped.
pub(super) fn visible_cells<'a>(cells: &'a [Cell], look: &Look) -> Cow<'a, [Cell]> {
    if look.hyperlinks && cells.iter().any(|cell| cell.style.link_url) {
        Cow::Owned(
            cells
                .iter()
                .filter(|cell| !cell.style.link_url)
                .cloned()
                .collect(),
        )
    } else {
        Cow::Borrowed(cells)
    }
}

/// Converts parsed inline spans to paint cells. `bold` applies to every cell of a heading;
/// `italic` applies to every non-code cell of a quote. A link's cells carry its URL.
pub(super) fn span_cells(spans: &[markdown::Span], bold: bool, italic: bool) -> Vec<Cell> {
    spans
        .iter()
        .flat_map(|span| {
            let style = markdown::InlineStyle {
                bold: span.style.bold || bold,
                italic: span.style.italic || (italic && !span.style.code),
                ..span.style
            };
            let url = span.url.clone();
            span.text.chars().map(move |ch| Cell {
                ch,
                style,
                url: url.clone(),
            })
        })
        .collect()
}

fn plain_cell(ch: char) -> Cell {
    Cell {
        ch,
        style: markdown::InlineStyle::plain(),
        url: None,
    }
}

/// The rows `paragraph_rows` gives for `paragraphs` at `width`, counted without building them.
fn paragraph_height(paragraphs: &[PlanParagraph], look: &Look, width: usize) -> usize {
    paragraphs
        .iter()
        .map(|paragraph| {
            let (_, rest) = paragraph_prefixes(paragraph.bullet, look);
            count_cells(
                &visible_cells(&paragraph.cells, look),
                wrap_room(width, &rest),
                paragraph.literal,
            )
        })
        .sum()
}

/// One paragraph of message text, word-wrapped, from its width-free plan. A bullet's first row
/// takes the bullet prefix and its continuation rows hang under the text.
fn paragraph_rows(paragraphs: &[PlanParagraph], look: &Look, ink: Ink, width: usize) -> Vec<Row> {
    paragraphs
        .iter()
        .flat_map(|paragraph| {
            let (head, rest) = paragraph_prefixes(paragraph.bullet, look);
            let room = wrap_room(width, &rest);
            let first = visible_width(&gutter(look));
            wrap_cells(&visible_cells(&paragraph.cells, look), room, paragraph.literal)
                .into_iter()
                .enumerate()
                .map(|(index, (row, join))| {
                    let (prefix, start) = if index == 0 {
                        (head.clone(), first)
                    } else {
                        (rest.clone(), visible_width(&rest))
                    };
                    let text_at = visible_width(&prefix);
                    let mut spans = vec![Span::styled(prefix, fg(ink.label))];
                    spans.extend(runs(&row, look, ink));
                    Row::text(Line::from(spans), start, join)
                        .with_links(link_runs(&row, text_at, look))
                        .with_verbatim(paragraph.literal)
                })
                .collect::<Vec<Row>>()
        })
        .collect()
}

/// The bullet prefixes of a paragraph: the first row's prefix and the prefix of the rows after
/// it. A bullet's rows hang under its text.
fn paragraph_prefixes(bullet: bool, look: &Look) -> (String, String) {
    if bullet {
        let head = format!(
            "{}{}{} ",
            gutter(look),
            look.theme.gutter_pad,
            look.theme.bullet
        );
        let rest = format!(
            "{}{}",
            look.theme.rail,
            " ".repeat(visible_width(&head).saturating_sub(visible_width(&look.theme.rail)))
        );
        (head, rest)
    } else {
        let indent = gutter(look);
        (indent.clone(), indent)
    }
}

/// The OSC 8 runs of one painted row: the display columns each link covers, with the row's text
/// starting at column `offset`. Empty unless hyperlinks are on.
pub(super) fn link_runs(row: &[Cell], offset: usize, look: &Look) -> Vec<LinkRun> {
    if !look.hyperlinks {
        return Vec::new();
    }
    let mut runs: Vec<LinkRun> = Vec::new();
    let mut col = offset;
    for (cluster, width) in clusters(row) {
        if let Some(url) = &cluster[0].url {
            match runs.last_mut() {
                Some(run) if usize::from(run.end) == col && Arc::ptr_eq(&run.url, url) => {
                    run.end = clamp_col(col + width);
                }
                _ => runs.push(LinkRun {
                    start: clamp_col(col),
                    end: clamp_col(col + width),
                    url: url.clone(),
                }),
            }
        }
        col += width;
    }
    runs
}

/// Splits a paragraph into styled characters. A backtick toggles inline code wherever it
/// sits and is dropped. Inside code, `**` is literal. Elsewhere `**` toggles bold only at a
/// word boundary: it opens bold where it begins a space-delimited word, and closes it where
/// it ends one. Any other `**` is literal.
fn cells(text: &str) -> Vec<Cell> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(chars.len());
    let (mut code, mut bold) = (false, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let double_star = !code && c == '*' && chars.get(i + 1) == Some(&'*');
        if c == '`' {
            code = !code;
        } else if double_star && bold && closes_bold(&chars[i + 2..]) {
            bold = false;
            i += 2;
            continue;
        } else if double_star && !bold && (i == 0 || chars[i - 1] == ' ') {
            bold = true;
            i += 2;
            continue;
        } else {
            out.push(Cell {
                ch: c,
                style: markdown::InlineStyle {
                    code,
                    bold,
                    ..markdown::InlineStyle::plain()
                },
                url: None,
            });
        }
        i += 1;
    }
    out
}

/// Whether the text after a `**` ends a word: the end of the paragraph or a space, optionally
/// after one of `,.;:`.
fn closes_bold(rest: &[char]) -> bool {
    let rest = match rest.first() {
        Some(',' | '.' | ';' | ':') => &rest[1..],
        _ => rest,
    };
    rest.is_empty() || rest[0] == ' '
}

/// Packs cells into rows no wider than `width`, greedy by word: words are separated by single
/// spaces, a word wider than the room is broken between grapheme clusters. `literal` text keeps
/// every space as written: a run of spaces before a word stays on its row, and the row breaks at
/// that run (its spaces dropped) only when the word would overflow it. `emit` sees every row
/// start (with its join) and every cell kept on the row. Returns the number of rows.
fn pack_cells(cells: &[Cell], width: usize, literal: bool, mut emit: impl FnMut(Emit<'_>)) -> usize {
    let mut rows = 1;
    emit(Emit::Row(Join::Line));
    let mut row_empty = true;
    let mut used = 0;
    let mut index = 0;
    let sep = SEPARATOR;
    while index < cells.len() {
        if cells[index].ch == ' ' && !literal {
            index += 1;
            continue;
        }
        let start = index;
        if literal {
            let gap_end = start + cells[start..].iter().take_while(|cell| cell.ch == ' ').count();
            let word_end =
                gap_end + cells[gap_end..].iter().take_while(|cell| cell.ch != ' ').count();
            let gap = &cells[start..gap_end];
            let word_w = cells_width(&cells[gap_end..word_end]);
            let overflows = !row_empty
                && gap_end < word_end
                && used + cells_width(gap) + word_w > width;
            if overflows {
                rows += 1;
                emit(Emit::Row(Join::Space(gap.len())));
                used = 0;
                row_empty = true;
            } else {
                for (cluster, w) in clusters(gap) {
                    if !row_empty && used + w > width {
                        rows += 1;
                        emit(Emit::Row(Join::Glue));
                        used = 0;
                    }
                    for cell in cluster {
                        emit(Emit::Cell(cell));
                    }
                    row_empty = false;
                    used += w;
                }
            }
            index = gap_end;
        }
        let word_start = index;
        while index < cells.len() && cells[index].ch != ' ' {
            index += 1;
        }
        if !literal {
            let word_w = cells_width(&cells[word_start..index]);
            if !row_empty && used + 1 + word_w > width {
                rows += 1;
                emit(Emit::Row(Join::Space(1)));
                used = 0;
                row_empty = true;
            }
            if !row_empty {
                let space = cells[..word_start]
                    .iter()
                    .rev()
                    .find(|cell| cell.ch == ' ')
                    .unwrap_or(&sep);
                emit(Emit::Cell(space));
                used += 1;
            }
        }
        for (cluster, w) in clusters(&cells[word_start..index]) {
            if !row_empty && used + w > width {
                rows += 1;
                emit(Emit::Row(Join::Glue));
                used = 0;
            }
            for cell in cluster {
                emit(Emit::Cell(cell));
            }
            row_empty = false;
            used += w;
        }
    }
    rows
}

/// Greedy word wrap over styled characters. Each row says how it joins the one before it: the
/// first starts a line, one that broke between words joins with the space the break dropped,
/// and one that broke inside a word joins glued.
pub(super) fn wrap_cells(
    cells: &[Cell],
    width: usize,
    literal: bool,
) -> Vec<(Vec<Cell>, Join)> {
    let mut rows: Vec<(Vec<Cell>, Join)> = Vec::new();
    pack_cells(cells, width, literal, |emit| match emit {
        Emit::Row(join) => rows.push((Vec::new(), join)),
        Emit::Cell(cell) => {
            if let Some((row, _)) = rows.last_mut() {
                row.push(cell.clone());
            }
        }
    });
    rows
}

/// The number of rows [`wrap_cells`] would give, without keeping the cells.
pub(super) fn count_cells(cells: &[Cell], width: usize, literal: bool) -> usize {
    pack_cells(cells, width, literal, |_| {})
}

fn cell_width(c: char) -> usize {
    visible_width(c.encode_utf8(&mut [0; 4]))
}

/// The columns `cells` paint, measured as [`pack_cells`] measures them, so a table column and the
/// rows packed into it agree.
pub(super) fn cells_width(cells: &[Cell]) -> usize {
    clusters(cells).map(|(_, width)| width).sum()
}

/// The columns of the widest grapheme cluster of `cells`, the narrowest width [`pack_cells`] can
/// pack them into without overflowing a row. 0 when there are no cells.
pub(super) fn widest_cell(cells: &[Cell]) -> usize {
    clusters(cells).map(|(_, width)| width).max().unwrap_or(0)
}

/// The grapheme clusters of `cells`, in order, each with the columns it paints.
fn clusters(mut cells: &[Cell]) -> impl Iterator<Item = (&[Cell], usize)> {
    std::iter::from_fn(move || {
        if cells.is_empty() {
            return None;
        }
        let (len, width) = cluster(cells.iter().map(|cell| cell.ch));
        let (head, tail) = cells.split_at(len);
        cells = tail;
        Some((head, width))
    })
}

/// The grapheme cluster that `chars` starts with: how many characters it holds and the columns it
/// paints. Every measure of the transcript's text comes from here. ratatui paints a cluster at the
/// width unicode-width gives the whole of it, so an emoji joined by U+200D, toned, paired into a
/// flag or followed by U+FE0F is measured as one. Any other cluster adds up its characters.
/// An empty iterator has no characters or columns.
pub(super) fn cluster(mut chars: impl Iterator<Item = char>) -> (usize, usize) {
    let Some(first) = chars.next() else {
        return (0, 0);
    };
    // No combining mark, joiner or modifier sits below U+0300, so ASCII and Latin-1 text stops here.
    let Some(second) = chars.next().filter(|&next| next >= '\u{300}') else {
        return (1, cell_width(first));
    };
    let mut pair = [0; 8];
    let at = first.encode_utf8(&mut pair).len();
    let end = at + second.encode_utf8(&mut pair[at..]).len();
    let pair = match std::str::from_utf8(&pair[..end]) {
        Ok(pair) => pair,
        Err(_) => return (1, cell_width(first)),
    };
    if !joined(pair, at) {
        return (1, cell_width(first));
    }
    let mut text = pair.to_owned();
    let mut len = 2;
    for next in chars {
        let end = text.len();
        text.push(next);
        if !joined(&text, end) {
            text.truncate(end);
            break;
        }
        len += 1;
    }
    let emoji = text.chars().any(|c| {
        matches!(c, '\u{200D}' | '\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{1F1E6}'..='\u{1F1FF}')
    });
    let width = if emoji {
        text.width()
    } else {
        text.chars().map(cell_width).sum()
    };
    (len, width)
}

/// Whether the character at byte `at` of `text` belongs to the cluster before it. Only that one
/// boundary is looked at, so a long run of combining marks costs no more than its length.
fn joined(text: &str, at: usize) -> bool {
    matches!(
        GraphemeCursor::new(at, text.len(), true).is_boundary(text, 0),
        Ok(false)
    )
}

/// Groups a wrapped row into styled spans. A run ends where the style changes, but never inside a
/// cluster, which takes the style of its first character: ratatui paints span by span, so a cut
/// cluster would paint wider than it was measured.
pub(super) fn runs(row: &[Cell], look: &Look, ink: Ink) -> Vec<Span<'static>> {
    let mut groups: Vec<(String, Style)> = Vec::new();
    for (cluster, _) in clusters(row) {
        let style = cell_style(&cluster[0], look, ink);
        let chars = cluster.iter().map(|cell| cell.ch);
        match groups.last_mut() {
            Some((text, last)) if *last == style => text.extend(chars),
            _ => groups.push((chars.collect(), style)),
        }
    }
    groups
        .into_iter()
        .map(|(text, style)| Span::styled(text, style))
        .collect()
}

fn cell_style(cell: &Cell, look: &Look, ink: Ink) -> Style {
    let style = if cell.style.code {
        let code = fg(ink.code);
        if look.redesign {
            code
        } else {
            code.bg(Color::Indexed(look.theme.inline_code_bg))
        }
    } else if cell.style.link {
        fg(look.theme.link_colour).add_modifier(look.link_style)
    } else if cell.style.link_url {
        fg(ink.text).add_modifier(look.link_url_style)
    } else {
        fg(ink.text)
    };
    let style = if cell.style.bold {
        style.add_modifier(look.bold_style)
    } else {
        style
    };
    let style = if cell.style.italic {
        style.add_modifier(look.italic_style)
    } else {
        style
    };
    let style = if cell.style.strike {
        style.add_modifier(look.strike_style)
    } else {
        style
    };
    style.add_modifier(ink.text_style)
}

/// One colour for every part of a notice or error row.
fn uniform(colour: u8) -> Ink {
    Ink {
        label: colour,
        text: colour,
        code: colour,
        text_style: Modifier::empty(),
    }
}

pub(super) fn fg(colour: u8) -> Style {
    Style::default().fg(Color::Indexed(colour))
}

/// The most messages between agents an entry draws one line each for. A longer run folds into one
/// line with a count.
const AGENT_NOTES_SHOWN: usize = 3;

/// The texts an `AgentNotes` entry draws: every message whole when expanded, else the first line of
/// each, or one line that counts a run longer than `AGENT_NOTES_SHOWN` and names its newest message.
pub(super) fn agent_note_texts(notes: &[AgentNote], look: &Look, expanded: bool) -> Vec<String> {
    let line = |note: &AgentNote, text: &str| format!("{} to {}: {text}", note.from, note.to);
    if expanded {
        return notes.iter().map(|note| line(note, &note.text)).collect();
    }
    let first = |note: &AgentNote| line(note, note.text.lines().next().unwrap_or_default());
    match notes.last() {
        Some(last) if notes.len() > AGENT_NOTES_SHOWN => {
            let key = match look.expand_key_label.as_str() {
                "" => String::new(),
                key => format!(" ({key})"),
            };
            vec![format!("{} agent messages{key}, last {}", notes.len(), first(last))]
        }
        _ => notes.iter().map(first).collect(),
    }
}

/// The rows of an `AgentNotes` entry, in the notice style: folded, each text is one row cut to the
/// width; expanded, each wraps under the notice lead. Keep `agent_notes_height` in step with it.
fn agent_notes_block(notes: &[AgentNote], look: &Look, expanded: bool, width: u16) -> Vec<Row> {
    let texts = agent_note_texts(notes, look, expanded);
    if expanded {
        return texts
            .iter()
            .flat_map(|text| notice_block(text, look, width))
            .collect();
    }
    let lead = &look.theme.notice_lead;
    let start = visible_width(lead);
    let room = usize::from(width).saturating_sub(start).max(1);
    texts
        .iter()
        .map(|text| {
            let text = cut(text, room, &look.theme.ellipsis);
            let line = Line::from(Span::styled(format!("{lead}{text}"), fg(look.theme.notice)));
            Row::text(line, start, Join::Line)
        })
        .collect()
}

/// The rows `agent_notes_block` gives, counted without building them.
fn agent_notes_height(notes: &[AgentNote], look: &Look, expanded: bool, width: u16) -> usize {
    if expanded {
        agent_note_texts(notes, look, true)
            .iter()
            .map(|text| notice_height(text, look, width))
            .sum()
    } else if notes.len() > AGENT_NOTES_SHOWN {
        1
    } else {
        notes.len()
    }
}

/// The rows of a `<mail-pointers>` record: one line per pointer, in the queued-message colour, cut
/// to the width.
fn pointer_block(rows: &[MailPointer], look: &Look, width: u16) -> Vec<Row> {
    let style = fg(look.theme.pending_steering_colour).add_modifier(look.pending_style);
    let room = usize::from(width).max(1);
    rows.iter()
        .map(|row| {
            let line = Line::styled(cut(&row.text, room, &look.theme.ellipsis), style);
            Row::text(line, 0, Join::Line)
        })
        .collect()
}

