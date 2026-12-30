//! The chat screen: transcript on top, the running task cards, the pending rows, one status row, the ask picker, the input box, then the footer row.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::Line,
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

use frank_tui::fx::{FxAnchors, FxPart, FxSurface, FxTarget, FxTargets, Place};
use frank_tui::utils::visible_width;

use super::hyperlink;
use super::model::{AskView, Entry, ToolStatus};
use super::transcript::{EntrySpan, UserLabel};
use super::{
    ChatScreen, FooterData, Look, PendingRows, Viewport, ask_picker, footer, input_box, panel,
    panel::{HudPlace, IssueShape, PanelMode},
    pending, select_list, selection, topbar, transcript, tsp_parts, turn_row,
};

#[path = "screen_moved.rs"]
mod screen_moved;
use screen_moved::paint_scrollbar;

#[path = "pinned_card.rs"]
pub mod pinned_card;

pub(super) use super::status_line::status_line;
use super::status_line::status_line_with;

/// Where one chat view draws and which view it is.
pub struct ChatPlace<'a> {
    /// The rect the view draws in.
    pub area: Rect,
    /// The view's own transcript cache key: `MAIN_VIEW` for the main chat, a caller's own number otherwise.
    pub view: u64,
    /// Whether the view reserves a one-cell frame, drawn in the input box's focused border style while
    /// `screen.composer_focused`, blank otherwise.
    pub framed: bool,
    /// Whether the view draws its input box. The classic side panel draws its own reply box under the view.
    pub input: bool,
    /// A user entry given another speaker label: same type `transcript::window` takes as `user_label`.
    pub user_label: UserLabel<'a>,
}

/// The main chat's view key.
pub const MAIN_VIEW: u64 = 0;

/// Draws the main chat. The transcript's viewport comes back so a pointer can be turned into a
/// transcript position; it is `None` while the tree view covers the screen. `newline_key` is the key
/// that starts a new input line; the input box names it in its border. `confirm_key` and `cancel_key`
/// name the keys that save and cancel an inline `/settings` edit.
pub fn draw(
    frame: &mut Frame<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    newline_key: &str,
    confirm_key: &str,
    cancel_key: &str,
) -> Option<Viewport> {
    draw_pinned(
        frame,
        screen,
        look,
        newline_key,
        confirm_key,
        cancel_key,
        &[],
    )
}

/// As `draw`, with the entries in `pinned` drawn in a strip above the input instead of in the
/// transcript, as far as the strip has room.
pub fn draw_pinned(
    frame: &mut Frame<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    newline_key: &str,
    confirm_key: &str,
    cancel_key: &str,
    pinned: &[usize],
) -> Option<Viewport> {
    if let Some(tree) = screen.tree {
        frame.render_widget(Paragraph::new(tree.to_vec()), frame.area());
        return None;
    }
    let place = ChatPlace {
        area: frame.area(),
        view: MAIN_VIEW,
        framed: false,
        input: true,
        user_label: None,
    };
    draw_view(
        frame,
        &place,
        screen,
        look,
        newline_key,
        confirm_key,
        cancel_key,
        pinned,
    )
}

