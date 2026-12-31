//! The side panel's layout: the HUD card, and the rects and strip cells for the docked or popup
//! column. The column itself is drawn by `sidebar`; frank-chat-state builds the titles and
//! rows, and this module says where they go.

use std::sync::{Mutex, MutexGuard};

use ratatui::{
    Frame,
    buffer::{Buffer, CellDiffOption, CellWidth},
    layout::{Position, Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::look::{Look, PanelLook};
use frank_tui::utils::{
    normalize_terminal_output, strip_terminal_sequences, visible_width,
    wrap_text_with_ansi,
};
use frank_fmt::text::fill;
use crate::hud::{InboxLine, InboxView, MailView};

/// Cells from the divider column to the panel column. The panel's right edge is the screen's right edge.
pub const PANEL_OFFSET: u16 = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PanelMode {
    #[default]
    Closed,
    Strip,
    Docked,
    Popup,
}

impl PanelMode {
    /// The mode a `/panel` argument names, or `None` for anything else.
    pub fn from_arm(arm: &str) -> Option<Self> {
        match arm {
            "min" => Some(Self::Strip),
            "dock" => Some(Self::Docked),
            "pop" => Some(Self::Popup),
            "off" => Some(Self::Closed),
            _ => None,
        }
    }

    /// The word `/panel` takes for this mode, the inverse of `from_arm`.
    pub fn arm(self) -> &'static str {
        match self {
            Self::Closed => "off",
            Self::Strip => "min",
            Self::Docked => "dock",
            Self::Popup => "pop",
        }
    }

    pub fn open(self) -> bool {
        self != Self::Closed
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Strip => "strip",
            Self::Docked => "docked",
            Self::Popup => "popup",
        }
    }
}

/// Where the minimised panel sits against the transcript: a card floating over its top-right
/// corner, a column at its right that the transcript gives up for its full height, or rows
/// above or below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudPlace {
    Float,
    Right,
    Top,
    Bottom,
}

/// Where the `/issue` side question's card sits: a full-width box at the foot of the transcript, or a
/// centred popup over the screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IssueShape {
    #[default]
    Drawer,
    Popup,
}

/// One running agent the HUD lists under its inbox: its name, its elapsed time (`-` when unknown) and the live line under it (None when the agent has no last event).
#[derive(Debug, Clone, PartialEq)]
pub struct HudAgent {
    pub name: String,
    pub elapsed: String,
    pub live: Option<String>,
}

/// What the panel shows for one frame. frank-chat-state fills it from the panel snapshot and the settings.
#[derive(Debug, Clone, PartialEq)]
pub struct PanelView {
    pub mode: PanelMode,
    /// Index into `titles`.
    pub tab: usize,
    /// Requested docked column width, unclamped.
    pub cols: u16,
    /// Whether the docked column is wide, which takes old Frank's wide width instead of `cols`.
    pub wide: bool,
    /// Maximum HUD width, including its border.
    pub hud_cols: u16,
    /// Where the HUD's room is reserved.
    pub hud_place: HudPlace,
    /// Whether a float card takes its columns from the transcript (panel.hudFloatWrap). Off, the card overlays the transcript's top-right corner at full transcript width.
    pub hud_float_wrap: bool,
    /// Whether the HUD stays drawn while the selected tab has no rows.
    pub hud_show_empty: bool,
    /// Whether the HUD is held back while a `frank panel` program is attached to the daemon. An open decision still draws it.
    pub hud_yields: bool,
    /// Smallest docked column.
    pub min_cols: u16,
    /// Smallest chat beside a docked column.
    pub chat_min_cols: u16,
    /// Popup box width and height, as a percent of the chat area.
    pub popup_percent: u16,
    /// Whether the Inbox reading view is open, which gives a panel stacked under the chat more rows.
    pub reading_view: bool,
    /// Stacked panel height while the reading view is open, as a percent of the body.
    pub reading_height_percent: u16,
    /// Rows the chat (transcript and input) keeps above a stacked panel in the reading view.
    pub reading_chat_rows: u16,
    /// Rows the chat above a stacked panel needs for its top bar, status row, queued messages and input box.
    /// For a popup, the rows from the open ask picker's top down to the bottom of the chat, 0 with no ask.
    pub chat_rows: u16,
    /// Tab titles in tab order.
    pub titles: Vec<String>,
    /// The selected tab's rows, top first, unscrolled.
    pub rows: Vec<Line<'static>>,
    /// Per `rows` line: whether a click on it opens its lane (an Agents-tab agent row). Empty when the tab opens none.
    pub open_rows: Vec<bool>,
    /// Whether `rows[0]` is the where-it-runs status line: the Tern aside draws it as a status, not a row.
    pub where_runs: bool,
    /// First visible row.
    pub scroll: usize,
    /// Whether to draw the HUD progress strip.
    pub hud_progress_strip: bool,
    /// The HUD progress strip text to display, if hud_progress_strip is true.
    pub hud_strip_text: Option<String>,
    /// The HUD tabs, as a list of tab ids from the settings.
    pub hud_tabs: Vec<String>,
    /// The selected HUD tab index in hud_tabs, or 0 if empty.
    pub hud_selected_tab: usize,
    /// Title of each HUD tab, parallel to hud_tabs.
    pub hud_tab_titles: Vec<String>,
    /// One-line summary of the selected HUD tab, drawn above its rows when the HUD has a tab row.
    pub hud_summary: Option<String>,
    /// The decision inbox the HUD strip lists: nothing is drawn while `open` is 0 or this is `None`.
    pub inbox: Option<InboxView>,
    /// The hub mail the Inbox tab lists; the chat sets each row's read flag.
    pub mail: Option<MailView>,
    /// The running agents the HUD lists under the inbox. frank-chat-state fills it only when `hud_tabs` names agents and the selected HUD tab is not agents; empty otherwise.
    pub hud_agents: Vec<HudAgent>,
}

/// How a docked panel sits: beside the chat with a divider, or under it.
enum Dock {
    Side { divider: u16, panel: Rect },
    Stacked { panel: Rect },
}

impl Dock {
    fn panel(&self) -> Rect {
        match *self {
            Self::Side { panel, .. } | Self::Stacked { panel } => panel,
        }
    }
}

/// The screen above the footer row. The footer row is the last row of `area` when `footer` is set;
/// with no footer segments the body keeps that row.
pub(super) fn body(area: Rect, footer: bool) -> Rect {
    Rect::new(
        area.x,
        area.y,
        area.width,
        area.height.saturating_sub(u16::from(footer)),
    )
}

/// The footer row: the last row of `area` when `footer` is set, no row otherwise.
pub fn footer_row(area: Rect, footer: bool) -> Rect {
    Rect::new(
        area.x,
        area.y + area.height.saturating_sub(1),
        area.width,
        area.height.min(u16::from(footer)),
    )
}

/// The strip row of a rect: its top row.
fn strip_row(rect: Rect) -> Rect {
    Rect::new(rect.x, rect.y, rect.width, rect.height.min(1))
}

/// The chat's rect and the docked panel's dock, when the mode is docked. Beside the chat, the chat
/// keeps one blank gap column left of the divider. Stacked, the panel takes the bottom rows (a third
/// of the body, six to twelve) and the chat keeps the rows above. With the Inbox reading view open
/// the panel grows to `reading_height_percent` of the body while the chat keeps `reading_chat_rows`,
/// never below that height. In both cases the chat keeps at least four rows, even when
/// `reading_chat_rows` is smaller. When the chat needs more (`chat_rows`, which includes the open ask
/// picker, slash popup and approval rows), the panel gives those rows back, keeping at least one row, its
/// tab row. `None` otherwise.
fn dock(area: Rect, view: &PanelView, footer: bool) -> Option<(Rect, Dock)> {
    if view.mode != PanelMode::Docked {
        return None;
    }
    let body = body(area, footer);
    if is_stacked(area.width, view) {
        // sidebar paints the docked column and draws its own content, so v2 row counts do not size it.
        let mut panel_height = (body.height / 3).clamp(6, 12);
        if view.reading_view {
            let wanted = u32::from(body.height) * u32::from(view.reading_height_percent) / 100;
            let room = body.height.saturating_sub(view.reading_chat_rows);
            panel_height = panel_height.max(u16::try_from(wanted).unwrap_or(u16::MAX).min(room));
        }
        // The chat keeps its top bar row and the input box's three rows, or the input loses its text row.
        let panel_height = panel_height
            .min(body.height.saturating_sub(4))
            .min(body.height.saturating_sub(view.chat_rows).max(1));
        let chat_height = body.height - panel_height;
        let chat = Rect::new(body.x, body.y, body.width, chat_height);
        let panel = Rect::new(
            body.x,
            body.y + chat_height,
            body.width,
            panel_height,
        );
        return Some((chat, Dock::Stacked { panel }));
    }
    let cols = clamp_cols(
        if view.wide { wide_cols(area.width) } else { view.cols },
        area.width,
        view,
    );
    let divider = area.x + area.width - cols - PANEL_OFFSET;
    // The gap column keeps the scrollbar and the input border off the divider rule.
    let chat = Rect::new(area.x, area.y, divider - area.x - 1, body.height);
    let panel = Rect::new(divider + PANEL_OFFSET, area.y, cols, body.height);
    Some((chat, Dock::Side { divider, panel }))
}

/// Adds DIM to every cell of `buf` outside `card`, so the transcript behind the popup recedes. The
/// card's own cells are left alone.
pub fn dim_outside(buf: &mut Buffer, card: Rect) {
    let area = buf.area;
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if !card.contains(Position::new(x, y)) {
                buf[(x, y)].modifier.insert(Modifier::DIM);
            }
        }
    }
}

/// The popup card: `width_percent` of the chat body's width by `height_percent` of its height,
/// centred, at least 60 by 15, or the whole body when smaller. The side panel passes
/// `panel.popupPercent` for both; the `/issue` card passes 70 and 60, its fixed size.
/// Old Frank's `panel_popup_rect` (its `crates/frank_tui/src/ratatui_scene.rs`) was the lift for the
/// 70 by 60 card. `MIN_W` and `MIN_H` stay here. At heights too small for the
/// card and the input box both, the card gives the rows back so the input box's smallest form stays
/// below it, from a six-row body up; under that the card keeps its three rows.
///
/// `reserve` is the rows at the bottom of the body an open ask picker, or an open approval row, and
/// everything under them take; 0 with neither. The card moves up first and gets shorter only when it does not fit above them, down
/// to no rows.
pub fn popup_card(
    area: Rect,
    footer: bool,
    reserve: u16,
    width_percent: u16,
    height_percent: u16,
) -> Rect {
    let body = body(area, footer);
    if body.is_empty() {
        return body;
    }
    // Look floors. Do not move unless the user asks.
    const MIN_W: u16 = 60;
    const MIN_H: u16 = 15;
    // The input box's smallest form (border, one text row, border) stays below the card.
    const INPUT_ROWS: u16 = 3;
    let below = reserve.max(INPUT_ROWS);
    // With no ask the card never drops under three rows.
    let floor = if reserve == 0 { 3 } else { 0 };
    // Clamp in u32 before narrowing: a percent above 100 must not wrap a u16.
    let width = (u32::from(body.width) * u32::from(width_percent) / 100)
        .min(u32::from(body.width)) as u16;
    let width = width.clamp(MIN_W.min(body.width), body.width);
    let height = (u32::from(body.height) * u32::from(height_percent) / 100)
        .min(u32::from(body.height)) as u16;
    let height = height
        .clamp(MIN_H.min(body.height), body.height)
        .min(body.height.saturating_sub(below).max(floor));
    let top = (body.y + (body.height - height) / 2)
        .min(body.bottom().saturating_sub(below.saturating_add(height)))
        .max(body.y);
    Rect::new(
        body.x + (body.width - width) / 2,
        top,
        width,
        height,
    )
}

/// The rect the open panel fills, whose top row is its strip. `None` when closed, and for a popup an
/// open ask picker leaves no row of tab content: that card is not drawn.
pub fn panel_area(area: Rect, view: &PanelView, footer: bool) -> Option<Rect> {
    match view.mode {
        PanelMode::Closed => None,
        PanelMode::Strip => None,
        PanelMode::Docked => dock(area, view, footer).map(|(_, dock)| dock.panel()),
        PanelMode::Popup => {
            let inner = Block::default()
                .borders(Borders::ALL)
                .inner(popup_card(
                    area,
                    footer,
                    view.chat_rows,
                    view.popup_percent,
                    view.popup_percent,
                ));
            // Under an ask a card with no rows is not drawn.
            (view.chat_rows == 0 || inner.height > 0).then_some(inner)
        }
    }
}

/// The cells a tab's rows are laid out in, which is what the painter clips them to: the docked column's
/// or the popup's body, or the minimised card's inner width, less its border and no wider than the screen.
/// A tab that wraps its own text to this width wraps where the painter would otherwise cut it.
/// `text_width` is the transcript text width the screen lays the transcript out in (its scrollbar's
/// columns taken out): a non-wrapping float card is laid out no wider than that, and never over the
/// scrollbar, so the rows must be laid out no wider either.
pub fn body_width(area: Rect, view: &PanelView, footer: bool, text_width: u16) -> u16 {
    // A float card that fell back to the top is at least as wide as these rows.
    if view.mode == PanelMode::Strip
        && view.hud_place == HudPlace::Float
        && !view.hud_float_wrap
    {
        let laid = hud_width(view, area.width).min(text_width);
        return hud_width(view, laid).saturating_sub(2);
    }
    panel_area(area, view, footer).map_or_else(
        || hud_width(view, area.width).saturating_sub(2),
        |rect| rect.width,
    )
}

/// The chat's rect: a docked panel takes its share, else the body above the footer less the column.
pub fn chat_area(area: Rect, view: Option<&PanelView>, footer: bool, look: &Look) -> Rect {
    if let Some((chat, _)) = view.and_then(|view| dock(area, view, footer)) { return chat; }
    super::sidebar::sidebar_area(area, view, footer, look).map_or_else(|| body(area, footer), |s| Rect { width: s.x.saturating_sub(area.x + 1), ..body(area, footer) })
}

/// Old Frank's wide column width: the screen less 20 cells, capped at two thirds of it. Lifted from
/// `crates/frank_chat/src/ui/column.rs`, `layout`, which picks it for `wide`.
fn wide_cols(width: u16) -> u16 {
    width.saturating_sub(20).min(width.saturating_mul(2) / 3)
}

/// The widest docked column the screen leaves beside the chat, or `None` when the screen is too
/// narrow for a column at all, so the panel stacks under the chat.
fn side_room(area_width: u16, view: &PanelView) -> Option<u16> {
    side_room_for(area_width, view.min_cols, view.chat_min_cols)
}

fn side_room_for(area_width: u16, min_cols: u16, chat_min_cols: u16) -> Option<u16> {
    let beside_chat = chat_min_cols.saturating_add(PANEL_OFFSET).saturating_add(1);
    (area_width >= beside_chat.saturating_add(min_cols)).then(|| area_width - beside_chat)
}

/// The docked column width the wide layout gives on a screen `area_width` cells wide, for the
/// column minimum `min_cols` and the chat's `chat_min_cols`; `None` when the screen stacks the
/// panel, where the wide flag changes no width.
pub fn wide_panel_cols(area_width: u16, min_cols: u16, chat_min_cols: u16) -> Option<u16> {
    let room = side_room_for(area_width, min_cols, chat_min_cols)?;
    Some(wide_cols(area_width).max(min_cols).min(room))
}