/// Draws one chat view in `place`. A framed view draws a one-cell rounded frame in the input box's
/// focused border style while `screen.composer_focused` and lays the chat out inside it either way.
/// Only the main chat uses the native surface.
pub fn draw_chat(
    frame: &mut Frame<'_>,
    place: &ChatPlace<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    newline_key: &str,
    confirm_key: &str,
    cancel_key: &str,
) -> Option<Viewport> {
    draw_view(
        frame,
        place,
        screen,
        look,
        newline_key,
        confirm_key,
        cancel_key,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_view(
    frame: &mut Frame<'_>,
    place: &ChatPlace<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    newline_key: &str,
    confirm_key: &str,
    cancel_key: &str,
    pinned: &[usize],
) -> Option<Viewport> {
    let area = if place.framed {
        if place.area.width < 3 || place.area.height < 3 {
            return None;
        }
        if screen.composer_focused {
            let shell = screen
                .input
                .first()
                .is_some_and(|line| line.starts_with('!'));
            let style = input_box::border_style(look, screen.vim.as_ref(), shell, true);
            frame.render_widget(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(style),
                place.area,
            );
        }
        Block::default().borders(Borders::ALL).inner(place.area)
    } else {
        place.area
    };
    let native = place.view == MAIN_VIEW && frank_tui::tsp::native_surface();
    // The native surface draws the transcript itself, so it keeps every card there.
    let pinned: &[usize] = if frank_tui::tsp::native_surface() || frank_tui::tsp::surface_open() {
        &[]
    } else {
        pinned
    };
    let (areas, lines, painted) =
        paint_transcript(frame, screen, look, area, place, native, pinned);
    // Parts go out only once `o` has opened the surface. A frame before it is refused, and `tsp_parts::emit` would
    // keep the nodes as sent, so every later frame would be a diff against nodes Tern never received.
    if place.view == MAIN_VIEW && frank_tui::tsp::surface_open() {
        // The surface sends every loaded entry; Tern scrolls it. Scrolled up, the entry at the view's top is revealed, so
        // the view's own scroll keys reach Tern. A write error means the terminal is gone; there is nothing else to tell it.
        let top = (!screen.scroll.is_following())
            .then(|| painted.spans.first().map(|span| span.entry))
            .flatten();
        let _ = tsp_parts::emit(
            screen,
            look,
            top,
            frame.area().width,
            &mut frank_tui::sink::TtyOut::default(),
        );
    }
    let caret = paint_chrome(
        frame,
        screen,
        look,
        (newline_key, confirm_key, cancel_key),
        areas,
        lines,
    );
    // A frame that sets no cursor hides it (ratatui's draw), so the caret is set here and kept in the viewport.
    // A view other than the main chat sets its cursor only while its composer holds the keys.
    if (place.view == MAIN_VIEW || screen.composer_focused)
        && let Some((x, y)) = caret
    {
        frame.set_cursor_position((x, y));
    }
    let viewport = finish(frame, screen, look, areas, painted, caret);
    // The native surface draws the transcript itself, so the chat has no rows to point at.
    if native { None } else { viewport }
}

/// The user entry marked in the Jump list: the first user entry whose top row is inside the
/// visible window (`top..top + rows`), else the last user entry whose top row is above `top`.
/// `None` when no user entry is in view or starts above `top`. `users` is in transcript order.
pub fn in_view_entry(top: usize, rows: usize, tops: &[usize], users: &[usize]) -> Option<usize> {
    let end = top.saturating_add(rows);
    let in_view = |entry: &usize| tops.get(*entry).is_some_and(|t| (top..end).contains(t));
    let above = |entry: &usize| tops.get(*entry).is_some_and(|&t| t < top);
    users.iter().copied().find(in_view)
        .or_else(|| users.iter().rev().copied().find(above))
}

/// The areas one frame paints into, worked out before any widget draws.
#[derive(Clone, Copy)]
struct Areas {
    screen_area: Rect,
    footer_on: bool,
    area: Rect,
    topbar_area: Rect,
    hud_top_area: Rect,
    transcript_area: Rect,
    hud_bottom_area: Rect,
    pinned_area: Rect,
    pending_area: Rect,
    strip_area: Rect,
    drawer_area: Rect,
    status_area: Rect,
    ask_area: Rect,
    approval_area: Rect,
    input_area: Rect,
    popup_area: Rect,
    hud_slot: Option<panel::HudSlot>,
    preview_card: bool,
    picker_cursor: Option<(usize, usize)>,
    popup_reserve: u16,
    /// Whether the split was made for a transcript with a scrollbar.
    bar: bool,
}

/// The lines one frame paints, worked out before any widget draws.
struct Lines {
    status_line: Option<Line<'static>>,
    popup_lines: Vec<Line<'static>>,
    approval_lines: Vec<Line<'static>>,
    ask_lines: Vec<Line<'static>>,
    pinned: pinned_card::Strip,
}

/// What the transcript paint hands on to the chrome and the finish.
struct Painted {
    topbar_places: topbar::TopbarPlaces,
    wraps: bool,
    hud_area: Option<Rect>,
    transcript_area: Rect,
    text_area: Rect,
    top: usize,
    maps: Vec<selection::RowMap>,
    targets: Vec<Option<std::sync::Arc<str>>>,
    spans: Vec<EntrySpan>,
    generation: u64,
    tops: Vec<usize>,
    bar_col: Option<u16>,
    cue: Option<Rect>,
    thumb: Option<std::ops::Range<usize>>,
    rail: Option<u16>,
    answer: Option<(Rect, usize)>,
}

/// The rows the chat's top bar, status row, queued messages, input box, slash popup, approval row, ask
/// picker, sidechat strip and `/issue` drawer take.
#[derive(Clone, Copy)]
pub struct ChromeRows {
    pub topbar: u16,
    pub status: u16,
    pub pending: u16,
    pub input: u16,
    pub popup: u16,
    pub approval: u16,
    pub ask: u16,
    pub strip: u16,
    pub drawer: u16,
}

/// What is open over the chat besides its standing chrome: the slash popup, the approval row, the ask picker,
/// the `/issue` drawer and the sidechat strip.
pub struct ChromeOverlays<'a> {
    pub popup_rows: u16,
    pub approval_rows: u16,
    /// The approval card is open to its full height, so the rows of the status, pending calls and popup
    /// give way to it.
    pub approval_full: bool,
    pub ask: Option<&'a AskView<'a>>,
    /// The `/issue` card's lines, `Some` only in the drawer shape with no `/btw` card on screen.
    pub drawer: Option<&'a [Line<'static>]>,
    /// The drawer shape has a sidechat strip to show.
    pub strip: bool,
}

impl ChromeRows {
    pub fn total(self) -> u16 {
        self.topbar
            .saturating_add(self.status)
            .saturating_add(self.pending)
            .saturating_add(self.input)
            .saturating_add(self.popup)
            .saturating_add(self.approval)
            .saturating_add(self.ask)
            .saturating_add(self.strip)
            .saturating_add(self.drawer)
    }
}

/// The chrome rows of a chat `width` cells wide and at most `max_height` rows high on `screen_area`.
/// `draft` is `None` for a view with no input box. The input box's percent cap is taken of the body
/// height the chat has with the panel closed, so a stacked panel does not shrink the box.
/// `ask` is the open picker's full height. After the standing rows, `max_height` goes to the open picker, the
/// input box's smallest form, the sidechat strip, the drawer and then extra draft rows: while a picker or a
/// drawer is open the input box takes only what is left beside the other rows, though never less than three rows.
// The arguments are the frame's inputs, which the panel view needs before a `ChatScreen` exists.
#[allow(clippy::too_many_arguments)]
pub fn chrome_rows(
    look: &Look,
    screen_area: Rect,
    width: u16,
    max_height: u16,
    draft: Option<&[String]>,
    pending: &PendingRows<'_>,
    status_shown: bool,
    footer: &FooterData,
    overlays: &ChromeOverlays<'_>,
) -> ChromeRows {
    let body = panel::body(screen_area, !look.footer.segments.is_empty());
    let input = draft.map_or(0, |draft| {
        input_box::input_box_height(
            look,
            draft,
            width,
            input_box::prompt(look),
            body.height,
            look.input_max_height_percent,
        )
        .min(max_height)
    });
    let mut rows = ChromeRows {
        topbar: topbar::rows(look, footer),
        status: if !look.redesign && status_shown {
            2
        } else {
            u16::from(status_shown || look.theme.reserve_status_row)
        },
        pending: pending::pending_height(pending),
        input,
        popup: overlays.popup_rows,
        approval: overlays.approval_rows,
        ask: 0,
        strip: 0,
        drawer: 0,
    };
    // An expanded approval card takes the status and pending rows too.
    if overlays.approval_full && overlays.approval_rows > 0 {
        rows.status = 0;
        rows.pending = 0;
    }
    // Three rows are the box's smallest form: border, one text row, border.
    let input_min = rows.input.min(3);
    // A waiting approval takes priority over an ask picker: cap it before the picker is fitted.
    let standing = ChromeRows { approval: 0, input: 0, ask: 0, ..rows }.total();
    // An expanded card leaves an open ask picker the rows it draws.
    let ask_rows = overlays.ask.map_or(0, |ask| {
        u16::try_from(ask_picker::lines(ask, width, u16::MAX, look).lines.len()).unwrap_or(u16::MAX)
    });
    let reserved = if overlays.approval_full { ask_rows } else { 0 };
    let approval_room = max_height
        .saturating_sub(standing)
        .saturating_sub(input_min)
        .saturating_sub(reserved);
    rows.approval = rows.approval.min(approval_room);
    if let Some(ask) = overlays.ask {
        let picker = ask_picker::lines(ask, width, u16::MAX, look);
        let others = ChromeRows { input: input_min, ask: 0, ..rows }.total();
        rows.ask = u16::try_from(picker.lines.len())
            .unwrap_or(u16::MAX)
            .min(max_height.saturating_sub(others));
    }
    // What is left beside the standing rows, the picker and the box's smallest form.
    let spare = max_height.saturating_sub(ChromeRows { input: input_min, ..rows }.total());
    rows.strip = u16::from(overlays.strip && spare > 0);
    if let Some(lines) = overlays.drawer.filter(|_| width >= 3) {
        let cap = spare.saturating_sub(rows.strip);
        let card = panel::issue_card_rows(lines, width, cap, &look.panel);
        let height = u16::try_from(card.len() + 2).unwrap_or(u16::MAX).min(cap);
        rows.drawer = if height < 3 { 0 } else { height };
    }
    if overlays.ask.is_some() || rows.drawer > 0 || (overlays.approval_full && rows.approval > 0) {
        // Every row but the input box's own.
        let others = ChromeRows { input: 0, ..rows }.total();
        rows.input = rows.input.min(max_height.saturating_sub(others).max(input_min));
    }
    rows
}

/// The rows from an open ask picker's top down to the bottom of the body, which a popup card leaves
/// free: those of a chat laid out as `chrome_rows` takes it, plus the `below` rows between the chat
/// rect's bottom and the body's bottom (a panel docked under the chat); 0 with no ask. The option
/// list counts while the own-answer editor is open too: it is taller than the editor, and the card
/// must not move back over the rows it left when the editor opens.
#[allow(clippy::too_many_arguments)]
pub fn ask_reserve(
    look: &Look,
    screen_area: Rect,
    width: u16,
    max_height: u16,
    draft: Option<&[String]>,
    pending: &PendingRows<'_>,
    status_shown: bool,
    footer: &FooterData,
    overlays: &ChromeOverlays<'_>,
    below: u16,
) -> u16 {
    let Some(ask) = overlays.ask else {
        // No picker: an open approval row and what is under it still take the rows a popup must keep clear.
        if overlays.approval_rows == 0 {
            return 0;
        }
        let rows = chrome_rows(look, screen_area, width, max_height, draft, pending, status_shown, footer, overlays);
        return rows
            .approval
            .saturating_add(rows.drawer)
            .saturating_add(rows.input)
            .saturating_add(rows.popup)
            .saturating_add(below);
    };
    let list = AskView { editor: None, ..ask.clone() };
    let reserve = |ask: &AskView<'_>| {
        let rows = chrome_rows(
            look,
            screen_area,
            width,
            max_height,
            draft,
            pending,
            status_shown,
            footer,
            &ChromeOverlays { ask: Some(ask), ..*overlays },
        );
        let picker_rows = max_height.saturating_sub(ChromeRows { ask: 0, ..rows }.total());
        let picker = ask_picker::lines(ask, width, picker_rows, look).lines.len();
        u16::try_from(picker)
            .unwrap_or(u16::MAX)
            .min(picker_rows)
            .saturating_add(rows.approval)
            .saturating_add(rows.drawer)
            .saturating_add(rows.input)
            .saturating_add(rows.popup)
    };
    let rows = reserve(ask).max(reserve(&list));
    if rows > 0 { rows.saturating_add(below) } else { 0 }
}