/// Whether a docked panel stacks under the chat on a screen `area_width` cells wide.
pub fn is_stacked(area_width: u16, view: &PanelView) -> bool {
    side_room(area_width, view).is_none()
}

/// The docked column width the screen can give: at least the column minimum, and at most what leaves
/// the chat its minimum beside the divider and the gap. A stacked screen has no room, so its bound is
/// zero; `cols` then rises to `min_cols` again on the next side-by-side layout, as it did before.
pub fn clamp_cols(cols: u16, area_width: u16, view: &PanelView) -> u16 {
    cols.max(view.min_cols)
        .min(side_room(area_width, view).unwrap_or(0))
}

/// The absolute column of the chat's divider, when a docked panel sits beside the chat.
pub fn divider_col(area: Rect, view: &PanelView, footer: bool) -> Option<u16> {
    match dock(area, view, footer)?.1 {
        Dock::Side { divider, .. } => Some(divider),
        Dock::Stacked { .. } => None,
    }
}

/// The scrollbar's column beside a docked panel: the chat's last column, two left of the divider, so
/// the gap column stays blank between it and the divider rule. The divider stays the resize handle and
/// the two gestures never share a column. `None` when the panel is not docked beside the chat.
pub fn bar_col(area: Rect, view: &PanelView, footer: bool) -> Option<u16> {
    divider_col(area, view, footer).map(|divider| divider.saturating_sub(2))
}

/// The absolute row of the strip, or `None` when the panel is closed. Popup gives the row inside its border.
pub fn strip_y(area: Rect, view: &PanelView, footer: bool) -> Option<u16> {
    panel_area(area, view, footer).map(|rect| rect.y)
}

/// The rows under the strip, or `None` when the panel is closed or has no body.
pub fn body_rect(area: Rect, view: &PanelView, footer: bool) -> Option<Rect> {
    let rect = panel_area(area, view, footer)?;
    (rect.height > 1).then(|| Rect::new(rect.x, rect.y + 1, rect.width, rect.height - 1))
}

/// The strip's items in strip order, each with the cells it covers on the strip row. A tab is
/// `Some(index)`, an overflow mark `None`.
fn strip_cells(
    area: Rect,
    view: &PanelView,
    look: &PanelLook,
    footer: bool,
) -> Vec<(Option<usize>, Rect)> {
    let Some(panel) = panel_area(area, view, footer) else {
        return Vec::new();
    };
    let strip = strip_row(panel);
    let separator = visible_width(&look.theme.panel_tab_separator);
    let mut x = usize::from(strip.x);
    let mut cells = Vec::new();
    for (index, (tab, text)) in strip_window(view, usize::from(strip.width), look)
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            x += separator;
        }
        let width = visible_width(&text);
        cells.push((
            tab,
            Rect::new(
                u16::try_from(x).unwrap_or(u16::MAX),
                strip.y,
                u16::try_from(width).unwrap_or(u16::MAX),
                strip.height,
            ),
        ));
        x += width;
    }
    cells
}

/// The tab under `column` on the strip row, or `None` when the column is off every tab or mark.
pub fn tab_at(
    area: Rect,
    view: &PanelView,
    column: u16,
    look: &PanelLook,
    footer: bool,
) -> Option<usize> {
    strip_cells(area, view, look, footer)
        .into_iter()
        .find(|(_, cell)| (cell.left()..cell.right()).contains(&column))
        .and_then(|(tab, _)| tab)
}

/// The cells tab `tab`'s title covers on the strip row, or `None` when the panel is closed or the
/// strip has cut that tab off.
pub fn tab_rect(
    area: Rect,
    view: &PanelView,
    look: &PanelLook,
    tab: usize,
    footer: bool,
) -> Option<Rect> {
    strip_cells(area, view, look, footer)
        .into_iter()
        .find_map(|(item, cell)| (item == Some(tab)).then_some(cell))
}

fn colour(index: u8) -> Style {
    Style::default().fg(Color::Indexed(index))
}

fn overflow(look: &PanelLook, hidden: usize) -> String {
    fill(
        &look.theme.panel_tab_overflow,
        &[("count", &hidden.to_string())],
    )
}

fn tab_label(look: &PanelLook, index: usize, title: &str) -> String {
    let numeral = look
        .theme
        .panel_tab_numerals
        .get(index)
        .cloned()
        .unwrap_or_else(|| superscript(index + 1));
    fill(
        &look.theme.panel_tab_number_format,
        &[("n", numeral.as_str()), ("title", title)],
    )
}

/// A place number in superscript digits, for a tab past the configured `panelTabNumerals`.
fn superscript(place: usize) -> String {
    const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
    place
        .to_string()
        .chars()
        .filter_map(|digit| digit.to_digit(10))
        .map(|digit| DIGITS[digit as usize])
        .collect()
}

/// The strip's items for one row, cut to what fits `width`. The window always holds the selected
/// tab. Each side that hides tabs gets one overflow mark counting only the tabs on that side.
fn strip_window(view: &PanelView, width: usize, look: &PanelLook) -> Vec<(Option<usize>, String)> {
    let count = view.titles.len();
    if count == 0 {
        return Vec::new();
    }
    let tab = view.tab.min(count - 1);
    let separator = visible_width(&look.theme.panel_tab_separator);
    let labels: Vec<String> = (0..count)
        .map(|index| tab_label(look, index, &view.titles[index]))
        .collect();
    let build = |lo: usize, hi: usize| {
        let mut items = Vec::new();
        if lo > 0 {
            items.push((None, overflow(look, lo)));
        }
        items.extend((lo..hi).map(|index| (Some(index), labels[index].clone())));
        if hi < count {
            items.push((None, overflow(look, count - hi)));
        }
        items
    };
    let fits = |items: &[(Option<usize>, String)]| {
        let text: usize = items.iter().map(|(_, text)| visible_width(text)).sum();
        text + separator * items.len().saturating_sub(1) <= width
    };
    for lo in 0..=tab {
        for hi in (tab + 1..=count).rev() {
            let items = build(lo, hi);
            if fits(&items) {
                return items;
            }
        }
    }
    vec![(Some(tab), labels[tab].clone())]
}

/// The selected tab's rows under the strip, scrolled to `scroll`, or the empty text. A row wider
/// than `width` is cut to it with an ellipsis, so a tab whose columns do not fit narrows rather than
/// being chopped mid-cell by the painter. The usize is how many of the returned rows were wider
/// than `width` before they were cut. `notice` off leaves out the `…N more` row: the HUD card turns
/// it off when its own last row counts the hidden rows.
pub(super) fn body_window(
    view: &PanelView,
    height: usize,
    width: usize,
    look: &Look,
    notice: bool,
) -> (Vec<Line<'static>>, usize) {
    if view.rows.is_empty() {
        let line = Line::from(Span::styled(
            look.panel.theme.panel_empty.clone(),
            colour(look.panel.theme.panel_tab_dim),
        ));
        return (vec![line.clone()], usize::from(line.width() > width));
    }
    // The HUD's Inbox tab starts at its cursor item, so no earlier item's digits stay on screen.
    let first = if hud_shows_inbox(view) {
        view.scroll
    } else {
        view.scroll.min(view.rows.len().saturating_sub(height))
    };
    // Rows past the window fold into one `…N more` row that takes the window's last row.
    let fold = notice && height > 0 && view.rows.len() > first + height;
    let take = if fold { height - 1 } else { height };
    let hidden = view.rows.len().saturating_sub(first + take);
    let mut rows: Vec<Line<'static>> = view.rows.iter().skip(first).take(take).cloned().collect();
    let unclipped = rows.iter().filter(|row| row.width() > width).count();
    if fold {
        rows.push(more_line(hidden, look));
    }
    let lines = rows
        .into_iter()
        .map(|row| clip_row(row, width, &look.theme.ellipsis))
        .collect();
    (lines, unclipped)
}