/// Works out where each part of the frame goes and which lines it shows. Nothing is drawn here.
/// `bar` says whether the transcript has a scrollbar; `None`, for a view's first frame, guesses it.
fn plan(
    screen_area: Rect,
    place: &ChatPlace<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    pinned: &[usize],
    bar: Option<bool>,
) -> (Areas, Lines) {
    // With no footer segments the footer row goes back to the chat.
    let footer_on = !look.footer.segments.is_empty();
    // Another view is the body above the footer with no session sidebar column; the main chat keeps
    // its docked panel and sidebar.
    let area = if place.view == MAIN_VIEW {
        panel::chat_area(screen_area, screen.panel, footer_on, look)
    } else {
        panel::body(screen_area, footer_on)
    };
    let status_line = status_line_with(
        screen.busy,
        screen.hint,
        look,
        area.width,
        screen.footer.decode_tps,
        // Another view passes an empty busy hint when it has no interrupt: Esc closes a lane tile.
        place.view == MAIN_VIEW || screen.busy.is_some_and(|busy| !busy.hint.is_empty()),
    );
    let popup_lines = screen
        .popup
        .map_or_else(Vec::new, |popup| popup.lines(area.width, look));
    // The approval keeps its own rows above the input box, so an open ask picker shrinks instead.
    // `chrome_rows` caps its height, so its lines are drawn after that cap, within the rows left.
    let approval_height = screen
        .approval
        .map_or(0, |row| row.lines(usize::from(area.width), usize::MAX, look).len());
    let overlays = ChromeOverlays {
        popup_rows: u16::try_from(popup_lines.len())
            .unwrap_or(u16::MAX)
            .min(area.height),
        approval_rows: u16::try_from(approval_height).unwrap_or(u16::MAX),
        approval_full: screen.approval.is_some_and(|row| row.expanded),
        ask: screen.ask.as_ref(),
        drawer: screen.issue_card.filter(|_| {
            screen.issue_shape == IssueShape::Drawer && screen.btw_card.is_none()
        }),
        strip: screen.issue_shape == IssueShape::Drawer && screen.side_strip.is_some(),
    };
    let draft = place.input.then_some(screen.input);
    let rows = chrome_rows(
        look,
        screen_area,
        area.width,
        area.height,
        draft,
        &screen.pending,
        status_line.is_some(),
        &screen.footer,
        &overlays,
    );
    let approval_lines = screen.approval.map_or_else(Vec::new, |row| {
        row.lines(usize::from(area.width), usize::from(rows.approval), look)
    });
    let popup_reserve = ask_reserve(
        look,
        screen_area,
        area.width,
        area.height,
        draft,
        &screen.pending,
        status_line.is_some(),
        &screen.footer,
        &overlays,
        panel::body(screen_area, footer_on).bottom().saturating_sub(area.bottom()),
    );
    let ChromeRows {
        topbar: topbar_h,
        status: status_h,
        pending: pending_h,
        input: input_h,
        popup: popup_h,
        approval: approval_h,
        ask: _,
        strip: strip_h,
        drawer: drawer_h,
    } = rows;
    // Classic's status row is a blank row plus the status line while shown (one reserved row
    // otherwise); the redesign keeps one row.
    // The footer row sits below the chat stack.
    // The top bar takes its rows above the transcript, so the transcript gives them up.
    // The sidechat strip is one row above the status row, drawer shape only (#131 candidate A).
    // The drawer takes layout rows above the input box, so the transcript keeps its lines above it.
    // A `/btw` card on top hides it, as it always has.
    let other_h = ChromeRows { ask: 0, ..rows }.total();
    let picker_rows = area.height.saturating_sub(other_h);
    let picker = screen
        .ask
        .as_ref()
        .map(|ask| ask_picker::lines(ask, area.width, picker_rows, look));
    let preview_card = picker.as_ref().is_some_and(|picker| picker.preview_card);
    let ask_h = picker.as_ref().map_or(0, |picker| {
        u16::try_from(picker.lines.len())
            .unwrap_or(u16::MAX)
            .min(picker_rows)
    });
    let (ask_lines, picker_cursor) = picker.map_or_else(
        || (Vec::new(), None),
        |picker| (picker.lines, picker.cursor),
    );
    let free = area.height.saturating_sub(other_h).saturating_sub(ask_h);
    // The pinned cards sit under the transcript and its bottom HUD band, above the pending rows.
    // The strip is as wide as the transcript, and takes its rows before the HUD does.
    // A card beside the transcript (`right`, or `float` with wrapping) takes its columns and a gap
    // from it, so from the strip too. Rows decide only whether the card fits, never its width, so it
    // is asked about before the strip takes any and the strip is laid out once.
    // A first frame's guess: more entries than rows usually overflow; a wrong one costs a second layout.
    let bar = bar.unwrap_or_else(|| {
        screen.scroll.overflows() || screen.entries.len() > usize::from(free)
    });
    // The redesign's margin, then the scrollbar's column and the blank one before it.
    let beside = if look.redesign { 2 } else { 0 } + if bar { 2 } else { 0 };
    let hud = |rows| {
        screen
            .panel
            .filter(|view| view.mode == PanelMode::Strip)
            .and_then(|view| panel::hud_slot(view, &look.panel, area.width, rows))
    };
    let card_cols = |slot: Option<panel::HudSlot>| {
        slot.filter(|slot| match slot.place {
            HudPlace::Right => true,
            HudPlace::Float => screen.panel.is_some_and(|view| view.hud_float_wrap),
            HudPlace::Top | HudPlace::Bottom => false,
        })
        .map_or(0, |slot| slot.size.width + 1)
    };
    let card = if pinned.is_empty() {
        0
    } else {
        card_cols(hud(free))
    };
    let strip = |card: u16| {
        pinned_card::strip(
            screen.entries,
            pinned,
            look,
            screen.expanded_bodies,
            area.width.saturating_sub(beside + card),
            free,
        )
    };
    let rows_left = |strip: &pinned_card::Strip| {
        free.saturating_sub(u16::try_from(strip.lines.len()).unwrap_or(u16::MAX))
    };
    let mut pinned_strip = strip(card);
    let hud_slot = hud(rows_left(&pinned_strip));
    // The strip left too few rows for the card, so nothing narrows the transcript.
    if card > 0 && card_cols(hud_slot) == 0 {
        pinned_strip = strip(0);
    }
    let pinned = pinned_strip;
    let pinned_h = u16::try_from(pinned.lines.len()).unwrap_or(u16::MAX);
    let band = |place| {
        hud_slot.map_or(0, |slot| {
            if slot.place == place {
                slot.size.height
            } else {
                0
            }
        })
    };
    let areas = Layout::vertical([
        Constraint::Length(topbar_h),
        Constraint::Length(band(HudPlace::Top)),
        Constraint::Min(0),
        Constraint::Length(band(HudPlace::Bottom)),
        Constraint::Length(pinned_h),
        Constraint::Length(pending_h),
        Constraint::Length(strip_h),
        Constraint::Length(status_h),
        Constraint::Length(ask_h),
        Constraint::Length(approval_h),
        Constraint::Length(drawer_h),
        Constraint::Length(input_h),
        Constraint::Length(popup_h),
    ])
    .split(area);
    let (
        topbar_area,
        hud_top_area,
        transcript_area,
        hud_bottom_area,
        pinned_area,
        pending_area,
        strip_area,
        status_area,
        ask_area,
        approval_area,
        drawer_area,
        input_area,
        popup_area,
    ) = (
        areas[0], areas[1], areas[2], areas[3], areas[4], areas[5], areas[6], areas[7], areas[8],
        areas[9], areas[10], areas[11], areas[12],
    );
    // The redesign leaves a 2-cell margin right of the transcript; its gutter is the left margin.
    let cut = |rect: Rect| {
        if look.redesign {
            Rect {
                width: rect.width.saturating_sub(2),
                ..rect
            }
        } else {
            rect
        }
    };
    let transcript_area = cut(transcript_area);
    let pinned_area = cut(pinned_area);
    (
        Areas {
            screen_area,
            footer_on,
            area,
            topbar_area,
            hud_top_area,
            transcript_area,
            hud_bottom_area,
            pinned_area,
            pending_area,
            strip_area,
            drawer_area,
            status_area,
            ask_area,
            approval_area,
            input_area,
            popup_area,
            hud_slot,
            preview_card,
            picker_cursor,
            popup_reserve,
            bar,
        },
        Lines {
            status_line,
            popup_lines,
            approval_lines,
            ask_lines,
            pinned,
        },
    )
}

/// Splits the frame and paints the top bar, the HUD slot, and the transcript: its window, its
/// selection, its scrollbar and its cue.
fn paint_transcript(
    frame: &mut Frame<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    screen_area: Rect,
    place: &ChatPlace<'_>,
    native: bool,
    pinned: &[usize],
) -> (Areas, Lines, Painted) {
    let split = |bar| plan(screen_area, place, screen, look, pinned, bar);
    let (mut areas, mut chrome) = split(transcript::settled_bar(place.view));
    let footer_on = areas.footer_on;
    let topbar_places = topbar::draw(frame, areas.topbar_area, &screen.footer, look);
    let wraps = screen.panel.is_some_and(|view| view.hud_float_wrap);

    // A scrollbar owns a column and one blank column sits before it, as in old Frank's kit. Beside
    // a docked panel the bar takes the column left of the divider, which stays the resize handle,
    // and the blank column sits before the bar as everywhere else. Whether the
    // transcript overflows is known only once it is laid out at a width, so the first split
    // takes the last frame's answer and a frame that finds it wrong splits and lays out again.
    let rail = screen
        .panel
        .and_then(|view| panel::bar_col(screen_area, view, footer_on));
    // One frame may lay the transcript out several times; each pass starts from the last frame's
    // scroll state, so only the one painted moves it.
    let scrolled = screen.scroll.clone();
    let lay = |areas: Areas, strip: &pinned_card::Strip| {
        let mut transcript_area = areas.transcript_area;
        let hud_area = areas.hud_slot.map(|slot| match slot.place {
            HudPlace::Top => areas.hud_top_area,
            HudPlace::Bottom => areas.hud_bottom_area,
            HudPlace::Float if !wraps => Rect::default(),
            HudPlace::Right | HudPlace::Float => {
                let card = Rect::new(
                    transcript_area.right() - slot.size.width,
                    transcript_area.y,
                    slot.size.width,
                    slot.size.height,
                );
                transcript_area.width -= slot.size.width + 1;
                card
            }
        });
        let layout = |bar: bool| {
            screen.scroll.restore(&scrolled);
            let taken = match (bar, rail) {
                (false, _) => 0,
                (true, Some(_)) => 2,
                (true, None) => 2,
            };
            let text_area = Rect {
                width: transcript_area.width.saturating_sub(taken),
                ..transcript_area
            };
            let window = transcript::window(
                place.view,
                screen.entries,
                screen.entry_revs,
                screen.turn_folds,
                look,
                screen.expanded_thinking,
                screen.expanded_bodies,
                text_area.width,
                screen.scroll,
                usize::from(text_area.height),
                screen.startup,
                place.user_label,
            );
            (text_area, window)
        };
        transcript::pin(place.view, &strip.entries);
        transcript::set_stats(place.view, turn_row::stats(look.redesign, screen.turn_lines));
        let (text_area, window) = layout(areas.bar);
        (hud_area, transcript_area, text_area, window)
    };
    let mut laid = lay(areas, &chrome.pinned);
    // A settled answer may disagree with its own layout (below); it is tried again only once
    // that layout changes.
    if screen.scroll.overflows() != areas.bar
        && !transcript::still_settled(place.view, screen.scroll.painted_rows())
    {
        (areas, chrome) = split(Some(!areas.bar));
        laid = lay(areas, &chrome.pinned);
        // A narrower strip wraps taller, and can then drop a blank row and end up shorter, so
        // neither answer may agree with its own layout. The bar's columns stay then, whichever
        // was guessed, so frames do not flip between the two.
        if !areas.bar && screen.scroll.overflows() {
            (areas, chrome) = split(Some(true));
            laid = lay(areas, &chrome.pinned);
        }
    }
    let bar = areas.bar;
    let (hud_area, transcript_area, text_area, mut window) = laid;
    // A selection whose rows moved or changed gets a stale generation, so it is not painted here
    // and the caller drops it.
    window.generation = transcript::hold_selection(
        place.view,
        look,
        screen.startup,
        usize::from(text_area.height),
        place.user_label,
        &window.tops,
        screen.selection.as_ref(),
    );
    // After the selection check, which can start a new generation.
    transcript::settle(place.view, bar, screen.scroll.painted_rows());
    let transcript::Window {
        top,
        mut lines,
        maps,
        links,
        targets,
        spans,
        generation,
        tops,
    } = window;
    // The classic chat only: a reply to his newest message that has scrolled wholly above the view.
    let buried = (!native && !look.redesign)
        .then(|| turn_row::buried_answer(screen.entries, screen.turn_lines))
        .flatten()
        .filter(|&(_, answer)| tops.get(answer + 1).is_some_and(|next| *next <= top));
    if let Some(selected) = screen.selection.filter(|s| s.generation == generation) {
        let paint = selection::SelectionPaint {
            bg: look.theme.selection_bg,
            fg: look.theme.selection_fg,
            bg_blend: look.theme.selection_blend,
            fg_blend: look.theme.selection_fg_blend,
        };
        selection::highlight(&mut lines, &maps, top, &selected, &paint);
    }
    if !native {
        frame.render_widget(Paragraph::new(lines), text_area);
        if look.hyperlinks {
            hyperlink::stamp(frame.buffer_mut(), text_area, &links);
        }
    }
    // The jump cue below takes the bottom row; with one row left it would share the answer's row,
    // so the cue wins and the answer has no cue or hit to show.
    let cue_on = !native && bar && !screen.scroll.is_following() && text_area.height > 0;
    // A float HUD paints over the right of the top row, the row the answer cue is on.
    let hud_cols = areas
        .hud_slot
        .filter(|slot| slot.place == HudPlace::Float && !wraps)
        .map_or(0, |slot| slot.size.width.min(text_area.width));
    let buried = buried.filter(|_| !(cue_on && text_area.height == 1));
    let answer = buried.map(|(asked, answer)| {
        let question = match screen.entries.get(asked) {
            Some(Entry::User { text, .. }) => text.lines().next().unwrap_or(""),
            _ => "",
        };
        let row = Rect {
            height: 1,
            width: text_area.width - hud_cols,
            ..text_area
        };
        let label = select_list::cut(
            &format!("↑ Answered above: {question}"),
            usize::from(row.width),
            "…",
        );
        let width = u16::try_from(visible_width(&label)).map_or(row.width, |w| w.min(row.width));
        frame.render_widget(Clear, row);
        frame.render_widget(
            Paragraph::new(Line::styled(
                label,
                Style::default().fg(Color::Indexed(look.theme.jump_to_latest_colour)),
            )),
            row,
        );
        (Rect { width, ..row }, answer)
    });
    let cue = cue_on.then(|| {
        let row = Rect {
            y: text_area.bottom() - 1,
            height: 1,
            ..text_area
        };
        let label = select_list::cut(
            &look.theme.jump_to_latest_label,
            usize::from(row.width),
            "…",
        );
        let width = u16::try_from(visible_width(&label)).map_or(row.width, |w| w.min(row.width));
        frame.render_widget(Clear, row);
        frame.render_widget(
            Paragraph::new(Line::styled(
                label,
                Style::default().fg(Color::Indexed(look.theme.jump_to_latest_colour)),
            )),
            row,
        );
        Rect { width, ..row }
    });
    let thumb = screen
        .scroll
        .thumb_span()
        .filter(|_| !native && bar && transcript_area.width > 2);
    let bar_col = thumb
        .as_ref()
        .map(|_| rail.unwrap_or(transcript_area.right() - 1));
    if let (Some(span), None) = (&thumb, rail) {
        paint_scrollbar(
            frame,
            look,
            transcript_area.right() - 1,
            transcript_area,
            span,
        );
    }

    let painted = Painted {
        topbar_places,
        wraps,
        hud_area,
        transcript_area,
        text_area,
        top,
        maps,
        targets,
        spans,
        generation,
        tops,
        bar_col,
        cue,
        thumb,
        rail,
        answer,
    };
    (areas, chrome, painted)
}