/// The `…N more` row standing for `hidden` rows that a window cannot hold.
pub(super) fn more_line(hidden: usize, look: &Look) -> Line<'static> {
    let more = look
        .panel
        .theme
        .panel_todo_card_more
        .replace("{count}", &hidden.to_string());
    Line::from(Span::styled(more, colour(look.panel.theme.panel_tab_dim)))
}

/// One row cut to `width` cells, ending in `ellipsis` when anything was dropped. The ellipsis's
/// cells come out of `width`, so the cut row still fills at most `width`.
pub(super) fn clip_row(line: Line<'static>, width: usize, ellipsis: &str) -> Line<'static> {
    if width == 0 || line.width() <= width {
        return line;
    }
    let budget = width.saturating_sub(ellipsis.width());
    let mut spans = Vec::new();
    let mut used = 0;
    let mut cut_style = Style::default();
    for span in line.spans {
        let span_width = span.width();
        if used + span_width <= budget {
            used += span_width;
            spans.push(span);
            continue;
        }
        let text = prefix_within(&span.content, budget - used);
        cut_style = span.style;
        spans.push(Span::styled(text.to_owned(), span.style));
        break;
    }
    spans.push(Span::styled(ellipsis.to_owned(), cut_style));
    Line::from(spans)
}

/// The longest whole-grapheme prefix of `text` that fits in `max` cells. Span text is drawn by
/// ratatui, which would print an appended SGR reset as literal cells, so this never adds escapes.
fn prefix_within(text: &str, max: usize) -> &str {
    let mut used = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        used += grapheme.width();
        if used > max {
            return &text[..at];
        }
    }
    text
}

/// A piece of an inbox item's card rows: its title, its default, or the `n label` pair of one option.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Title,
    Default,
    Option(usize),
}

/// The rows one inbox item takes in a card `width` cells wide, each a run of `(part, text)` pieces.
/// An item that is not the cursor takes one row: its title and default, which `clip_row` cuts when it
/// is too wide. The cursor item takes its title, default and `  <n> <label>` pairs on one row when all of
/// it fits. When it does not, the title keeps the first row and the default and the pairs are packed
/// whole onto the rows after it; only a pair wider than `width` is cut across rows.
fn item_rows(item: &InboxLine, width: usize, cursor: bool) -> Vec<Vec<(Part, String)>> {
    let mut pieces: Vec<(Part, String)> = Vec::new();
    if let Some(default) = &item.default_option {
        pieces.push((Part::Default, format!("  [default: {default}]")));
    }
    if cursor {
        pieces.extend(item.options.iter().enumerate().map(|(position, label)| {
            (Part::Option(position), format!("  {} {label}", position + 1))
        }));
    }
    let whole = item.title.width() + pieces.iter().map(|(_, text)| text.width()).sum::<usize>();
    if !cursor || whole <= width {
        let mut row = vec![(Part::Title, item.title.clone())];
        row.extend(pieces);
        return vec![row];
    }
    let mut rows = vec![vec![(Part::Title, item.title.clone())]];
    let mut row: Vec<(Part, String)> = Vec::new();
    let mut used = 0;
    for (part, text) in pieces {
        // The default is not a pair, so it is never cut across rows.
        let chunks = match part {
            Part::Option(_) => cut_to_width(text, width),
            _ => vec![text],
        };
        for chunk in chunks {
            let cells = chunk.width();
            if !row.is_empty() && used + cells > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            used += cells;
            row.push((part, chunk));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// `text` cut into pieces of at most `width` cells at grapheme boundaries; a grapheme wider than
/// `width` is a piece of its own. Text that fits is one piece, whole.
fn cut_to_width(text: String, width: usize) -> Vec<String> {
    if text.width() <= width {
        return vec![text];
    }
    let mut pieces = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let mut end = prefix_within(rest, width).len();
        if end == 0 {
            end = rest.graphemes(true).next().map_or(rest.len(), str::len);
        }
        let (piece, tail) = rest.split_at(end);
        pieces.push(piece.to_owned());
        rest = tail;
    }
    pieces
}

/// The card `draw_hud` drew: its rect, and how many of its painted rows were wider than the card's
/// content width before being cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudCard {
    pub rect: Rect,
    pub unclipped_rows: usize,
}

/// The room the HUD takes from the transcript and where it sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudSlot {
    pub place: HudPlace,
    pub size: Size,
}

/// Whether the HUD draws a tab row above its body: it has more than one tab.
pub(super) fn hud_has_tab_row(view: &PanelView) -> bool {
    view.hud_tabs.len() > 1
}

/// Whether the HUD draws the selected tab's summary: under the tab row, when there is a summary.
fn hud_has_summary_row(view: &PanelView) -> bool {
    hud_has_tab_row(view) && view.hud_summary.is_some()
}

/// Whether the HUD draws its progress strip above the body.
fn hud_has_strip_row(view: &PanelView) -> bool {
    view.hud_progress_strip && view.hud_strip_text.is_some()
}

/// The card's border title: empty when the tab row carries the titles, else the selected HUD
/// tab's title, falling back to the panel tab's title when that HUD tab has none.
pub(super) fn hud_card_title(view: &PanelView) -> &str {
    if hud_has_tab_row(view) {
        return "";
    }
    view.hud_tab_titles
        .get(view.hud_selected_tab)
        .filter(|title| !title.is_empty())
        .or_else(|| view.titles.get(view.tab))
        .map_or("", String::as_str)
}

/// The rows `draw_hud` takes from the card's inner area besides the body: tab, summary, strip, the
/// inbox and agent lines, which share one cap of `cap` rows so the selected tab keeps its rows, and
/// the `…N more` row when that cap leaves some of them out.
fn hud_chrome_rows(view: &PanelView, cap: usize, width: usize) -> usize {
    [
        hud_has_tab_row(view),
        hud_has_summary_row(view),
        hud_has_strip_row(view),
    ]
    .into_iter()
    .map(usize::from)
    .sum::<usize>()
        + {
            let (painted, total) = hud_sections(view, cap, width);
            painted + usize::from(painted < total)
        }
}

/// The inbox and agent rows together: how many the card's section cap lets it paint, and how many
/// there are. Counted without building the lines.
fn hud_sections(view: &PanelView, cap: usize, width: usize) -> (usize, usize) {
    let agents = hud_agent_rows(view);
    // Past `cap` agents there are more than `cap` agent rows, so the section cap still cuts there.
    let painted = (hud_inbox_rows(view, cap, width) + agents)
        .min(hud_section_cap_at(view, cap, width));
    (painted, hud_inbox_rows(view, usize::MAX, width) + agents)
}

/// The rows the inbox and the agents share in a card `width` cells wide: `cap` (panelTodoCardMaxRows),
/// or the inbox's own rows when it needs more, so its header and every listed item stay drawn.
fn hud_section_cap_at(view: &PanelView, cap: usize, width: usize) -> usize {
    cap.max(hud_inbox_rows(view, cap, width))
}

/// `hud_section_cap_at` for the card the text card lays out.
pub(super) fn hud_section_cap(view: &PanelView, cap: usize) -> usize {
    hud_section_cap_at(view, cap, hud_text_inner_cols(view))
}

/// The inner width of the card the text card lays out: `hud_slot` at an unbounded screen, less the border.
fn hud_text_inner_cols(view: &PanelView) -> usize {
    usize::from(hud_width(view, u16::MAX).saturating_sub(2))
}