/// The status row, the pending rows, the ask picker, the approval rows, the input box and the popup.
fn paint_chrome(
    frame: &mut Frame<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    keys: (&str, &str, &str),
    areas: Areas,
    lines: Lines,
) -> Option<(u16, u16)> {
    let (newline_key, confirm_key, cancel_key) = keys;
    let Areas {
        strip_area,
        status_area,
        pinned_area,
        pending_area,
        ask_area,
        approval_area,
        input_area,
        popup_area,
        picker_cursor,
        ..
    } = areas;
    let Lines {
        status_line,
        popup_lines,
        approval_lines,
        ask_lines,
        pinned,
    } = lines;
    if strip_area.height > 0
        && let Some(line) = &screen.side_strip
    {
        frame.render_widget(Paragraph::new(line.clone()), strip_area);
    }
    if let Some(line) = status_line {
        if status_area.height == 2 {
            frame.render_widget(
                Paragraph::new(Line::default()),
                Rect {
                    height: 1,
                    ..status_area
                },
            );
            frame.render_widget(
                Paragraph::new(line),
                Rect {
                    y: status_area.y + 1,
                    height: 1,
                    ..status_area
                },
            );
        } else {
            frame.render_widget(Paragraph::new(line), status_area);
        }
    }

    if !pinned.lines.is_empty() {
        frame.render_widget(Paragraph::new(pinned.lines), pinned_area);
    }
    pending::draw_pending(frame, pending_area, &screen.pending, look);
    frame.render_widget(Paragraph::new(ask_lines), ask_area);
    if !approval_lines.is_empty() {
        frame.render_widget(Paragraph::new(approval_lines), approval_area);
    }
    // An open ask squeezes the box: show the cursor's line without remembering that window.
    let draft_empty = matches!(screen.input, [line] if line.is_empty());
    let input_cursor = (screen.ask.is_none() || !draft_empty).then_some(screen.cursor);
    let squeezed_scroll = std::cell::Cell::new(screen.input_scroll.get());
    let scroll = if screen.ask.is_some() {
        &squeezed_scroll
    } else {
        screen.input_scroll
    };
    let mut caret = input_box::draw_input_box(
        frame,
        input_area,
        look,
        &screen.footer,
        screen.input,
        screen.input_keywords,
        input_cursor,
        screen.vim.as_ref(),
        scroll,
        newline_key,
        confirm_key,
        cancel_key,
        screen.composer_focused,
    );
    if screen.ask.is_some() {
        caret = None;
        frame.buffer_mut().set_style(
            input_area,
            Style::default().add_modifier(look.ask_input_style),
        );
    }
    if let Some((row, col)) = picker_cursor {
        let row = u16::try_from(row).unwrap_or(u16::MAX);
        if row < ask_area.height {
            let col = u16::try_from(col)
                .unwrap_or(u16::MAX)
                .min(ask_area.width.saturating_sub(1));
            caret = Some((ask_area.x + col, ask_area.y + row));
        }
    }
    frame.render_widget(Paragraph::new(popup_lines), popup_area);
    caret
}