/// The open items the HUD lists: the answerable ones, in the daemon's order.
fn hud_inbox_items(view: &PanelView) -> impl Iterator<Item = &InboxLine> {
    view.inbox
        .iter()
        .flat_map(|inbox| inbox.items.iter())
        .filter(|item| item.answerable())
}

/// Whether the HUD's selected tab is the Inbox tab. `hud_tabs` is filled only in strip mode.
fn hud_shows_inbox(view: &PanelView) -> bool {
    view.hud_tabs
        .get(view.hud_selected_tab)
        .is_some_and(|id| id == "inbox")
}

/// The HUD's inbox cursor, the item the digit keys answer: on the Inbox tab the item whose two body
/// rows head the tab, which the row keys move, and the first item while another tab is shown.
fn hud_inbox_cursor(view: &PanelView) -> usize {
    if !hud_shows_inbox(view) {
        return 0;
    }
    (view.scroll / 2).min(hud_inbox_items(view).count().saturating_sub(1))
}

/// The first item the card lists: 0, or far enough down that the cursor is among the `cap` items and
/// the cursor item's rows are among the `height` rows, one of which is the header. The items listed
/// before the cursor take one row each, so the cursor item keeps its rows in view.
fn hud_first_listed(view: &PanelView, cap: usize, height: usize, width: usize) -> usize {
    let cursor = hud_inbox_cursor(view);
    let budget = height.saturating_sub(1 + hud_cursor_rows(view, width));
    cursor.saturating_sub(cap.saturating_sub(1).min(budget))
}

/// The rows the cursor item takes in a card `width` cells wide, as `hud_inbox_lines` paints them.
/// Zero while no answerable item is open.
fn hud_cursor_rows(view: &PanelView, width: usize) -> usize {
    hud_inbox_items(view)
        .nth(hud_inbox_cursor(view))
        .map_or(0, |item| item_rows(item, width, true).len())
}

/// The rows the inbox takes at the card's top: the `N need you` header and one per item, at most
/// `cap` items (the body's `panel.todoCardMaxRows`), plus the rows the cursor item wraps onto past its
/// first. Zero while no answerable item is open.
fn hud_inbox_rows(view: &PanelView, cap: usize, width: usize) -> usize {
    match hud_inbox_items(view).count() {
        0 => 0,
        count => {
            let listed = count.min(cap);
            // The cursor item is listed whenever any item is, so its wrapped rows count too.
            let wrapped = if listed > 0 {
                hud_cursor_rows(view, width).saturating_sub(1)
            } else {
                0
            };
            1 + listed + wrapped
        }
    }
}

/// The rows of every HUD agent: each one's name line, plus its live line when it has one.
fn hud_agent_rows(view: &PanelView) -> usize {
    view.hud_agents
        .iter()
        .map(|agent| 1 + usize::from(agent.live.is_some()))
        .sum()
}

/// The inbox rows `draw_hud` draws, each cut to `width`: `N need you`, with `, M urgent` when some
/// are urgent, then one `<title>  [default: <option>]` row per item, at most `cap` of them. The cursor
/// item also adds its `  <n> <option>` pairs (`item_rows`): `<n>` is the digit key that picks that option
/// of that item, the only one the digit keys answer, and only while the whole pair is painted, here or in
/// the Inbox tab's body (`hud_answer_target`). A cursor row too narrow for its pairs keeps its title and
/// wraps the rest onto the rows below. The usize is how many of the first `height` rows were wider
/// than `width` before they were cut.
pub(super) fn hud_inbox_lines(
    view: &PanelView,
    look: &Look,
    width: usize,
    height: usize,
) -> (Vec<Line<'static>>, usize) {
    let panel = &look.panel;
    let cap = panel.theme.panel_todo_card_max_rows;
    let items: Vec<&InboxLine> = hud_inbox_items(view).collect();
    if items.is_empty() {
        return (Vec::new(), 0);
    }
    let mut header = format!("{} need you", items.len());
    let urgent = items.iter().filter(|item| item.urgent).count();
    if urgent > 0 {
        header.push_str(&format!(", {urgent} urgent"));
    }
    let mut lines = vec![Line::from(Span::styled(
        header,
        colour(panel.theme.panel_title),
    ))];
    let cursor = hud_inbox_cursor(view);
    let first = hud_first_listed(view, cap, height, width);
    lines.extend(
        items
            .iter()
            .enumerate()
            .skip(first)
            .take(cap)
            .flat_map(|(index, item)| item_rows(item, width, index == cursor))
            .map(|row| {
                Line::from(
                    row.into_iter()
                        .map(|(part, text)| {
                            let style = if part == Part::Title {
                                panel.theme.panel_body
                            } else {
                                panel.theme.panel_tab_dim
                            };
                            Span::styled(text, colour(style))
                        })
                        .collect::<Vec<_>>(),
                )
            }),
    );
    let unclipped = lines
        .iter()
        .take(height)
        .filter(|line| line.width() > width)
        .count();
    let lines = lines
        .into_iter()
        .map(|line| clip_row(line, width, &look.theme.ellipsis))
        .collect();
    (lines, unclipped)
}

/// The cursor item of the last drawn HUD card: its id and one entry per option.
static HUD_DRAWN: Mutex<Option<(String, Vec<Option<String>>)>> = Mutex::new(None);

fn hud_drawn() -> MutexGuard<'static, Option<(String, Vec<Option<String>>)>> {
    HUD_DRAWN.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The item the HUD card's digit keys answer: the cursor item's id and one entry per option,
/// `Some(label)` only when that option is shown. An option is shown only when its whole `<n> <label>`
/// is painted before any ellipsis: on the item's card rows, which are inside the card's inbox rows, or on
/// its detail row in the Inbox tab's body. A pair that wraps onto more rows counts only when every one of
/// its rows is painted. A label cut in part does not count. None while the last frame drew no card with
/// an item.
pub fn hud_answer_target() -> Option<(String, Vec<Option<String>>)> {
    hud_drawn().clone()
}

/// Publishes `hud_answer_target` from the cursor item's card rows, `painted` of them counted from its
/// first row as `draw_hud` painted them (`width` cells wide), and from `detail`, the item's detail row as
/// the Inbox tab's body painted it, or None when it did not.
fn record_hud_drawn(
    view: &PanelView,
    width: usize,
    painted: usize,
    detail: Option<&Line<'_>>,
    ellipsis: &str,
) {
    let cursor = hud_inbox_cursor(view);
    let Some(item) = hud_inbox_items(view).nth(cursor) else {
        return;
    };
    // An option is drawn whole when each piece of its pair is in a painted row and fits the width.
    let rows = item_rows(item, width, true);
    let drawn = |position: usize| {
        rows.iter().enumerate().all(|(index, row)| {
            row.iter().all(|(part, text)| {
                *part != Part::Option(position) || (index < painted && text.width() <= width)
            })
        })
    };
    // Both rows list the options in order from the first, so the body's count holds the others.
    let body = detail.map_or(0, |detail| body_options_shown(detail, &item.options, ellipsis));
    let labels = item
        .options
        .iter()
        .enumerate()
        .map(|(position, label)| (position < body || drawn(position)).then(|| label.clone()))
        .collect();
    *hud_drawn() = Some((item.id.clone(), labels));
}

/// How many of `options`, from the first, `row` holds whole in the body's `1 <label>  2 <label>` form.
fn body_options_shown(row: &Line<'_>, options: &[String], ellipsis: &str) -> usize {
    let cut = row.spans.last().is_some_and(|span| span.content == ellipsis);
    let text: String = row.spans[..row.spans.len() - usize::from(cut)]
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let mut listed = String::new();
    options
        .iter()
        .enumerate()
        .take_while(|(index, label)| {
            let separator = if *index == 0 { "" } else { "  " };
            listed.push_str(&format!("{separator}{} {label}", index + 1));
            text.contains(&listed)
        })
        .count()
}