/// The HUD, the card over the transcript, the footer, and the viewport the pointer and the effects read.
fn finish(
    frame: &mut Frame<'_>,
    screen: &ChatScreen<'_>,
    look: &Look,
    areas: Areas,
    painted: Painted,
    caret: Option<(u16, u16)>,
) -> Option<Viewport> {
    let Painted {
        topbar_places,
        wraps,
        mut hud_area,
        transcript_area,
        text_area,
        top,
        maps,
        targets,
        spans,
        generation,
        tops,
        bar_col,
        cue,
        thumb,
        rail,
        answer,
    } = painted;
    let Areas {
        screen_area,
        footer_on,
        area,
        input_area,
        popup_area,
        ask_area,
        status_area,
        drawer_area,
        preview_card,
        hud_slot,
        popup_reserve,
        ..
    } = areas;
    if let Some(slot) = hud_slot.filter(|slot| slot.place == HudPlace::Float && !wraps) {
        let width = slot.size.width.min(text_area.width);
        hud_area = Some(Rect::new(
            text_area.right() - width,
            text_area.y,
            width,
            slot.size.height.min(text_area.height),
        ));
    }
    let mut hud = None;
    if let Some(view) = screen.panel
        && view.mode == PanelMode::Strip
    {
        hud = hud_area.and_then(|area| panel::draw_hud(frame, area, view, look));
    }
    if let (Some(span), Some(x)) = (&thumb, rail) {
        paint_scrollbar(frame, look, x, transcript_area, span);
    }
    let covered = screen
        .btw_card
        .and_then(|lines| {
            let below = hud
                .filter(|_| hud_slot.is_some_and(|slot| slot.place == HudPlace::Float))
                .map_or(transcript_area, |card| Rect {
                    y: card.rect.bottom(),
                    height: transcript_area.bottom().saturating_sub(card.rect.bottom()),
                    ..transcript_area
                });
            panel::draw_btw_card(frame, below, lines, &look.panel)
        })
        .or_else(|| {
            // The drawer paints in its own layout rows; the popup stays centred over the transcript.
            let card_area = match screen.issue_shape {
                IssueShape::Drawer => drawer_area,
                IssueShape::Popup => transcript_area,
            };
            screen.issue_card.and_then(|lines| {
                panel::draw_issue_card(
                    frame,
                    card_area,
                    lines,
                    &look.panel,
                    screen.issue_shape,
                    footer_on,
                    popup_reserve,
                )
            })
        });
    let footer_slot = footer::draw_footer(
        frame,
        Rect {
            x: area.x,
            width: area.width,
            ..panel::footer_row(screen_area, footer_on)
        },
        &screen.footer,
        look,
    );
    let places = FxPlaces {
        screen: screen_area,
        text: text_area,
        input: input_area,
        startup: screen
            .startup
            .as_ref()
            .map(|_| look.startup_lettering.logo_area(text_area, top)),
        popup: screen.popup.map(|_| popup_area),
        ask: screen.ask.as_ref().map(|_| ask_area),
        panel: screen.panel.and_then(|view| match view.mode {
            PanelMode::Strip => hud.map(|card| card.rect),
            _ => panel::panel_area(screen_area, view, footer_on),
        }),
        tab: screen
            .fx
            .get(FxSurface::TabSwitch)
            .zip(screen.panel)
            .and_then(|(tab, view)| {
                panel::tab_rect(screen_area, view, &look.panel, tab, footer_on)
            }),
        footer_activity: footer_slot.zip(footer::activity_colour(&screen.footer, look)),
        topbar_bars: topbar_places.usage_bars,
        status: status_area,
    };
    let tabs = topbar_places.tabs;
    Some(Viewport {
        area: text_area,
        top,
        maps,
        targets,
        generation,
        tops,
        covered,
        fx: fx_targets(&places, &screen.fx, &spans),
        pending_tools: pending_tools(screen.entries, &spans),
        caret,
        preview: preview_card.then(|| Rect {
            x: ask_area.x + 1,
            y: ask_area.y + 1,
            width: ask_area.width.saturating_sub(2),
            height: ask_picker::PREVIEW_ROWS - 2,
        }),
        bar: bar_col,
        cue,
        answer,
        hud: hud.map(|card| card.rect),
        hud_unclipped: hud.map_or(0, |card| card.unclipped_rows),
        hud_place: hud.and(hud_slot.map(|slot| slot.place)),
        tabs,
    })
}

/// The rects this frame's effects can play over. A surface whose thing is not on screen has none.
struct FxPlaces {
    screen: Rect,
    text: Rect,
    input: Rect,
    /// The startup logo's letter rows, when the startup block is drawn.
    startup: Option<Rect>,
    popup: Option<Rect>,
    ask: Option<Rect>,
    panel: Option<Rect>,
    tab: Option<Rect>,
    /// The footer's activity slot and the colour it shows its activity in.
    footer_activity: Option<(Rect, u8)>,
    /// The top bar's usage bars, in window order. Empty when the bar draws no usage bars.
    topbar_bars: Vec<Rect>,
    /// The status row. It is empty when no row is drawn, so a surface on it has no target.
    status: Rect,
}

/// This frame's target for every surface that has somewhere to play, by `FxSurface::place`. A
/// panel closing has no rect here: the runner plays it over the rect the panel last had.
fn fx_targets(places: &FxPlaces, anchors: &FxAnchors, spans: &[EntrySpan]) -> FxTargets {
    let mut targets = FxTargets::new();
    for surface in FxSurface::ALL {
        let rect = match surface.place() {
            Place::Screen => Some(places.screen),
            Place::Region => match surface {
                FxSurface::Startup => places.startup,
                FxSurface::PopupOpen => places.popup,
                FxSurface::AskPicker => places.ask,
                FxSurface::PanelOpen | FxSurface::NewRow => places.panel,
                FxSurface::FooterActivity => places.footer_activity.map(|(area, _)| area),
                FxSurface::Compacting => Some(places.status),
                _ => None,
            },
            Place::Entry => match anchors.get(surface) {
                Some(entry) => entry_rect(places.text, spans, entry, anchors.part(surface)),
                None => (surface == FxSurface::NewMessage).then_some(places.input),
            },
            Place::Tab => places.tab,
            Place::TopbarBar => anchors
                .get(surface)
                .and_then(|bar| places.topbar_bars.get(bar).copied()),
        };
        if let Some(area) = rect.filter(|area| area.area() > 0) {
            targets.set(
                surface,
                FxTarget {
                    area,
                    from_left: area.x == places.screen.x,
                },
            );
        }
    }
    if let Some((_, colour)) = places.footer_activity {
        targets.set_colour(FxSurface::FooterActivity, colour);
    }
    targets
}

/// The pending tool cards among the window's spans, each with its span.
fn pending_tools(entries: &[Entry], spans: &[EntrySpan]) -> Vec<(String, EntrySpan)> {
    spans
        .iter()
        .filter_map(|span| match entries.get(span.entry)? {
            Entry::Tool(card) if card.status == ToolStatus::Pending => {
                Some((card.id.clone(), *span))
            }
            _ => None,
        })
        .collect()
}

/// The painted cells of transcript entry `entry`, narrowed to `part`. `None` when the entry is off
/// the window, or when the part is not on screen.
fn entry_rect(text: Rect, spans: &[EntrySpan], entry: usize, part: FxPart) -> Option<Rect> {
    let span = spans.iter().find(|span| span.entry == entry)?;
    part_rect(text, span, part)
}

/// The painted cells of one entry's `span`, narrowed to `part`. `None` when the part is not on
/// screen: a header whose first row has scrolled off, or the body of an entry one row high.
pub(crate) fn part_rect(text: Rect, span: &EntrySpan, part: FxPart) -> Option<Rect> {
    let (first, rows) = match part {
        FxPart::Whole => (span.first, span.rows),
        FxPart::Header if span.head => (span.first, 1),
        FxPart::Header => return None,
        // The head row has scrolled off above the window, so the first visible row is already a
        // body row.
        FxPart::Body if !span.head => (span.first, span.rows),
        FxPart::Body if span.rows >= 2 => (span.first + 1, span.rows - 1),
        FxPart::Body => return None,
    };
    let row = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    Some(
        Rect::new(
            text.x,
            text.y.saturating_add(row(first)),
            text.width,
            row(rows),
        )
        .intersection(text),
    )
}