/// The agent rows `draw_hud` draws under the inbox, each cut to `width`: the agent's name with its
/// elapsed time right-aligned, then `  ↳ <live>` when it has a last event. The usize is how many of
/// the first `height` rows were wider than `width` before they were cut.
pub(super) fn hud_agent_lines(
    view: &PanelView,
    look: &Look,
    width: usize,
    height: usize,
) -> (Vec<Line<'static>>, usize) {
    let panel = &look.panel;
    let cap = panel.theme.panel_todo_card_max_rows;
    if view.hud_agents.is_empty() {
        return (Vec::new(), 0);
    }
    let mut lines = Vec::new();
    for agent in view.hud_agents.iter().take(cap) {
        let name = Span::styled(agent.name.clone(), colour(panel.theme.panel_body));
        let elapsed = Span::styled(agent.elapsed.clone(), colour(panel.theme.panel_tab_dim));
        let gap = width.saturating_sub(name.width() + elapsed.width()).max(1);
        lines.push(Line::from(vec![name, Span::raw(" ".repeat(gap)), elapsed]));
        if let Some(live) = &agent.live {
            lines.push(Line::from(Span::styled(
                format!("  ↳ {live}"),
                colour(panel.theme.panel_tab_dim),
            )));
        }
    }
    let unclipped = lines
        .iter()
        .take(height)
        .filter(|line| line.width() > width)
        .count();
    let lines = lines
        .into_iter()
        .map(|line| clip_row(line, width, &look.theme.ellipsis))
        .collect();
    (lines, unclipped)
}

/// The card's room in a column `width` cells wide whose transcript rows number `free`, or none
/// when the panel is not minimised, the tab has nothing to show and `hud_show_empty` is off, or
/// the card does not fit. A float card with the default off is an overlay at the transcript's
/// top-right corner that takes no columns; it needs `HUD_MIN_COLS` of text left beside it. With
/// `hudFloatWrap` on, `Float` and `Right` take the card's columns plus a gap from the transcript's
/// full height, so they need `chat_min_cols` left beside it. Either way a card without that room
/// falls back to `Top`. `free` rows at most for a float card.
/// `Top` and `Bottom` take its rows, at most half of `free`.
pub fn hud_slot(view: &PanelView, look: &PanelLook, width: u16, free: u16) -> Option<HudSlot> {
    // Every strip frame comes here before `draw_hud`, so a frame that draws no card answers nothing.
    *hud_drawn() = None;
    let cap = look.theme.panel_todo_card_max_rows;
    let inner = usize::from(hud_width(view, width).saturating_sub(2));
    // An attached panel yields the card only when no answerable decision is open, so a waiting one still shows.
    if view.mode != PanelMode::Strip
        || (view.hud_yields && hud_inbox_rows(view, cap, inner) == 0)
        || (view.rows.is_empty()
            && !view.hud_show_empty
            && hud_inbox_rows(view, cap, inner) == 0
            && view.hud_agents.is_empty())
    {
        return None;
    }
    let card_rows = u16::try_from(
        view.rows.len().max(1).min(cap) + hud_chrome_rows(view, cap, inner) + 2,
    )
    .unwrap_or(u16::MAX);
    // The card and its gap must fit inside the width before the transcript can give them up, so a
    // `chat_min_cols` of 0 cannot make the transcript narrower than the card.
    // The columns that must stay left of the card for it to sit beside or over the transcript.
    let needed = match view.hud_place {
        HudPlace::Float if !view.hud_float_wrap => Some(HUD_MIN_COLS),
        HudPlace::Float | HudPlace::Right => Some(view.chat_min_cols.max(1)),
        HudPlace::Top | HudPlace::Bottom => None,
    };
    let hud = hud_width(view, width).saturating_add(1);
    let beside = needed.is_some_and(|needed| {
        width
            .checked_sub(hud)
            .is_some_and(|rest| rest >= needed)
    });
    let (place, room) = if beside {
        (view.hud_place, free)
    } else if view.hud_place == HudPlace::Bottom {
        (HudPlace::Bottom, free / 2)
    } else {
        (HudPlace::Top, free / 2)
    };
    let size = Size::new(hud_width(view, width), card_rows.min(room));
    (size.width >= 3 && size.height >= 3).then_some(HudSlot { place, size })
}

/// The narrowest the HUD card draws, in cells.
const HUD_MIN_COLS: u16 = 12;

/// The HUD card's width: `hud_cols`, at least `HUD_MIN_COLS`, at most the `screen` columns it fits in.
fn hud_width(view: &PanelView, screen: u16) -> u16 {
    view.hud_cols.max(HUD_MIN_COLS).min(screen)
}

/// Draw a row of HUD tab titles with the selected one highlighted.
fn draw_hud_tab_row(frame: &mut Frame<'_>, row: Rect, view: &PanelView, panel: &PanelLook) {
    if view.hud_tabs.is_empty() || row.height < 1 {
        return;
    }
    let mut spans = Vec::new();
    for (index, tab_id) in view.hud_tabs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        let title = view.hud_tab_titles.get(index).unwrap_or(tab_id);
        let is_selected = index == view.hud_selected_tab;
        let style = if is_selected {
            Style::default().fg(Color::Indexed(panel.theme.panel_title))
        } else {
            Style::default().fg(Color::Indexed(panel.theme.panel_tab_dim))
        };
        spans.push(Span::styled(title.to_string(), style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), row);
}

/// The rows of a card with `height` inner rows that it cannot paint, counting the ones its own
/// `…N more` row pushes out. `None` when the tab, summary, inbox, agent and strip rows are all painted
/// and the body keeps a row: `body_window` then folds what the body cannot hold.
pub(super) fn hud_hidden_rows(view: &PanelView, cap: usize, height: usize) -> Option<usize> {
    hud_hidden_rows_at(view, cap, hud_text_inner_cols(view), height)
}

/// `hud_hidden_rows` for a card `width` cells wide.
fn hud_hidden_rows_at(view: &PanelView, cap: usize, width: usize, height: usize) -> Option<usize> {
    let head = usize::from(hud_has_tab_row(view)) + usize::from(hud_has_summary_row(view));
    let (painted, sections) = hud_sections(view, cap, width);
    let strip = usize::from(hud_has_strip_row(view));
    let fixed = head + painted + strip;
    if painted == sections && fixed < height {
        return None;
    }
    // The last row is the notice's.
    let room = height.saturating_sub(1);
    let body_room = room.saturating_sub(fixed);
    let body = if view.rows.is_empty() {
        1
    } else {
        view.rows.len() - view.scroll.min(view.rows.len().saturating_sub(body_room))
    };
    Some(head + sections + strip - fixed.min(room) + body - body.min(body_room))
}

/// Draw the minimised panel in `area`, the room `hud_slot` reserved, against its right edge. When a
/// row does not fit, the card's last inner row reads `…N more`. Returns the card it drew.
pub fn draw_hud(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &PanelView,
    look: &Look,
) -> Option<HudCard> {
    let panel = &look.panel;
    let width = hud_width(view, area.width);
    if width < 3 || area.height < 3 {
        return None;
    }
    let rect = Rect::new(area.right() - width, area.y, width, area.height);
    // Determine whether to draw a tab row (more than one HUD tab)
    let draw_tab_row = hud_has_tab_row(view);
    let title = hud_card_title(view);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(colour(panel.theme.panel_todo_card_border))
        .title(Line::from(Span::styled(
            if title.is_empty() {
                String::new()
            } else {
                format!(" {title} ")
            },
            colour(panel.theme.panel_title),
        )));
    let mut inner = block.inner(rect);
    blank_wide_left_of(frame.buffer_mut(), rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);

    let section_cap = hud_section_cap_at(
        view,
        panel.theme.panel_todo_card_max_rows,
        inner.width.into(),
    );
    let hidden = hud_hidden_rows_at(
        view,
        panel.theme.panel_todo_card_max_rows,
        inner.width.into(),
        inner.height.into(),
    );
    if let Some(hidden) = hidden {
        // Everything below is laid out above the notice's row.
        inner.height = inner.height.saturating_sub(1);
        let row = Rect::new(inner.x, inner.bottom(), inner.width, 1);
        let more = clip_row(
            more_line(hidden, look),
            row.width.into(),
            &look.theme.ellipsis,
        );
        frame.render_widget(Paragraph::new(more), row);
    }

    // Draw tab row if more than one HUD tab
    if draw_tab_row {
        let tab_row = Rect::new(inner.x, inner.y, inner.width, inner.height.min(1));
        draw_hud_tab_row(frame, tab_row, view, panel);
    }

    // Content goes below the tab row and, when there is one, the selected tab's summary
    let mut content_rect = inner;
    if draw_tab_row {
        content_rect = Rect::new(
            inner.x,
            inner.y + 1,
            inner.width,
            inner.height.saturating_sub(1),
        );
        if let Some(summary) = &view.hud_summary
            && content_rect.height > 0
        {
            let summary_rect = Rect::new(content_rect.x, content_rect.y, content_rect.width, 1);
            frame.render_widget(
                Paragraph::new(summary.as_str()).style(colour(panel.theme.panel_body)),
                summary_rect,
            );
            content_rect = Rect::new(
                content_rect.x,
                content_rect.y + 1,
                content_rect.width,
                content_rect.height - 1,
            );
        }
    }

    // The inbox's rows come first, and the inbox and agent lines share `cap` rows (hud_chrome_rows);
    // the body keeps what is left.
    let cap = u16::try_from(section_cap).unwrap_or(u16::MAX);
    let section_rows = content_rect.height.min(cap);
    let (inbox, inbox_unclipped) =
        hud_inbox_lines(view, look, content_rect.width.into(), section_rows.into());
    let inbox_rows = u16::try_from(inbox.len())
        .unwrap_or(u16::MAX)
        .min(section_rows);
    // Row 0 is the header, so the cursor item's rows follow it and the items listed before it.
    let cursor_row = 1 + hud_inbox_cursor(view)
        - hud_first_listed(
            view,
            panel.theme.panel_todo_card_max_rows,
            section_rows.into(),
            content_rect.width.into(),
        );
    // The cursor item's rows the card paints: every inbox row from its first one down.
    let painted = usize::from(inbox_rows).saturating_sub(cursor_row);
    // On the Inbox tab the body holds two rows per item; the second lists the cursor item's options.
    let detail_row = hud_shows_inbox(view).then(|| hud_inbox_cursor(view) * 2 + 1);
    let mut detail = None;
    let mut unclipped_rows = 0;
    if inbox_rows > 0 {
        unclipped_rows += inbox_unclipped;
        let inbox_rect = Rect::new(
            content_rect.x,
            content_rect.y,
            content_rect.width,
            inbox_rows,
        );
        frame.render_widget(
            Paragraph::new(inbox).style(colour(panel.theme.panel_body)),
            inbox_rect,
        );
        content_rect = Rect::new(
            content_rect.x,
            content_rect.y + inbox_rows,
            content_rect.width,
            content_rect.height - inbox_rows,
        );
    }

    let agent_room = section_rows.saturating_sub(inbox_rows);
    let (agents, agents_unclipped) =
        hud_agent_lines(view, look, content_rect.width.into(), agent_room.into());
    let agent_rows = u16::try_from(agents.len())
        .unwrap_or(u16::MAX)
        .min(agent_room);
    if agent_rows > 0 {
        unclipped_rows += agents_unclipped;
        let agents_rect = Rect::new(
            content_rect.x,
            content_rect.y,
            content_rect.width,
            agent_rows,
        );
        frame.render_widget(
            Paragraph::new(agents).style(colour(panel.theme.panel_body)),
            agents_rect,
        );
        content_rect = Rect::new(
            content_rect.x,
            content_rect.y + agent_rows,
            content_rect.width,
            content_rect.height - agent_rows,
        );
    }

    if view.hud_progress_strip
        && let Some(strip_text) = &view.hud_strip_text
    {
        let strip_rows = content_rect.height.min(1);
        frame.render_widget(
            Paragraph::new(strip_text.as_str()).style(colour(panel.theme.panel_body)),
            Rect::new(
                content_rect.x,
                content_rect.y,
                content_rect.width,
                strip_rows,
            ),
        );
        content_rect = Rect::new(
            content_rect.x,
            content_rect.y + strip_rows,
            content_rect.width,
            content_rect.height - strip_rows,
        );
    }

    if content_rect.height > 0 {
        let (body, body_unclipped) = body_window(
            view,
            content_rect.height.into(),
            content_rect.width.into(),
            look,
            hidden.is_none(),
        );
        unclipped_rows += body_unclipped;
        // A folded window ends in the `…N more` row, which is not the item's.
        let folded =
            hidden.is_none() && view.rows.len() > view.scroll + usize::from(content_rect.height);
        detail = detail_row
            .and_then(|row| row.checked_sub(view.scroll))
            .filter(|&at| at + usize::from(folded) < body.len())
            .map(|at| body[at].clone());
        frame.render_widget(
            Paragraph::new(body).style(colour(panel.theme.panel_body)),
            content_rect,
        );
    }
    record_hud_drawn(
        view,
        inner.width.into(),
        painted,
        detail.as_ref(),
        &look.theme.ellipsis,
    );
    Some(HudCard {
        rect,
        unclipped_rows,
    })
}

/// The `/btw` side question's card, in the transcript's top-right corner.
pub fn draw_btw_card(
    frame: &mut Frame<'_>,
    chat: Rect,
    lines: &[Line<'static>],
    look: &PanelLook,
) -> Option<Rect> {
    draw_card(
        frame,
        chat,
        lines,
        Card {
            title: &look.theme.panel_btw_card_title,
            border: look.theme.panel_btw_card_border,
            max_cols: look.theme.panel_btw_card_max_cols,
        },
        look,
    )
}

/// The `/issue` side question's card, in the shape `shape` names. The drawer spans the transcript's
/// width at its foot and stays inside that area; the popup is the centred popup card, and `footer`
/// keeps it off the footer row. Both wrap `lines` the way the btw card does and clear what lies under them.
pub fn draw_issue_card(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: &[Line<'static>],
    look: &PanelLook,
    shape: IssueShape,
    footer: bool,
    reserve: u16,
) -> Option<Rect> {
    let (card, rows) = match shape {
        IssueShape::Drawer => {
            if area.width < 3 || area.height < 3 {
                return None;
            }
            // Row count is already capped by `panelBtwCardMaxRows` before these lines arrive.
            let rows = issue_card_rows(lines, area.width, area.height, look);
            let height = u16::try_from(rows.len() + 2)
                .unwrap_or(u16::MAX)
                .min(area.height);
            if height < 3 {
                return None;
            }
            let card = Rect::new(area.x, area.bottom() - height, area.width, height);
            (card, rows)
        }
        IssueShape::Popup => {
            let card = popup_card(frame.area(), footer, reserve, 70, 60);
            if card.width < 3 || card.height < 3 {
                return None;
            }
            let rows = issue_card_rows(lines, card.width, card.height, look);
            (card, rows)
        }
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(colour(look.theme.panel_btw_card_border))
        .border_type(BorderType::Rounded)
        .title(Line::from(Span::styled(
            format!(" {} ", look.theme.panel_btw_card_title),
            colour(look.theme.panel_title),
        )));
    let inner = block.inner(card);
    blank_wide_left_of(frame.buffer_mut(), card);
    frame.render_widget(Clear, card);
    frame.render_widget(block, card);
    frame.render_widget(Paragraph::new(rows), inner);
    Some(card)
}

/// The wrapped body rows of the `/issue` card in an outer `width`, cut to `max_height` with its
/// border. `draw_issue_card` and the screen's drawer layout both size the card from this.
pub fn issue_card_rows(
    lines: &[Line<'static>],
    width: u16,
    max_height: u16,
    look: &PanelLook,
) -> Vec<Line<'static>> {
    fit_card_rows(
        &card_texts(lines),
        usize::from(width).saturating_sub(2),
        max_height,
        ISSUE_CARD_TAIL_ROWS,
        look,
    )
}

/// The title, border and width one floating card takes from the look.
struct Card<'a> {
    title: &'a str,
    border: u8,
    max_cols: usize,
}

/// One floating card in the chat's top-right corner: `lines` in a titled box at most its
/// `max_cols` wide. A line wider than the box wraps to its inner width and the box grows to the
/// wrapped rows, down to the chat's height so it never covers the input. The fold row stays when
/// that clamp would otherwise drop it.
fn draw_card(
    frame: &mut Frame<'_>,
    chat: Rect,
    lines: &[Line<'static>],
    spec: Card<'_>,
    look: &PanelLook,
) -> Option<Rect> {
    let texts = card_texts(lines);
    // The title is drawn padded (` title `), so the inner width must hold it too.
    let title_cols = visible_width(spec.title) + 2;
    let widest = texts
        .iter()
        .map(|(text, _)| visible_width(text))
        .max()
        .unwrap_or(0)
        .max(title_cols);
    let width = u16::try_from(widest + 2)
        .unwrap_or(u16::MAX)
        .min(u16::try_from(spec.max_cols).unwrap_or(u16::MAX))
        .min(chat.width);
    if width < 3 {
        return None;
    }
    let tail = btw_tail_rows(&texts, look);
    let rows = fit_card_rows(&texts, usize::from(width) - 2, chat.height, tail, look);
    let height = u16::try_from(rows.len() + 2)
        .unwrap_or(u16::MAX)
        .min(chat.height);
    if height < 3 {
        return None;
    }
    let card = Rect::new(chat.x + chat.width - width, chat.y, width, height);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(colour(spec.border))
        .border_type(BorderType::Rounded)
        .title(Line::from(Span::styled(
            format!(" {} ", spec.title),
            colour(look.theme.panel_title),
        )));
    let inner = block.inner(card);
    blank_wide_left_of(frame.buffer_mut(), card);
    frame.render_widget(Clear, card);
    frame.render_widget(block, card);
    frame.render_widget(Paragraph::new(rows), inner);
    Some(card)
}

/// Blanks each two-column character that starts in the column just left of `area`. It covers the
/// card's left border, and ratatui's diff never sends that cell to the terminal. A linked cell's
/// symbol holds the escape sequences, so its width is the cell's forced one, dropped with them.
fn blank_wide_left_of(buf: &mut Buffer, area: Rect) {
    let Some(x) = area.x.checked_sub(1) else {
        return;
    };
    for y in area.top()..area.bottom() {
        if let Some(cell) = buf.cell_mut((x, y)).filter(|cell| cell.cell_width() > 1) {
            cell.set_symbol(" ").set_diff_option(CellDiffOption::None);
        }
    }
}

/// Each card line as the text the terminal will show and the style its spans merge to (a card
/// line is one run of text in one style). The text is the model's, so escape sequences go and tabs
/// become spaces: `visible_width` then agrees with how ratatui paints the cells, and the card is
/// sized and wrapped by one measure.
fn card_texts(lines: &[Line<'static>]) -> Vec<(String, Style)> {
    lines
        .iter()
        .map(|line| {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            let style = line
                .spans
                .iter()
                .fold(line.style, |merged, span| merged.patch(span.style));
            (
                strip_terminal_sequences(&normalize_terminal_output(&text)),
                style,
            )
        })
        .collect()
}

/// Each text broken at spaces into rows of at most `width` cells, a word wider than `width` across
/// several rows, every row in the text's style.
fn wrap_card_texts(texts: &[(String, Style)], width: usize) -> Vec<Line<'static>> {
    texts
        .iter()
        .flat_map(|(text, style)| {
            wrap_text_with_ansi(text, width)
                .into_iter()
                .map(move |row| Line::styled(row, *style))
        })
        .collect()
}

/// Rows the `/issue` card ends in after its body and fold row: the draft row and the hint row that
/// `btw_card` in frank-chat-state appends.
pub const ISSUE_CARD_TAIL_ROWS: usize = 2;

/// Wrapped rows that fit the chat. The last `tail` rows and the fold row before them stay whole; the
/// body rows above them are cut. Wrapping can make the list taller than the chat, and the paragraph
/// drops rows from the bottom, which would hide the tail. A body with no fold row gets one from the
/// `/btw` more template, counting the rows it cut.
fn fit_card_rows(
    texts: &[(String, Style)],
    width: usize,
    chat_height: u16,
    tail: usize,
    look: &PanelLook,
) -> Vec<Line<'static>> {
    let (body, tail_texts) = texts.split_at(texts.len().saturating_sub(tail));
    let fold_len = usize::from(body.last().is_some_and(|(text, _)| is_more(text, look)));
    let (body, fold) = body.split_at(body.len() - fold_len);
    let mut rows = wrap_card_texts(body, width);
    let fold_rows = wrap_card_texts(fold, width);
    let tail_rows = wrap_card_texts(tail_texts, width);
    let inner_limit = usize::from(chat_height.saturating_sub(2));
    let fixed = fold_rows.len() + tail_rows.len();
    if inner_limit > 0 && rows.len() + fixed > inner_limit {
        let room = inner_limit.saturating_sub(fixed);
        if !fold_rows.is_empty() {
            rows.truncate(room);
        } else if room == 0 {
            rows.clear();
        } else {
            let keep = room - 1;
            let hidden = rows.len().saturating_sub(keep);
            rows.truncate(keep);
            rows.push(Line::raw(
                look.theme
                    .panel_btw_card_more
                    .replace("{count}", &hidden.to_string()),
            ));
        }
    }
    rows.extend(fold_rows);
    rows.extend(tail_rows);
    // A tail taller than the card keeps its bottom rows: the hint row is the last one.
    if inner_limit > 0 && rows.len() > inner_limit {
        rows.drain(..rows.len() - inner_limit);
    }
    rows
}

/// Rows after the `/btw` card's fold row: one when its hint row follows the fold, else none.
fn btw_tail_rows(texts: &[(String, Style)], look: &PanelLook) -> usize {
    let Some(last) = texts.len().checked_sub(1) else {
        return 0;
    };
    if is_more(&texts[last].0, look) {
        return 0;
    }
    let before = last.checked_sub(1);
    usize::from(before.is_some_and(|before| is_more(&texts[before].0, look)))
}

/// Whether `text` is a fold row of the todo or the `/btw` card.
fn is_more(text: &str, look: &PanelLook) -> bool {
    is_more_row(text, &look.theme.panel_todo_card_more)
        || is_more_row(text, &look.theme.panel_btw_card_more)
}

/// `text` is `template` with `{count}` filled by a positive number, or the template itself when
/// it has no `{count}`.
fn is_more_row(text: &str, template: &str) -> bool {
    if template.is_empty() {
        return false;
    }
    let Some((prefix, suffix)) = template.split_once("{count}") else {
        return text == template;
    };
    let Some(middle) = text
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
    else {
        return false;
    };
    !middle.is_empty() && middle.bytes().all(|byte| byte.is_ascii_digit())
}

