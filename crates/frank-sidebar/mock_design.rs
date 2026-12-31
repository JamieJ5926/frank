//! Side-panel drawing code, from the design mock (the user, 2026-12-17): the docked Home and the row, theme
//! and paint helpers the redesign tabs share.
//!
//! Every colour is a named slot in a TOML theme: the built-in dusk seed below, or the paper seed when the
//! loaded theme is light (`is_light`). No file is read.
//! The slot keys follow the chat theme's own names (`assets/themes/default.toml`) where one exists.

use std::borrow::Cow;
use std::cell::OnceCell;

use crate::panel_scroll::PanelScroll;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Sparkline, Widget};
use unicode_width::UnicodeWidthStr;

use crate::ui::kit::{cell_width, wrap_parts};
// The redesign tabs import `clip` from here: a cut with no padding.
pub(crate) use crate::ui::kit::cut as clip;
use crate::ui::running::{Part, Tone, home_lines};
use crate::ui::tabs::agents::hidden_notice_text;
use crate::ui::tabs::home::{cost_text, HomeAccount, HomeBuild, HomeData, HomeDevice, HomeFeed, HomeLane, RATE_SAMPLES};
use crate::ui::theme::Palette;

// ---------------------------------------------------------------------------------------------
// Theme: one table of named slots, loaded from TOML.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Bg,
    Body,
    Value,
    Label,
    Faint,
    Title,
    Border,
    Focus,
    TabOn,
    SelBg,
    SelFg,
    Key,
    Edited,
    TabIdle,
    TabActive,
    TabActiveBg,
    RowSel,
    StRequest,
    StStream,
    StTool,
    StWait,
    StIdle,
    StQueue,
    StGate,
    StDone,
    StFail,
    StStall,
    RoleFrank,
    RolePlanner,
    RoleImplementer,
    RoleExplorer,
    RoleReviewer,
    RoleDesigner,
    RoleResearcher,
    RoleWatcher,
    MeterOk,
    MeterWarm,
    MeterHot,
    MeterCool,
    MeterRest,
    ProvAnthropic,
    ProvOpenai,
    ProvOpencode,
    ProvOpenrouter,
    DevLocal,
    DevPeer1,
    DevPeer2,
}

/// Slot, its key in the theme file, its group, and what it paints.
const SLOTS: &[(Slot, &str, &str, &str)] = &[
    (Slot::Body, "panelBody", "text", "body text, messages"),
    (Slot::Value, "panelValue", "text", "names and strong values"),
    (Slot::Label, "panelLabel", "text", "labels, secondary text"),
    (Slot::Faint, "panelTabDim", "text", "faint text, idle tabs, hints"),
    (Slot::Bg, "panelBg", "chrome", "panel background"),
    (Slot::Title, "panelTitle", "chrome", "section titles"),
    (Slot::Border, "panelBorder", "chrome", "rules"),
    (Slot::Focus, "focusAccent", "chrome", "active tab mark, focused field"),
    (Slot::TabOn, "panelTabSelected", "chrome", "active tab name"),
    (Slot::SelBg, "selectionBg", "chrome", "selected row background"),
    (Slot::SelFg, "selectionFg", "chrome", "selected row mark"),
    (Slot::Key, "panelKey", "chrome", "key hints"),
    (Slot::Edited, "panelEdited", "chrome", "edited-value marker"),
    (Slot::TabIdle, "tabIdle", "chrome", "inactive tab name in the strip"),
    (Slot::TabActive, "tabActive", "chrome", "active tab name in the strip"),
    (Slot::TabActiveBg, "tabActiveBg", "chrome", "active tab background in the strip"),
    (Slot::RowSel, "rowSelectedBg", "chrome", "cursor row background in Sessions"),
    (Slot::StRequest, "statusRequest", "status", "request sent, no token yet"),
    (Slot::StStream, "statusStream", "status", "streaming a reply, tok/s"),
    (Slot::StTool, "statusTool", "status", "running a tool"),
    (Slot::StWait, "statusWait", "status", "waiting on children or a slot"),
    (Slot::StIdle, "statusIdle", "status", "idle"),
    (Slot::StQueue, "statusQueue", "status", "queued"),
    (Slot::StGate, "statusGate", "status", "in the gate"),
    (Slot::StDone, "statusDone", "status", "done"),
    (Slot::StFail, "statusFail", "status", "failed, with the error word"),
    (Slot::StStall, "statusStall", "status", "stalled"),
    (Slot::RoleFrank, "roleFrank", "role", "unit / lead seat"),
    (Slot::RolePlanner, "rolePlanner", "role", "planner seat"),
    (Slot::RoleImplementer, "roleImplementer", "role", "implementer seat"),
    (Slot::RoleExplorer, "roleExplorer", "role", "explorer seat"),
    (Slot::RoleReviewer, "roleReviewer", "role", "reviewer seat"),
    (Slot::RoleDesigner, "roleDesigner", "role", "designer seat"),
    (Slot::RoleResearcher, "roleResearcher", "role", "researcher seat"),
    (Slot::RoleWatcher, "roleWatcher", "role", "watcher and other seats"),
    (Slot::MeterOk, "meterOk", "meter", "bar under 60%"),
    (Slot::MeterWarm, "meterWarm", "meter", "bar from 60%"),
    (Slot::MeterHot, "meterHot", "meter", "bar from 85%"),
    (Slot::MeterCool, "meterCool", "meter", "history graph, share bars"),
    (Slot::MeterRest, "meterRemainder", "meter", "unfilled bar track"),
    (Slot::ProvAnthropic, "providerAnthropic", "provider", "Claude accounts"),
    (Slot::ProvOpenai, "providerOpenai", "provider", "ChatGPT / OpenAI accounts"),
    (Slot::ProvOpencode, "providerOpencode", "provider", "OpenCode Go accounts"),
    (Slot::ProvOpenrouter, "providerOpenrouter", "provider", "OpenRouter balance"),
    (Slot::DevLocal, "deviceLocal", "device", "this Mac"),
    (Slot::DevPeer1, "devicePeer1", "device", "first peer"),
    (Slot::DevPeer2, "devicePeer2", "device", "second peer"),
];

const SEED_DUSK: &str = r##"# theme "dusk". Every colour this module draws comes from this text.
# A value is 0-255 (a terminal palette index, as in assets/themes/default.toml),
# "#rrggbb", or "default" (the terminal's own colour).

# chrome and text (panelBg, panelKey and panelEdited are new; the rest are keys the chat theme has)
panelBg = "default"
panelBody = "#c9c5bb"
panelValue = "#f2eee4"
panelLabel = "#948f83"
panelTabDim = "#6e6a61"
panelTitle = "#e6b450"
panelBorder = "#4a473f"
focusAccent = "#e6b450"
panelTabSelected = "#f2eee4"
selectionBg = "#33312b"
selectionFg = "#ffd98a"
panelKey = "#e6b450"
panelEdited = "#ff9e64"
tabIdle = 250
tabActive = 255
tabActiveBg = 24
rowSelectedBg = 237

# lane states (statusWait, statusGate, statusDone, statusFail, statusStall exist in the chat theme;
# statusRequest, statusStream, statusTool, statusIdle and statusQueue are new)
statusRequest = "#e6b450"
statusStream = "#8fd18a"
statusTool = "#b79cf2"
statusWait = "#6fa8dc"
statusIdle = "#948f83"
statusQueue = "#6e6a61"
statusGate = "#d787ff"
statusDone = "#5f9e6a"
statusFail = "#ff6b6b"
statusStall = "#ff8700"

# seats (the first five are the chat theme's own keys and values; the last three are new)
roleFrank = 208
rolePlanner = 183
roleImplementer = 78
roleExplorer = 81
roleReviewer = 203
roleDesigner = 213
roleResearcher = 110
roleWatcher = 245

# bars (the chat theme's meter keys and values)
meterOk = "#87d787"
meterWarm = "#ffd75f"
meterHot = "#ff5f5f"
meterCool = "#5fafff"
meterRemainder = "#3c3c40"

# accounts and devices (all new keys)
providerAnthropic = "#d7875f"
providerOpenai = "#5fd7af"
providerOpencode = "#5fafff"
providerOpenrouter = "#af87ff"
deviceLocal = "#5fd7ff"
devicePeer1 = "#5fd7af"
devicePeer2 = "#af87ff"
"##;

const SEED_PAPER: &str = r##"# theme "paper", for a light terminal, same slots as dusk.
# A value is 0-255 (a terminal palette index), "#rrggbb", or "default".

panelBg = "default"
panelBody = "#3b3a36"
panelValue = "#1c1b19"
panelLabel = "#6b675e"
panelTabDim = "#767165"
panelTitle = "#8a4b12"
panelBorder = "#cfc9ba"
focusAccent = "#8a4b12"
panelTabSelected = "#1c1b19"
selectionBg = "#e4dcc8"
selectionFg = "#7a2e0e"
panelKey = "#8a4b12"
panelEdited = "#b3471d"
tabIdle = "#6b675e"
tabActive = "#1c1b19"
tabActiveBg = "#e4dcc8"
rowSelectedBg = "#e4dcc8"

statusRequest = "#a86a00"
statusStream = "#2e7d32"
statusTool = "#6a3fb5"
statusWait = "#1f5fa8"
statusIdle = "#6b675e"
statusQueue = "#767165"
statusGate = "#9b2fae"
statusDone = "#4e7d52"
statusFail = "#c62828"
statusStall = "#c25e00"

roleFrank = "#b85c00"
rolePlanner = "#7b4fa8"
roleImplementer = "#2e7d32"
roleExplorer = "#0f6f8f"
roleReviewer = "#b3261e"
roleDesigner = "#a8327e"
roleResearcher = "#3559a8"
roleWatcher = "#6b675e"

meterOk = "#3f8f46"
meterWarm = "#946f00"
meterHot = "#c62828"
meterCool = "#1f5fa8"
meterRemainder = "#d9d2c0"

providerAnthropic = "#b85c00"
providerOpenai = "#0f7f5f"
providerOpencode = "#1f5fa8"
providerOpenrouter = "#6a3fb5"
deviceLocal = "#0f6f8f"
devicePeer1 = "#2e7d32"
devicePeer2 = "#6a3fb5"
"##;

pub(crate) struct Theme {
    colours: Vec<Color>,
}

fn parse_colour(value: &toml::Value) -> Option<Color> {
    match value {
        toml::Value::Integer(n) => u8::try_from(*n).ok().map(Color::Indexed),
        toml::Value::String(s) if s == "default" => Some(Color::Reset),
        toml::Value::String(s) => {
            let hex = s.strip_prefix('#')?;
            if hex.len() != 6 || !hex.is_ascii() {
                return None;
            }
            let n = u32::from_str_radix(hex, 16).ok()?;
            Some(Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8))
        }
        _ => None,
    }
}

/// Builds a theme from its TOML `text`. A slot that is unset or has a bad value draws the terminal's own colour.
fn parse_theme(text: &str) -> Theme {
    let table = toml::from_str::<toml::Table>(text).unwrap_or_default();
    let colours = SLOTS.iter().map(|(_, key, _, _)| table.get(*key).and_then(parse_colour).unwrap_or(Color::Reset)).collect();
    Theme { colours }
}

impl Theme {
    fn c(&self, slot: Slot) -> Color {
        let index = SLOTS.iter().position(|row| row.0 == slot).unwrap_or(0);
        self.colours[index]
    }

    pub(crate) fn fg(&self, slot: Slot) -> Style {
        Style::default().fg(self.c(slot))
    }

    pub(crate) fn bg(&self, slot: Slot) -> Style {
        Style::default().bg(self.c(slot))
    }

    pub(crate) fn bold(&self, slot: Slot) -> Style {
        self.fg(slot).add_modifier(Modifier::BOLD)
    }
}

fn heat(pct: u32) -> Slot {
    if pct >= 85 {
        Slot::MeterHot
    } else if pct >= 60 {
        Slot::MeterWarm
    } else {
        Slot::MeterOk
    }
}

// ---------------------------------------------------------------------------------------------
// Rows.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
pub(crate) struct Row {
    cells: Vec<(String, Style)>,
    fill: Option<Style>,
    hi: bool,
    /// A sparkline `paint` draws over the row's cells.
    graph: Option<RowGraph>,
}

/// A one-row sparkline: its first column in the row, one value a cell, and its colour.
#[derive(Clone)]
struct RowGraph {
    at: usize,
    values: Vec<u64>,
    style: Style,
}

impl Row {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn s(mut self, text: impl Into<String>, style: Style) -> Self {
        self.cells.push((text.into(), style));
        self
    }

    pub(crate) fn sp(self, n: usize) -> Self {
        self.s(" ".repeat(n), Style::default())
    }

    pub(crate) fn join(mut self, other: Row) -> Self {
        self.cells.extend(other.cells);
        self
    }

    pub(crate) fn rule(mut self, style: Style) -> Self {
        self.fill = Some(style);
        self
    }

    fn width(&self) -> usize {
        self.cells.iter().map(|cell| cell.0.width()).sum()
    }

    /// Pads so `tail` ends at column `w`.
    fn right(self, w: usize, tail: Row) -> Self {
        let pad = w.saturating_sub(self.width() + tail.width());
        self.sp(pad).join(tail)
    }

    /// The row cut or padded to exactly `w` cells, for side-by-side blocks.
    fn boxed(self, w: usize) -> Row {
        let mut out = Row::new();
        let mut used = 0;
        for (text, style) in self.cells {
            if used >= w {
                break;
            }
            let piece = clip(&text, w - used);
            used += piece.width();
            out = out.s(piece, style);
        }
        if used < w {
            let rest = w - used;
            out = match self.fill {
                Some(style) => out.s("─".repeat(rest), style),
                None => out.sp(rest),
            };
        }
        out
    }
}

pub(crate) fn fit(text: &str, w: usize) -> String {
    crate::ui::kit::clip(text, w)
}

pub(crate) fn rfit(text: &str, w: usize) -> String {
    let out = clip(text, w);
    format!("{}{out}", " ".repeat(w.saturating_sub(out.width())))
}

fn beside(left: Vec<Row>, right: Vec<Row>, left_w: usize) -> Vec<Row> {
    let count = left.len().max(right.len());
    let mut left = left.into_iter();
    let mut right = right.into_iter();
    (0..count)
        .map(|_| left.next().unwrap_or_default().boxed(left_w).sp(2).join_filled(right.next().unwrap_or_default()))
        .collect()
}

impl Row {
    fn join_filled(mut self, other: Row) -> Self {
        self.cells.extend(other.cells);
        self.fill = other.fill;
        self
    }
}

pub(crate) fn section(th: &Theme, title: &str, summary: &str) -> Row {
    section_rule(th, title, summary, Slot::Title, Slot::Border)
}

fn section_rule(th: &Theme, title: &str, summary: &str, head: Slot, rule: Slot) -> Row {
    Row::new().s(title, th.bold(head)).sp(2).s(summary, th.fg(Slot::Label)).sp(1).rule(th.fg(rule))
}

pub(crate) fn bar(th: &Theme, pct: u32, w: usize, slot: Slot) -> Row {
    let pct = pct.min(100) as usize;
    let mut filled = (pct * w + 50) / 100;
    if pct > 0 && filled == 0 && w > 0 {
        filled = 1;
    }
    Row::new().s("━".repeat(filled), th.fg(slot)).s("╌".repeat(w - filled.min(w)), th.fg(Slot::MeterRest))
}

pub(crate) fn fmt_secs(secs: u32) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}", secs / 3600, secs % 3600 / 60)
    }
}

pub(crate) fn fmt_k(k: u32) -> String {
    if k < 1000 { format!("{k}k") } else { format!("{}.{}M", k / 1000, k % 1000 / 100) }
}

/// A model id and its thinking level as a lane row shows them; `short` drops the `claude-` prefix. `-` for a
/// part the lane does not name.
fn model_label(model: Option<&str>, think: Option<&str>, short: bool) -> String {
    if model.is_none() && think.is_none() {
        return "-".to_owned();
    }
    let id = model.map_or("-", |id| if short { id.strip_prefix("claude-").unwrap_or(id) } else { id });
    format!("{id}:{}", think.unwrap_or("-"))
}

/// The tok/s cell: `-` when the feed sends no rate, blank for a lane that is not streaming, else `N/s`.
fn tok_s_text(tok_s: Option<u32>) -> String {
    match tok_s {
        None => "-".to_owned(),
        Some(0) => String::new(),
        Some(tps) => format!("{tps}/s"),
    }
}

/// The elapsed cell: `-` when the feed does not carry the lane's run time.
fn elapsed_text(secs: Option<u32>) -> String {
    secs.map_or_else(|| "-".to_owned(), fmt_secs)
}

/// The tokens cell: a raw token count, in thousands from 1000 up; `-` when the feed does not carry the tokens.
pub(crate) fn tokens_text(tokens: Option<impl Into<u64>>) -> String {
    match tokens.map(Into::into) {
        None => "-".to_owned(),
        Some(n) if n < 1000 => n.to_string(),
        Some(n) => fmt_k(u32::try_from(n / 1000).unwrap_or(u32::MAX)),
    }
}

/// A count cell: `-` when the feed does not send the count.
pub(crate) fn count_text(count: Option<u32>) -> String {
    count.map_or_else(|| "-".to_owned(), |count| count.to_string())
}

/// A seat's short name and colour as the Home tab draws them; a seat not in `SEATS` keeps its own name.
fn seat_look(name: &str) -> (&str, Slot) {
    match SEATS.iter().find(|seat| seat.name == name) {
        Some(seat) => (seat.short, seat.slot),
        None => (name, Slot::Label),
    }
}

/// A provider's ACCOUNTS group heading: a blank spacer row before every group after the first, then the bold
/// provider name. Both the Home and the Usage ACCOUNTS blocks open each provider group with it.
pub(crate) fn provider_head(th: &Theme, provider: &str, rows: &mut Vec<Row>) {
    if !rows.is_empty() {
        rows.push(Row::new());
    }
    rows.push(Row::new().s(provider.to_owned(), th.bold(provider_slot(provider))));
}

/// An ACCOUNTS row's colour, from the provider the feed names.
fn provider_slot(provider: &str) -> Slot {
    match provider {
        "anthropic" => Slot::ProvAnthropic,
        "openai" | "chatgpt" => Slot::ProvOpenai,
        other if other.starts_with("opencode") => Slot::ProvOpencode,
        "openrouter" => Slot::ProvOpenrouter,
        _ => Slot::Label,
    }
}

/// Each machine's colour, in the feed's order: the home machine is the local slot, and the other machines take the
/// two peer slots in turn.
fn device_slots(devices: &[HomeDevice]) -> Vec<Slot> {
    let mut peers = 0;
    devices.iter().map(|device| device_slot(device.home, &mut peers)).collect()
}

/// One machine's colour: the home machine is the local slot, and each other machine takes a peer slot by its count in
/// `peers`: odd counts `DevPeer1`, even counts `DevPeer2`.
pub(crate) fn device_slot(home: bool, peers: &mut usize) -> Slot {
    if home {
        return Slot::DevLocal;
    }
    *peers += 1;
    if *peers % 2 == 1 { Slot::DevPeer1 } else { Slot::DevPeer2 }
}

// ---------------------------------------------------------------------------------------------
// Lane states and seats.
// ---------------------------------------------------------------------------------------------

/// Lane states in attention order: the order rows sort in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum St {
    Fail,
    Stall,
    Retry,
    Request,
    Stream,
    Tool,
    Gate,
    Wait,
    Queue,
    Idle,
    Done,
    /// A running background job; its rows follow the lanes, unsorted.
    Job,
}

impl St {
    fn glyph(self) -> &'static str {
        match self {
            St::Fail => "✗",
            St::Stall => "◐",
            St::Retry => "↻",
            St::Request => "↑",
            St::Stream => "↓",
            St::Tool => "◆",
            St::Gate => "◉",
            St::Wait => "◔",
            St::Queue => "·",
            St::Idle => "○",
            St::Done => "✓",
            St::Job => "◆",
        }
    }

    fn word(self) -> &'static str {
        match self {
            St::Fail => "FAILED",
            St::Stall => "stall",
            St::Retry => "retry",
            St::Request => "request",
            St::Stream => "stream",
            St::Tool => "tool",
            St::Gate => "gate",
            St::Wait => "waiting",
            St::Queue => "queued",
            St::Idle => "idle",
            St::Done => "done",
            St::Job => "running",
        }
    }

    fn slot(self) -> Slot {
        match self {
            St::Fail => Slot::StFail,
            St::Stall => Slot::StStall,
            St::Retry => Slot::StWait,
            St::Request => Slot::StRequest,
            St::Stream => Slot::StStream,
            St::Tool | St::Job => Slot::StTool,
            St::Gate => Slot::StGate,
            St::Wait => Slot::StWait,
            St::Queue => Slot::StQueue,
            St::Idle => Slot::StIdle,
            St::Done => Slot::StDone,
        }
    }

    /// A model request is in flight, or just broke and may be waiting for its retry: the Home table's rows.
    pub(crate) fn active(self) -> bool {
        (self as usize) <= St::Tool as usize
    }
}

struct Seat {
    name: &'static str,
    short: &'static str,
    slot: Slot,
}

const SEATS: [Seat; 8] = [
    Seat { name: "frank", short: "unit", slot: Slot::RoleFrank },
    Seat { name: "planner", short: "plan", slot: Slot::RolePlanner },
    Seat { name: "implementer", short: "impl", slot: Slot::RoleImplementer },
    Seat { name: "explorer", short: "expl", slot: Slot::RoleExplorer },
    Seat { name: "reviewer", short: "rev", slot: Slot::RoleReviewer },
    Seat { name: "designer", short: "dsgn", slot: Slot::RoleDesigner },
    Seat { name: "researcher", short: "rsch", slot: Slot::RoleResearcher },
    Seat { name: "watcher", short: "watch", slot: Slot::RoleWatcher },
];

/// `row`, then the running line `parts` of Home's RUNNING heading or the Agents header, each in its tone's colour.
pub(crate) fn running_row(th: &Theme, row: Row, parts: Vec<Part>) -> Row {
    parts.into_iter().fold(row, |row, (tone, text)| {
        let slot = match tone {
            Tone::Dot => Slot::StStream,
            Tone::Count => Slot::Value,
            Tone::Waiting => Slot::StWait,
            Tone::Dim => Slot::Label,
            Tone::Done => Slot::StDone,
            Tone::Failed => Slot::StFail,
        };
        row.s(text, th.fg(slot))
    })
}

// ---------------------------------------------------------------------------------------------
// Home.
// ---------------------------------------------------------------------------------------------

/// The Home top half below RUNNING: the ACCOUNTS heading and rows, then QUEUE, DEVICES and WAITING, with no blank
/// row between RUNNING, ACCOUNTS, QUEUE and DEVICES (approved mock row 16b). At 110 columns and up QUEUE stands beside
/// DEVICES. WAITING follows both, the full width, after one blank row, in at most `waiting_cap` rows. The docked Home
/// paints it.
fn home_below(th: &Theme, home: &HomeData, w: usize, waiting_cap: usize) -> Vec<Row> {
    let mut rows = vec![section(th, "ACCOUNTS", "window use · ↻ time to reset")];
    rows.extend(accounts_rows(th, &home.accounts, w, true));
    let side_by_side = w >= 110;
    let left_w = if side_by_side { beside_left(home, w) } else { w };
    let right_w = if side_by_side { w - left_w - 2 } else { w };
    let queue = queue_section(th, home, left_w, true, BUILD_NAME_W);
    let devices = device_rows(th, &home.devices, right_w);
    if side_by_side {
        rows.extend(beside(queue, devices, left_w));
    } else {
        rows.extend(queue);
        rows.extend(devices);
    }
    let waiting = waiting_rows(th, home, w, waiting_cap);
    if !waiting.is_empty() {
        rows.push(Row::new());
        rows.extend(waiting);
    }
    rows
}

/// The RUNNING heading, on as many rows as its counts need: the daemon's tally of every running lane (`home_lines`), not
/// the number of rows below it. `note` is inserted into the first row, which leaves it its room and ends in the rule.
/// `jobs` is the running background commands, which the heading names while no lane runs.
fn running_head(th: &Theme, w: usize, note: Option<&str>, jobs: usize) -> Vec<Row> {
    let mut title = Row::new().s("RUNNING", th.bold(Slot::Title)).sp(2);
    if let Some(note) = note {
        insert_note(&mut title, note, th.bold(Slot::Key));
    }
    let mut lines = home_lines(title.width(), w, jobs).into_iter();
    let first = running_row(th, title, lines.next().unwrap_or_default()).sp(1).rule(th.fg(Slot::Border));
    std::iter::once(first).chain(lines.map(|line| running_row(th, Row::new(), line))).collect()
}

/// The RUNNING section: its heading `head` (`running_head`), then the column header and the lanes that fit `room`, which
/// counts no heading row. `variant` picks the RUNNING layout (0 is the wide table); the docked Home paints variant 0.
fn running_rows(th: &Theme, home: &HomeData, variant: usize, w: usize, room: usize, head: Vec<Row>) -> Vec<Row> {
    let mut lanes: Vec<&HomeLane> = home.lanes.iter().filter(|lane| lane.state.active()).collect();
    lanes.sort_by_key(|lane| (lane.state == St::Fail, lane.state as usize, std::cmp::Reverse(lane.elapsed_secs.unwrap_or(0))));
    // Background commands come first: after a full machine's lanes they would never be on screen.
    let active: Vec<&HomeLane> = home.jobs.iter().chain(lanes).collect();
    let mut rows = head;
    let shown;
    let hidden: Vec<&'static str>;
    if variant == 0 {
        shown = active.len().min(room.saturating_sub(1));
        let (table, dropped) = lane_table(th, &active, shown, w, false);
        rows.extend(table);
        hidden = dropped;
    } else {
        let faint = th.fg(Slot::Faint);
        let name_w = if w >= 100 { 18 } else { 14 };
        let model_w = if w >= 110 { 24 } else { 17 };
        let show_model = w >= 64;
        hidden = if show_model { Vec::new() } else { vec!["model"] };
        shown = active.len().min(room / 2);
        for lane in &active[..shown] {
            let (seat, seat_slot) = seat_look(&lane.seat);
            let st = th.fg(lane.state.slot());
            let failed = lane.state == St::Fail;
            let mut row = Row::new()
                .s(format!("{} ", lane.state.glyph()), st)
                .s(fit(&clip(&lane.name, name_w), name_w + 1), if failed { st.add_modifier(Modifier::BOLD) } else { th.bold(Slot::Value) })
                .s(fit(&clip(seat, 5), 6), th.fg(seat_slot));
            if show_model {
                let model = model_label(lane.model.as_deref(), lane.thinking.as_deref(), model_w < 20);
                row = row.s(format!("{} ", fit(&model, model_w)), th.fg(Slot::Label));
            }
            let tail = Row::new()
                .s(rfit(&tok_s_text(lane.tok_s), 6), th.fg(Slot::StStream))
                .s(rfit(&elapsed_text(lane.elapsed_secs), 7), th.fg(Slot::Label))
                .s(rfit(&tokens_text(lane.tokens), 7), th.fg(Slot::Label));
            rows.push(row.right(w, tail));
            let word = if failed { "FAILED " } else { "" };
            rows.push(
                Row::new()
                    .s("  ⎿ ", faint)
                    .s(word, st.add_modifier(Modifier::BOLD))
                    .s(clip(&lane.now, w.saturating_sub(4 + word.len())), if failed { st } else { th.fg(Slot::Body) }),
            );
        }
    }
    // Once a job is cut, every lane is cut too (jobs come first), so the pointer to Agents is only true with no job cut.
    rows.extend(lane_more_rows(th, active.len() - shown, &hidden, w, shown >= home.jobs.len()));
    rows
}

/// The PROJECT column's width, before its gap.
const PROJECT_W: usize = 12;

/// The last path component of a project the feed names by path (`/Users/x/frank` gives `frank`); a project with no
/// `/` is its own label.
pub(crate) fn project_label(project: &str) -> &str {
    if project.contains('/') {
        project.trim_end_matches('/').rsplit('/').next().unwrap_or("")
    } else {
        project
    }
}

/// Home's RUNNING table: its column header, then the first `shown` of `lanes`, which the caller has sorted. With
/// `project` a PROJECT column follows AGENT. Returns the rows and the optional columns the width dropped, in the
/// order the notice names them.
pub(crate) fn lane_table(th: &Theme, lanes: &[&HomeLane], shown: usize, w: usize, project: bool) -> (Vec<Row>, Vec<&'static str>) {
    let faint = th.fg(Slot::Faint);
    let name_w = if w >= 100 { 18 } else { 14 };
    let model_w = if w >= 110 { 24 } else { 17 };
    // Optional columns: seat, model, time, tokens, cost, then project. They drop in the order 4, 3, 1, 2, 0, and
    // project drops last of them, so it can show in the default dock after the older optional columns are gone.
    let widths = [6usize, model_w + 1, 7, 7, 9, PROJECT_W + 1];
    let names = ["seat", "model", "time", "tokens", "cost", "project"];
    let mut on = [true, true, true, true, true, project];
    let order: &[usize] = if project { &[4, 3, 1, 2, 0, 5] } else { &[4, 3, 1, 2, 0] };
    let need = |on: &[bool; 6]| {
        10 + name_w + 1 + 6 + on.iter().zip(widths.iter()).filter(|(o, _)| **o).map(|(_, x)| *x).sum::<usize>()
    };
    let mut hidden: Vec<&'static str> = Vec::new();
    for &ix in order {
        if need(&on) + 14 <= w {
            break;
        }
        on[ix] = false;
        hidden.push(names[ix]);
    }
    if let Some(pos) = hidden.iter().position(|name| *name == "cost") {
        // Cost drops first; the notice names it last, so a narrow Home still names the older columns.
        let cost = hidden.remove(pos);
        hidden.push(cost);
    }
    let free = w.saturating_sub(need(&on));
    // The name column grows to the longest lane name, up to a third of the pane, and leaves NOW 30 cells.
    let longest = lanes.iter().map(|lane| lane.name.width()).max().unwrap_or(0);
    let grow = longest.min(w / 3).saturating_sub(name_w).min(free.saturating_sub(30));
    let name_w = name_w + grow;
    let msg_w = free - grow;
    let mut header = Row::new().s(fit("STATE", 10), faint).s(fit("AGENT", name_w + 1), faint);
    if on[5] {
        header = header.s(fit("PROJECT", PROJECT_W + 1), faint);
    }
    if on[0] {
        header = header.s(fit("SEAT", 6), faint);
    }
    if on[1] {
        header = header.s(fit("MODEL:THINK", model_w + 1), faint);
    }
    header = header.s(fit("NOW", msg_w), faint).s(rfit("TOK/S", 6), faint);
    if on[2] {
        header = header.s(rfit("TIME", 7), faint);
    }
    if on[3] {
        header = header.s(rfit("TOKENS", 7), faint);
    }
    if on[4] {
        header = header.s(rfit("COST", 9), faint);
    }
    let mut rows = vec![header];
    for lane in &lanes[..shown] {
        let (seat, seat_slot) = seat_look(&lane.seat);
        let st = th.fg(lane.state.slot());
        let failed = lane.state == St::Fail;
        let mut row = Row::new()
            .s(fit(&format!("{} {}", lane.state.glyph(), lane.state.word()), 10), if failed { st.add_modifier(Modifier::BOLD) } else { st })
            .s(fit(&clip(&lane.name, name_w), name_w + 1), if failed { st } else { th.fg(Slot::Value) });
        if on[5] {
            let label = project_label(lane.project.as_deref().unwrap_or(""));
            let label = if label.is_empty() { "-" } else { label };
            row = row.s(fit(&clip(label, PROJECT_W), PROJECT_W + 1), th.fg(Slot::Label));
        }
        if on[0] {
            row = row.s(fit(&clip(seat, 5), 6), th.fg(seat_slot));
        }
        if on[1] {
            let model = model_label(lane.model.as_deref(), lane.thinking.as_deref(), model_w < 20);
            row = row.s(format!("{} ", fit(&model, model_w)), th.fg(Slot::Label));
        }
        row = row
            .s(fit(&lane.now, msg_w), if failed { st } else { th.fg(Slot::Body) })
            .s(rfit(&tok_s_text(lane.tok_s), 6), th.fg(Slot::StStream));
        if on[2] {
            row = row.s(rfit(&elapsed_text(lane.elapsed_secs), 7), th.fg(Slot::Label));
        }
        if on[3] {
            row = row.s(rfit(&tokens_text(lane.tokens), 7), th.fg(Slot::Label));
        }
        if on[4] {
            row = row.s(rfit(&cost_text(lane.cost_micros), 9), th.fg(Slot::Label));
        }
        rows.push(row);
    }
    (rows, hidden)
}

/// The RUNNING notice under its lanes: `+{cut} more` when `cut` rows are left out, with ` · 2 Agents shows them all`
/// when `agents` is set, since Agents lists the cut rows (lanes, not background jobs), and the columns `hidden` names
/// when the width dropped any. One row, or none when neither applies.
pub(crate) fn lane_more_rows(th: &Theme, cut: usize, hidden: &[&'static str], w: usize, agents: bool) -> Vec<Row> {
    let faint = th.fg(Slot::Faint);
    let mut more = String::new();
    if cut > 0 {
        more = if agents { format!("+{cut} more · 2 Agents shows them all") } else { format!("+{cut} more") };
    }
    let mut indent = 2;
    if !hidden.is_empty() {
        if more.is_empty() {
            // The full list keeps the indent; when it does not fit, the notice starts flush left, as on Agents.
            more = hidden_notice_text(hidden, w, usize::MAX, false);
            if cell_width(&more) + indent > w {
                indent = 0;
                more = hidden_notice_text(hidden, w, w, false);
            }
        } else {
            // The `+N more` part stays whole in front of the notice.
            let budget = w.saturating_sub(indent + cell_width(&more) + cell_width(" · "));
            let notice = hidden_notice_text(hidden, w, budget, false);
            if cell_width(&notice) <= budget {
                more.push_str(" · ");
                more.push_str(&notice);
            }
        }
    }
    if more.is_empty() {
        return Vec::new();
    }
    vec![Row::new().sp(indent).s(more, faint)]
}

/// Fewest columns that draw the run's rate row; a narrower Home keeps its rows for the lanes.
const RATE_MIN_W: usize = 50;

/// The last row of RUNNING: the run's token rate over the last feeds as a sparkline, its rate now, and what the
/// lanes RUNNING lists have cost. None below [`RATE_MIN_W`] and while RUNNING lists no running lane.
fn rate_row(th: &Theme, feed: &HomeFeed, w: usize) -> Option<Row> {
    let home = &feed.data;
    if w < RATE_MIN_W || !home.lanes.iter().any(|lane| lane.running && lane.state.active()) {
        return None;
    }
    let head = Row::new().sp(2).s("tok/s ", th.fg(Slot::Faint));
    let at = head.width();
    let (cost, partial) = home.run_cost();
    // The Usage tab's mark for a total that lacks some prices.
    let mark = if partial && cost.is_some() { " (est)" } else { "" };
    let tail = Row::new()
        .s(rfit(&tok_s_text(home.run_tok_s()), 7), th.fg(Slot::StStream))
        .s(format!(" · running {}{mark}", cost_text(cost)), th.fg(Slot::Label));
    let cells = w.saturating_sub(at + tail.width()).min(RATE_SAMPLES);
    // The newest samples that fit.
    let values = feed.rates.iter().skip(feed.rates.len().saturating_sub(cells)).map(|&rate| u64::from(rate)).collect();
    let mut row = head.sp(cells).join(tail);
    row.graph = Some(RowGraph { at, values, style: th.fg(Slot::MeterCool) });
    Some(row)
}

fn accounts_rows(th: &Theme, accounts: &[HomeAccount], w: usize, heads: bool) -> Vec<Row> {
    let mut ordered: Vec<&HomeAccount> = accounts.iter().collect();
    ordered.sort_by(|a, b| crate::ui::plan_quota::provider_order(&a.provider, &b.provider));
    let mut rows = Vec::new();
    for group in ordered.chunk_by(|a, b| a.provider == b.provider) {
        if heads {
            provider_head(th, &group[0].provider, &mut rows);
        }
        for account in group {
            // Each window row fixes the name column (13) and a space (1), the label (3) and a space (1), the
            // percent (4), the reset (` ↻` and 6, 8) and a gap (2), with a space after each bar: 19 cells a window
            // beside the bar. The bar takes an equal share of what is left and is drawn only at 3 cells or more, so
            // the rows span the sidebar.
            let n = account.windows.len();
            let bar_w = if n == 0 {
                0
            } else {
                let avail = w.saturating_sub(14 + 19 * n);
                if avail / n >= 3 { avail / n } else { 0 }
            };
            // The shown name the host published for the account's label, else the label as the feed gives it.
            let name = crate::ui::plan_quota::account_name(&account.name).unwrap_or_else(|| account.name.clone());
            let mut row = Row::new()
                .s(fit(&name, 13), th.fg(provider_slot(&account.provider)))
                .s(" ", th.fg(Slot::Label));
            for window in &account.windows {
                row = row.s(fit(&window.label, 3), th.fg(Slot::Label)).s(" ", th.fg(Slot::Label));
                if bar_w > 0 {
                    row = row.join(bar(th, window.percent, bar_w, heat(window.percent))).sp(1);
                }
                row = row
                    .s(rfit(&format!("{}%", window.percent), 4), th.bold(heat(window.percent)))
                    .s(format!(" ↻{}", fit(&window.reset, 6)), th.fg(Slot::Faint))
                    .sp(2);
            }
            if account.failed {
                let style = th.bold(Slot::StFail);
                // Continuation rows start at column 14, past the name column and its space.
                let mut lines = wrap_parts(&account.note.split(" · ").collect::<Vec<_>>(), " · ", w.saturating_sub(row.width() + 2), w.saturating_sub(14)).into_iter();
                rows.push(row.s(format!("✗ {}", lines.next().unwrap_or_default()), style));
                rows.extend(lines.map(|line| Row::new().sp(14).s(line, style)));
            } else {
                rows.push(row.s(account.note.as_str(), th.fg(Slot::Body)));
            }
        }
    }
    rows
}

/// The Devices tab's QUEUE box: the land heads, then every build ticket.
pub(crate) fn queue_rows(th: &Theme, home: &HomeData, w: usize) -> Vec<Row> {
    queue_section(th, home, w, false, BUILD_NAME_W)
}

/// A QUEUE section. With `running_only`, as on Home, the waiting tickets and their count are left to
/// [`waiting_rows`], each running build takes one row and `name_w` is not used.
fn queue_section(th: &Theme, home: &HomeData, w: usize, running_only: bool, name_w: usize) -> Vec<Row> {
    let land_count = home.land_heads.as_ref().map_or_else(|| "-".to_owned(), |heads| heads.len().to_string());
    let build_text = home.builds.as_ref().map_or_else(
        || "build -".to_owned(),
        |builds| {
            let running = builds.iter().filter(|build| build.running).count();
            let waiting = builds.len() - running;
            let ssh: Vec<&HomeDevice> =
                home.devices.iter().filter(|device| !device.home && device.reachable && device.gate_total.is_some()).collect();
            let waiting_text = |sep: &str| if running_only { String::new() } else { format!("{sep}{waiting} waiting") };
            if ssh.is_empty() {
                // A gate coordinator with no compile running names no machine, so it is no build on this machine.
                let placed = builds.iter().filter(|build| build.running && build.machine.is_some()).count();
                return format!("build {placed} running{}", waiting_text(", "));
            }
            let used: u32 = ssh.iter().map(|device| device.gate_run.unwrap_or(0)).sum();
            let total: u32 = ssh.iter().filter_map(|device| device.gate_total).sum();
            let local = builds.iter().filter(|build| build.running && build.machine.as_deref() == Some(LOCAL_MACHINE)).count();
            let local_text = if local > 0 { format!(" · {local} local") } else { String::new() };
            format!("slots {used}/{total}{}{local_text}", waiting_text(" · "))
        },
    );
    let mut rows = vec![section(th, "QUEUE", &format!("land {land_count} · {build_text}"))];
    let sha = w >= 56;
    for (i, land) in home.land_heads.iter().flatten().enumerate() {
        let mut row = Row::new()
            .s(if i == 0 { " land  " } else { "       " }, th.fg(Slot::Label))
            .s(format!("{} ", land.position), th.fg(land.state.slot()))
            .s(fit(&clip(&land.unit, 12), 13), th.fg(Slot::Value))
            .s(fit(&clip(&land.lane, 10), 11), th.fg(Slot::Label));
        if sha {
            row = row.s(fit(&land.sha, 8), th.fg(Slot::Faint));
        }
        rows.push(row.s(land.status.as_str(), th.fg(land.state.slot())));
    }
    if running_only {
        rows.extend(running_build_rows(th, home, w));
    } else {
        rows.extend(build_rows(th, home, w, name_w, |_| true));
    }
    rows
}

/// What a build builds, as a row says it.
struct Builds {
    /// The subcommand with every target (`check frank-sidebar, frank-chat`).
    all: String,
    /// The subcommand with the first target and the count of the others (`check frank-sidebar +1`).
    brief: String,
    /// The targets alone without their `frank-` prefix, for a row too narrow for more.
    short: String,
}

/// What a build builds, from its command. The slot records a cargo command as the subcommand and its selectors joined
/// by `_` (`cargo build_p-frank-cli_bin-frank`), so a row names the targets, else the packages.
fn builds_what(command: &str) -> Builds {
    let whole = |text: &str| Builds { all: text.to_owned(), brief: text.to_owned(), short: text.to_owned() };
    if command.starts_with("check run from this Mac") {
        return whole("gate check");
    }
    let Some(rest) = command.strip_prefix("cargo ") else {
        return whole(command);
    };
    let mut parts = rest.split('_');
    let sub = parts.next().unwrap_or_default();
    let (mut targets, mut packages, mut workspace) = (Vec::new(), Vec::new(), false);
    for part in parts.map(|part| part.trim_start_matches('-')) {
        match part.split_once('-') {
            Some(("p" | "package", name)) => packages.push(name),
            Some(("bin" | "test" | "example" | "bench", name)) => targets.push(name),
            _ => workspace |= matches!(part, "workspace" | "all"),
        }
    }
    let names = if targets.is_empty() { packages } else { targets };
    if let Some(first) = names.first() {
        let more = if names.len() > 1 { format!(" +{}", names.len() - 1) } else { String::new() };
        let short: Vec<&str> = names.iter().map(|name| name.strip_prefix("frank-").unwrap_or(name)).collect();
        Builds {
            all: format!("{sub} {}", names.join(", ")),
            brief: format!("{sub} {first}{more}"),
            short: short.join(", "),
        }
    } else if workspace {
        Builds { short: "workspace".to_owned(), ..whole(&format!("{sub} workspace")) }
    } else {
        whole(sub)
    }
}

/// A build's name and what it builds. A test copy says what it is for: the agent that owns it builds `test copy
/// <commit>`; with no owner the copy of the commit is the name.
fn build_words(build: &HomeBuild) -> (Cow<'_, str>, Builds) {
    let command = builds_what(&build.command);
    match (build.lane.strip_prefix(TEST_COPY), build.owner.as_deref()) {
        (Some(commit), Some(owner)) if !owner.starts_with(TEST_COPY) => {
            let copy = format!("test copy {commit}");
            (Cow::Borrowed(owner), Builds { all: copy.clone(), brief: copy, short: commit.to_owned() })
        }
        (Some(commit), _) => (Cow::Owned(format!("test copy {commit}")), command),
        (None, _) => (Cow::Borrowed(build.name()), command),
    }
}

/// The holder prefix of the builds that make a copy of the program to test; the commit follows it.
const TEST_COPY: &str = "verify-kit-";

/// A build's time as its status head gives it: `9:00` for `waiting 9:00, …`.
fn build_time(build: &HomeBuild) -> &str {
    let head = status_head(&build.status).0;
    head.split_once(' ').map_or(head, |(_, time)| time)
}

/// Home's running builds, one row each: the glyph, the name, the machine, what it builds and the time. The name keeps
/// its whole width while what it builds keeps [`NARROW_WHAT_W`] cells, or the name is down to [`NARROW_NAME_W`]; the
/// machine goes before what it builds is cut below [`BUILDS_WHAT_MIN`] cells. Below [`NARROW_QUEUE_W`] columns the
/// rows drop their `build` label.
fn running_build_rows(th: &Theme, home: &HomeData, w: usize) -> Vec<Row> {
    let builds: Vec<&HomeBuild> = home.builds.iter().flatten().filter(|build| build.running).collect();
    let words: Vec<(Cow<'_, str>, Builds)> = builds.iter().map(|build| build_words(build)).collect();
    let (name, machine, cmd, time) = running_widths(&builds, &words);
    let narrow = w < NARROW_QUEUE_W;
    let lead = if narrow { 1 } else { BUILD_CONT };
    let room = w.saturating_sub(lead + 2 + time + 1);
    let keeps = cmd.min(NARROW_WHAT_W);
    let name_w = name.min(room.saturating_sub(keeps + 1).max(NARROW_NAME_W)).min(room);
    let left = room.saturating_sub(name_w + 1);
    let machine_w = if machine > 0 && left >= machine + 1 + cmd.min(BUILDS_WHAT_MIN) { machine } else { 0 };
    let cmd_w = left.saturating_sub(if machine_w > 0 { machine_w + 1 } else { 0 });
    builds
        .iter()
        .zip(&words)
        .enumerate()
        .map(|(i, (build, (name, what)))| {
            let label = match (narrow, i) {
                (true, _) => " ",
                (false, 0) => " build ",
                (false, _) => "       ",
            };
            let mut row = Row::new()
                .s(label, th.fg(Slot::Label))
                .s(format!("{} ", St::Tool.glyph()), th.fg(St::Tool.slot()))
                .s(fit(&clip(name, name_w), name_w), th.fg(Slot::Label));
            if machine_w > 0 {
                row = row.sp(1).s(fit(build.machine.as_deref().unwrap_or(""), machine_w), th.fg(Slot::Faint));
            }
            if cmd_w > 0 {
                let what = if what.all.width() > cmd_w { &what.short } else { &what.all };
                row = row.sp(1).s(fit(&clip(what, cmd_w), cmd_w), th.fg(Slot::Body));
            }
            row.right(w, Row::new().s(build_time(build).to_owned(), th.fg(St::Tool.slot())))
        })
        .collect()
}

/// The columns under which Home's running rows drop their `build` label.
const NARROW_QUEUE_W: usize = 40;
/// The cells what a build builds keeps in a narrow row, the name giving way.
const NARROW_WHAT_W: usize = 6;
/// The cells a name keeps however narrow the row is.
const NARROW_NAME_W: usize = 12;

/// The widest name, machine, built thing and time among Home's running builds.
fn running_widths(builds: &[&HomeBuild], words: &[(Cow<'_, str>, Builds)]) -> (usize, usize, usize, usize) {
    let widest = |texts: &mut dyn Iterator<Item = &str>| texts.map(UnicodeWidthStr::width).max().unwrap_or(0);
    (
        widest(&mut words.iter().map(|words| &*words.0)),
        widest(&mut builds.iter().filter_map(|build| build.machine.as_deref())),
        widest(&mut words.iter().map(|words| words.1.all.as_str())),
        widest(&mut builds.iter().map(|build| build_time(build))),
    )
}

/// The fewest cells what a build builds keeps before its row drops the machine.
const BUILDS_WHAT_MIN: usize = 12;

/// The seconds of waiting from which a time takes the warning colour.
const WAIT_WARN_SECS: u64 = 300;

fn wait_style(th: &Theme, secs: Option<u64>) -> Style {
    th.fg(if secs.is_some_and(|secs| secs > WAIT_WARN_SECS) { Slot::MeterWarm } else { Slot::Label })
}

/// The blank cells between two cells of the WAITING grid.
const GRID_GAP: usize = 3;

/// A machine a waiting build's ticket names, as Home shows it, and its colour: `local` is this machine's own name.
fn machine_look<'a>(home: &'a HomeData, machine: &'a str) -> (&'a str, Slot) {
    let local = machine == LOCAL_MACHINE;
    let mut peers = 0;
    let found = home.devices.iter().find_map(|device| {
        let slot = device_slot(device.home, &mut peers);
        (if local { device.home } else { device.name == machine }).then_some((device.name.as_str(), slot))
    });
    found.unwrap_or((machine, if local { Slot::DevLocal } else { Slot::Label }))
}

/// The waiting builds as one even grid `w` cells wide, row by row in the order given: each cell the build's name, what
/// it builds, the machine when its ticket names one (only that one can then run it) and its wait. The cells are as
/// many to a row as the widest of each fits, at least one; a cell too narrow keeps the name before what it builds.
fn wait_grid(th: &Theme, home: &HomeData, builds: &[&HomeBuild], w: usize) -> Vec<Vec<Row>> {
    let words: Vec<(Cow<'_, str>, Builds)> = builds.iter().map(|build| build_words(build)).collect();
    let machines: Vec<Option<(&str, Slot)>> =
        builds.iter().map(|build| build.machine.as_deref().map(|machine| machine_look(home, machine))).collect();
    let widest = |texts: &mut dyn Iterator<Item = &str>| texts.map(UnicodeWidthStr::width).max().unwrap_or(0);
    let gap = |width: usize| if width > 0 { width + 1 } else { 0 };
    let name = widest(&mut words.iter().map(|words| &*words.0));
    // The machine stands after what its build builds, so only a cell that names one is wider for it.
    let what = words
        .iter()
        .zip(&machines)
        .map(|(words, machine)| words.1.brief.width() + machine.map_or(0, |machine| machine.0.width() + 1))
        .max()
        .unwrap_or(0);
    let time = widest(&mut builds.iter().map(|build| build_time(build)));
    let full = name + gap(what) + 1 + time;
    let per_row = ((w.saturating_sub(1) + GRID_GAP) / (full + GRID_GAP)).max(1);
    let cell_w = (w.saturating_sub(1) + GRID_GAP) / per_row - GRID_GAP;
    // What a narrow cell has for the name, then for what it builds and its machine.
    let room = cell_w.saturating_sub(time + 1);
    let name_w = name.min(room);
    let what_w = what.min((room - name_w).saturating_sub(1));
    let cells: Vec<Row> = builds
        .iter()
        .zip(words.iter().zip(&machines))
        .map(|(build, ((name, what), machine))| {
            let mut cell = Row::new().s(fit(&clip(name, name_w), name_w), th.fg(Slot::Body));
            // Under 4 cells there is no room to say anything of what it builds.
            if what_w >= 4 {
                let least = what.brief.width().min(what.short.width());
                let machine = machine.filter(|machine| least + machine.0.width() < what_w);
                let room = what_w - machine.map_or(0, |machine| machine.0.width() + 1);
                let what = if what.brief.width() > room { &what.short } else { &what.brief };
                let what = clip(what, room);
                let mut used = what.width();
                cell = cell.sp(1).s(what, th.fg(Slot::Faint));
                if let Some((machine, slot)) = machine {
                    used += machine.width() + 1;
                    cell = cell.sp(1).s(machine.to_owned(), th.fg(slot));
                }
                cell = cell.sp(what_w.saturating_sub(used));
            }
            let time = Row::new().s(rfit(build_time(build), time), wait_style(th, build.waited_secs));
            cell.right(cell_w, time)
        })
        .collect();
    let mut cells = cells.into_iter();
    std::iter::from_fn(|| {
        let row: Vec<Row> = cells.by_ref().take(per_row).collect();
        (!row.is_empty()).then_some(row)
    })
    .collect()
}

/// Home's WAITING section in at most `cap` rows: the heading with the count and the longest wait, then the grid of
/// waiting builds, longest wait first. What does not fit is one `+N more` line, which counts builds. Empty when none
/// waits.
fn waiting_rows(th: &Theme, home: &HomeData, w: usize, cap: usize) -> Vec<Row> {
    let mut waiting: Vec<&HomeBuild> = home.builds.iter().flatten().filter(|build| !build.running).collect();
    if waiting.is_empty() || cap == 0 {
        return Vec::new();
    }
    waiting.sort_by(|a, b| b.waited_secs.cmp(&a.waited_secs).then_with(|| a.lane.cmp(&b.lane)));
    let longest = waiting[0];
    let title = || Row::new().s("WAITING", th.bold(Slot::Title)).sp(2);
    let head = title()
        .s(format!("{} · longest ", waiting.len()), th.fg(Slot::Label))
        .s(build_time(longest).to_owned(), wait_style(th, longest.waited_secs))
        .sp(1);
    if cap == 1 {
        // With room for the heading alone, the heading carries the note, without the longest wait where both do not fit.
        let note = format!("+{} more ", waiting.len());
        let head = if head.width() + note.width() > w {
            title().s(format!("{} ", waiting.len()), th.fg(Slot::Label))
        } else {
            head
        };
        return vec![head.s(note, th.fg(Slot::Faint)).rule(th.fg(Slot::Border))];
    }
    let mut grid = wait_grid(th, home, &waiting, w);
    let cut = grid.len() >= cap;
    if cut {
        grid.truncate(cap - 2);
    }
    let shown: usize = grid.iter().map(Vec::len).sum();
    let mut rows = vec![head.rule(th.fg(Slot::Border))];
    rows.extend(grid.into_iter().map(|cells| {
        cells.into_iter().enumerate().fold(Row::new().sp(1), |row, (i, cell)| {
            if i > 0 { row.sp(GRID_GAP).join(cell) } else { row.join(cell) }
        })
    }));
    if cut {
        rows.push(Row::new().sp(1).s(format!("+{} more", waiting.len() - shown), th.fg(Slot::Faint)));
    }
    rows
}

/// The agent-name column a build row shows on Home, in cells; a caller passes its own width to [`build_rows`].
pub(crate) const BUILD_NAME_W: usize = 10;

/// The cells of a QUEUE row before its machine, command and status: the label, the glyph and the name column of
/// `name_w` cells with its gap.
fn build_lead(name_w: usize) -> usize {
    7 + 2 + name_w + 1
}

/// The widest a status cell gets: the longest head word (`waiting 2:14`) over every ticket, at least 13.
const BUILD_STATUS_MAX: usize = 40;

/// The cells a continuation line is indented by: the width of a row's label before its glyph, so a note or a command
/// that does not fit its row reads under the row's glyph.
const BUILD_CONT: usize = 7;

/// A build ticket's status split at its reason: `waiting 2:14` and `gate-host is short of memory` for
/// `waiting 2:14, gate-host is short of memory`. A running ticket has no reason.
fn status_head(status: &str) -> (&str, Option<&str>) {
    match status.split_once(", ") {
        Some((head, note)) => (head, Some(note)),
        None => (status, None),
    }
}

/// The widest machine name over every build ticket, the cells the widest command takes (at least 6, or 0
/// when no ticket names a command) and the status column: the longest head word, at least 13.
fn build_widths(home: &HomeData) -> (usize, usize, usize) {
    let builds = home.builds.as_deref().unwrap_or_default();
    let machine = builds.iter().filter_map(|build| build.machine.as_deref()).map(UnicodeWidthStr::width).max().unwrap_or(0);
    let cmd = builds.iter().map(|build| build.command.width()).max().unwrap_or(0);
    let status = builds.iter().map(|build| status_head(&build.status).0.width()).max().unwrap_or(0).clamp(13, BUILD_STATUS_MAX);
    (machine, if cmd == 0 { 0 } else { cmd.max(6) }, status)
}

/// Width of the left column when QUEUE stands beside DEVICES in a `w`-cell pane: what its running builds' rows
/// need, up to half the pane, and never under [`BESIDE_LEFT`].
fn beside_left(home: &HomeData, w: usize) -> usize {
    let builds: Vec<&HomeBuild> = home.builds.iter().flatten().filter(|build| build.running).collect();
    let words: Vec<(Cow<'_, str>, Builds)> = builds.iter().map(|build| build_words(build)).collect();
    let (name, machine, cmd, time) = running_widths(&builds, &words);
    let need = BUILD_CONT + 2 + name + if machine > 0 { machine + 1 } else { 0 } + 1 + cmd + 1 + time;
    need.min(w.saturating_sub(2) / 2).max(BESIDE_LEFT)
}

/// The build tickets `keep` accepts as rows, each ticket's group after the last, as Devices draws them. The columns
/// are sized over every ticket, so the running and waiting rows share one layout. The agent name takes `name_w` cells.
pub(crate) fn build_rows(th: &Theme, home: &HomeData, w: usize, name_w: usize, keep: impl Fn(&HomeBuild) -> bool) -> Vec<Row> {
    build_tickets(th, home, w, name_w, keep).into_iter().flatten().collect()
}

/// The build tickets `keep` accepts, one group of rows each. A command that does not fit its column, and a waiting
/// reason, move whole to one continuation row under the ticket's row, indented by [`BUILD_CONT`] and cut only when it
/// still does not fit. A group is never split: a ticket's continuation line is always with its row.
fn build_tickets(th: &Theme, home: &HomeData, w: usize, name_w: usize, keep: impl Fn(&HomeBuild) -> bool) -> Vec<Vec<Row>> {
    let (widest_machine, widest_cmd, status_w) = build_widths(home);
    let fixed = build_lead(name_w) + status_w;
    // The live feed leaves every build command empty, so reserve no command columns then and let the
    // machine name take the room instead.
    let no_cmd = widest_cmd == 0;
    // A narrow pane drops the machine name before it cuts a command.
    let machine_w =
        if widest_machine > 0 && w.saturating_sub(fixed) >= widest_machine + 1 + widest_cmd { widest_machine } else { 0 };
    let cmd_w = if no_cmd {
        0
    } else {
        w.saturating_sub(fixed + if machine_w > 0 { machine_w + 1 } else { 0 }).max(6)
    };
    let mut tickets = Vec::new();
    for (i, build) in home.builds.iter().flatten().filter(|build| keep(build)).enumerate() {
        // A ticket holding a build slot draws the running glyph; a waiting one draws the queued glyph.
        let st = if build.running { St::Tool } else { St::Queue };
        let (head, note) = status_head(&build.status);
        let cmd_fits = no_cmd || build.command.width() <= cmd_w;
        let mut row = Row::new()
            .s(if i == 0 { " build " } else { "       " }, th.fg(Slot::Label))
            .s(format!("{} ", st.glyph()), th.fg(st.slot()))
            .s(fit(&clip(build.name(), name_w), name_w + 1), th.fg(Slot::Label));
        if machine_w > 0 {
            row = row
                .s(fit(build.machine.as_deref().unwrap_or(""), machine_w), th.fg(Slot::Faint))
                .s(" ", th.fg(Slot::Faint));
        }
        if !no_cmd {
            row = row.s(if cmd_fits { fit(&build.command, cmd_w) } else { " ".repeat(cmd_w) }, th.fg(Slot::Body));
        }
        let mut ticket = vec![row.s(rfit(head, status_w), th.fg(st.slot()))];
        let mut rest = Vec::new();
        // The reason comes first: what a narrow row cuts is then the command.
        rest.extend(note);
        if !cmd_fits {
            rest.push(build.command.as_str());
        }
        if !rest.is_empty() {
            ticket.push(
                Row::new()
                    .s(" ".repeat(BUILD_CONT), th.fg(Slot::Faint))
                    .s(fit(&rest.join("; "), w.saturating_sub(BUILD_CONT)), th.fg(st.slot())),
            );
        }
        tickets.push(ticket);
    }
    tickets
}

pub(crate) fn meter(th: &Theme, label: &str, pct: Option<u32>, bar_w: usize) -> Row {
    let row = Row::new().s(format!("{label} "), th.fg(Slot::Label));
    match pct {
        Some(pct) => {
            let row = if bar_w > 0 { row.join(bar(th, pct, bar_w, heat(pct))).sp(1) } else { row };
            row.s(rfit(&format!("{pct}%"), 4), th.fg(heat(pct))).sp(2)
        }
        None => row.s(fit("n/a", if bar_w > 0 { bar_w + 5 } else { 4 }), th.fg(Slot::Faint)).sp(2),
    }
}

fn device_rows(th: &Theme, devices: &[HomeDevice], w: usize) -> Vec<Row> {
    let hot = devices.iter().filter(|device| device.reachable && device.cpu.is_some_and(|cpu| cpu >= 85)).count();
    // The daemon always marks this machine reachable, so it is up only once its report is in, as on Devices.
    let up = devices.iter().filter(|device| device.reachable && device.reported).count();
    let mut rows = vec![section(th, "DEVICES", &format!("{up} up · {hot} hot"))];
    let names: Vec<String> =
        devices.iter().map(|device| format!("{}{}", device.name, if device.home { " ⌂" } else { "" })).collect();
    // An unreachable machine's readings are absent, as on Devices: its meters draw `n/a` and its gate counts `-`.
    let gates: Vec<String> = devices
        .iter()
        .map(|device| {
            let up = device.reachable;
            gate_text(device.gate_run.filter(|_| up), device.gate_total.filter(|_| up), device.gate_queued)
        })
        .collect();
    let gate_w = gates.iter().map(|gate| gate.width()).max().unwrap_or(0);
    let mut name_w = names.iter().map(|name| name.width() + 1).max().unwrap_or(0).max(9);
    // The bars take what the widest name, the meters' 33 fixed columns and the widest gate text leave.
    let mut bar_w = (w.saturating_sub(name_w + 33 + gate_w) / 3).min(12);
    let mut gap = 2;
    if bar_w < 3 {
        bar_w = 0;
        // Without bars the meters take 30 columns. A row still too wide narrows the gap after each meter.
        if name_w + 30 + gate_w > w {
            gap = 1;
        }
    }
    // Still too wide at 9 columns a meter: keep every name telling its device apart, at least 7 columns, by
    // dropping whole meters from every row (gpu, then mem, then cpu) before cutting further into the names.
    let mut meters = 3;
    if bar_w == 0 && name_w + 27 + gate_w > w {
        let min_w = distinct_name_w(&names, name_w);
        while meters > 0 && w < 9 * meters + gate_w + min_w {
            meters -= 1;
        }
        name_w = name_w.min(w.saturating_sub(9 * meters + gate_w));
    }
    let cell = |label: &str, pct: Option<u32>| {
        let mut row = meter(th, label, pct, bar_w);
        // `meter` ends in its own two-column gap.
        row.cells.pop();
        row.sp(gap)
    };
    for (((device, slot), name), text) in devices.iter().zip(device_slots(devices)).zip(&names).zip(gates) {
        let gate = if text == "gate idle" || text == "gate -" {
            Row::new().s(text, th.fg(Slot::Faint))
        } else {
            Row::new().s(text, th.fg(Slot::StGate))
        };
        // A cut name keeps one space before the next cell.
        let mut row = Row::new().s(fit(&clip(name, name_w.saturating_sub(1)), name_w), th.fg(slot));
        for (label, pct) in [("cpu", device.cpu), ("mem", device.mem), ("gpu", device.gpu)].into_iter().take(meters) {
            row = row.join(cell(label, pct.filter(|_| device.reachable)));
        }
        rows.push(row.join(gate));
    }
    rows
}

/// The narrowest name column, at least 7 columns and never over `name_w`, in which names cut to one column
/// less still tell their devices apart.
pub(crate) fn distinct_name_w<S: AsRef<str>>(names: &[S], name_w: usize) -> usize {
    let tells_apart = |k: usize| {
        names.iter().enumerate().all(|(i, a)| {
            let a = a.as_ref();
            names[i + 1..].iter().map(AsRef::as_ref).all(|b| a == b || clip(a, k.saturating_sub(1)) != clip(b, k.saturating_sub(1)))
        })
    };
    (name_w.min(7)..name_w).find(|&k| tells_apart(k)).unwrap_or(name_w)
}

/// The gate text of a device row: `gate {run}/{total}` when both are known, with `+{queued}`
/// appended when the queued count is known; `gate idle` when nothing runs and nothing waits. With no
/// running count it is `gate -+{queued}` when something is known to wait, else `gate -`.
pub(crate) fn gate_text(run: Option<u32>, total: Option<u32>, queued: Option<u32>) -> String {
    match (run, total, queued) {
        (Some(0), _, Some(0)) => "gate idle".to_owned(),
        (Some(run), Some(total), queued) => {
            let queued = queued.map_or_else(String::new, |queued| format!("+{queued}"));
            format!("gate {run}/{total}{queued}")
        }
        (Some(run), None, queued) => {
            let queued = queued.map_or_else(String::new, |queued| format!("+{queued}"));
            format!("gate {run}{queued}")
        }
        (None, _, Some(queued)) if queued > 0 => format!("gate -+{queued}"),
        _ => "gate -".to_owned(),
    }
}

/// The machine id the feed gives a lane that runs on this machine.
const LOCAL_MACHINE: &str = "local";

// ---------------------------------------------------------------------------------------------
// Frame.
// ---------------------------------------------------------------------------------------------

pub(crate) fn paint(buf: &mut Buffer, th: &Theme, area: Rect, y: u16, row: &Row) {
    let end = area.x + area.width;
    let mut x = area.x;
    let selected = th.c(Slot::SelBg);
    if row.hi {
        buf.set_style(Rect::new(area.x, y, area.width, 1), Style::default().bg(selected));
    }
    for (text, style) in &row.cells {
        if x >= end {
            break;
        }
        let room = usize::from(end - x);
        let style = if row.hi { style.bg(selected) } else { *style };
        let (next, _) = buf.set_stringn(x, y, clip(text, room), room, style);
        x = next;
    }
    if let Some(style) = row.fill {
        if x < end {
            let room = usize::from(end - x);
            buf.set_stringn(x, y, "─".repeat(room), room, style);
        }
    }
    if let Some(graph) = &row.graph {
        // Sparkline draws unclipped, so its rect is cut to the row and the buffer.
        let at = Rect::new(area.x + graph.at as u16, y, graph.values.len() as u16, 1);
        let at = at.intersection(Rect { y, height: 1, ..area }).intersection(buf.area);
        Sparkline::default().data(graph.values.iter().copied()).style(graph.style).render(at, buf);
    }
}

thread_local! {
    /// The docked panel's two seeds, dusk then paper, each parsed once per thread rather than on every paint.
    /// No file is read.
    static DOCKED_THEMES: (OnceCell<Theme>, OnceCell<Theme>) = const { (OnceCell::new(), OnceCell::new()) };
}

/// Runs `f` with the docked palette: the paper seed when the loaded theme is light, else dusk. The choice is
/// made on every call, so a theme change shows at the next paint.
pub(crate) fn with_docked_theme<R>(f: impl FnOnce(&Theme) -> R) -> R {
    let light = is_light(&crate::ui::theme::current());
    DOCKED_THEMES.with(|(dusk, paper)| {
        let (cell, seed) = if light { (paper, SEED_PAPER) } else { (dusk, SEED_DUSK) };
        f(cell.get_or_init(|| parse_theme(seed)))
    })
}

/// The relative luminance at which black and white backgrounds give a text colour equal contrast.
const EQUAL_CONTRAST_LUMINANCE: f64 = 0.179;

/// Whether `palette` is a light theme: its body text reads better on white than on black. A body text
/// colour with no known RGB value, `Color::Reset` included, is not light.
pub fn is_light(palette: &Palette) -> bool {
    rgb(palette.text).is_some_and(|text| relative_luminance(text) < EQUAL_CONTRAST_LUMINANCE)
}

/// The WCAG contrast ratio body text needs against its background.
const READABLE_CONTRAST: f64 = 4.5;

/// `fg`, darkened with its hue kept until it reads on the light background `bg`; a `bg` with no known RGB
/// value counts as white. `fg` comes back unchanged on a dark `bg`, when it already reads, or when it has no
/// known RGB value.
pub(crate) fn readable_on(fg: Color, bg: Color) -> Color {
    let Some((r, g, b)) = rgb(fg) else { return fg };
    let background = relative_luminance(rgb(bg).unwrap_or((255, 255, 255)));
    let readable = |text: (u8, u8, u8)| {
        let text = relative_luminance(text);
        (text.max(background) + 0.05) / (text.min(background) + 0.05) >= READABLE_CONTRAST
    };
    if background < EQUAL_CONTRAST_LUMINANCE || readable((r, g, b)) {
        return fg;
    }
    // Twentieths of the original channels, 95% down to black.
    let scaled = |twentieths: u16| {
        let channel = |c: u8| (u16::from(c) * twentieths / 20) as u8;
        (channel(r), channel(g), channel(b))
    };
    let (r, g, b) = (1..20).rev().map(scaled).find(|&text| readable(text)).unwrap_or((0, 0, 0));
    Color::Rgb(r, g, b)
}

/// The RGB value of an RGB or indexed colour (xterm's values); `None` for any other colour.
fn rgb(colour: Color) -> Option<(u8, u8, u8)> {
    const BASE: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x7f7f7f, 0xff0000,
        0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    Some(match colour {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(n @ 0..=15) => {
            let [_, r, g, b] = BASE[usize::from(n)].to_be_bytes();
            (r, g, b)
        }
        Color::Indexed(n @ 16..=231) => {
            let cube = usize::from(n - 16);
            (LEVELS[cube / 36], LEVELS[cube / 6 % 6], LEVELS[cube % 6])
        }
        Color::Indexed(n) => {
            let grey = 8 + 10 * (n - 232);
            (grey, grey, grey)
        }
        _ => return None,
    })
}

/// The WCAG relative luminance of an RGB value.
fn relative_luminance((r, g, b): (u8, u8, u8)) -> f64 {
    let linear = |channel: u8| {
        let c = f64::from(channel) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

/// What `paint_docked_body` painted: the tree area under the AGENTS rule (height 0 when there is none), whether
/// the condensed layout ran, the screen rect of QUEUE when it scrolls (else empty), and its body row count without its
/// heading.
pub(crate) struct DockedHome {
    pub(crate) tree: Rect,
    pub(crate) condensed: bool,
    pub(crate) list: Rect,
    pub(crate) list_total: usize,
}

/// Fewest rows, the AGENTS rule included, before the Home layout condenses.
pub(crate) const TREE_MIN: usize = 6;
/// Fewest tree rows while a chat is open: its title, lane header, meta and hint, frame, status and a message box of three
/// rows need them, so the box keeps its rows whichever way the split is set.
pub(crate) const CHAT_MIN: usize = 12;
/// Least width of the left column when QUEUE stands beside DEVICES.
const BESIDE_LEFT: usize = 48;

/// Rows the condensed Home gives each band and the tree. Bands are in priority order, each `(wanted, min, head)`
/// with its minimum already capped at its want and the `head` rows of its heading counted in both. Every band gets
/// one row, then the rest of its heading, then its minimum. The tree takes its share, its floor at `tree_floor` while
/// every band keeps a heading row, and whatever the bands do not want. The floor is `TREE_MIN`, or `CHAT_MIN` while a chat
/// is open, so the tree keeps its rows when the bands want more. With `keeps_share` true, while builds wait, the tree
/// keeps the whole split share, and an open chat its floor, while every band keeps a row. Past the minimums the band
/// `first` takes rows up to its want, then the others share the rest a row each in turn.
fn condensed_heights(
    body: usize,
    share_h: usize,
    bands: &[(usize, usize, usize)],
    tree_floor: usize,
    keeps_share: bool,
    first: usize,
) -> (Vec<usize>, usize) {
    let n = bands.len();
    let floor = tree_floor.min(body.saturating_sub(n));
    let mut tree_h = if keeps_share {
        share_h.min(body.saturating_sub(n)).max(if tree_floor > TREE_MIN { floor } else { 0 })
    } else {
        let sum_min: usize = bands.iter().map(|&(_, min, _)| min).sum();
        share_h.min(body.saturating_sub(sum_min)).max(floor)
    };
    let mut room = body.saturating_sub(tree_h);
    let mut got = vec![0usize; n];
    for i in 0..n {
        if room == 0 {
            break;
        }
        if bands[i].0 > 0 {
            got[i] = 1;
            room -= 1;
        }
    }
    let heads = bands.iter().map(|&(wanted, _, head)| head.min(wanted));
    let mins = bands.iter().map(|&(wanted, min, _)| min.min(wanted));
    for (i, want) in heads.enumerate().chain(mins.enumerate()) {
        let add = want.saturating_sub(got[i]).min(room);
        got[i] += add;
        room -= add;
    }
    let add = bands[first].0.saturating_sub(got[first]).min(room);
    got[first] += add;
    room -= add;
    loop {
        let mut moved = false;
        for i in 0..n {
            if room == 0 {
                break;
            }
            if got[i] < bands[i].0 {
                got[i] += 1;
                room -= 1;
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    tree_h += room;
    (got, tree_h)
}

/// Inserts `note` into a section heading straight after its title and its two spaces, before its summary.
fn insert_note(head: &mut Row, note: &str, style: Style) {
    let at = head.cells.len().min(2);
    head.cells.insert(at, (note.to_owned(), style));
}

/// Windows a section's rows (the first row is its heading) to `height` rows. All rows are kept when they fit;
/// otherwise the heading stays with `note` inserted after its title and `height - 1` body rows from `offset`.
fn window_rows(mut rows: Vec<Row>, height: usize, offset: usize, note: Option<&str>, th: &Theme) -> Vec<Row> {
    if height == 0 {
        return Vec::new();
    }
    if rows.len() <= height {
        rows.truncate(height);
        return rows;
    }
    let mut head = rows.remove(0);
    if let Some(note) = note {
        insert_note(&mut head, note, th.bold(Slot::Key));
    }
    let mut out = Vec::with_capacity(height);
    out.push(head);
    out.extend(rows.into_iter().skip(offset).take(height - 1));
    out
}

/// Windows the section that `J`/`K` scroll, or cuts it with a `+N more` heading when another section scrolls.
fn list_rows(rows: Vec<Row>, height: usize, scroll: Option<&mut PanelScroll>, th: &Theme) -> Vec<Row> {
    let total = rows.len().saturating_sub(1);
    let cut = format!("+{} more  ", rows.len().saturating_sub(height));
    let Some(scroll) = scroll else {
        return window_rows(rows, height, 0, Some(&cut), th);
    };
    scroll.clamp(total, height.saturating_sub(1));
    let note = if height == 1 {
        format!("+{total} more  ")
    } else {
        let indicator = crate::ui::kit::scroll_indicator(scroll.offset, height - 1, total).unwrap_or_default();
        format!("{indicator} J/K scroll  ")
    };
    window_rows(rows, height, scroll.offset, Some(&note), th)
}

/// Paints the Home head into the first two rows of `area`: the live tab strip on row 0 and the rule under it with the
/// active tab lit on row 1. A one-row `area` gets the strip alone.
pub(crate) fn paint_docked_head(frame: &mut Frame, area: Rect, active: usize) {
    crate::ui::strip::render(frame, Rect { height: 1, ..area }, active);
    with_docked_theme(|th| paint_screen_rule(frame.buffer_mut(), th, area, active));
}

/// Paints the docked Home body into `area`, the rows under the head: the top half from `feed` and the AGENTS line,
/// through this module's row code. `None` is no feed yet: RUNNING says it is waiting and
/// the other sections draw empty. A body too short for the tree's minimum switches to the
/// condensed layout, which bounds every section and scrolls QUEUE through `scroll`. Returns the
/// tree area under the AGENTS line, which the caller fills with the Agents tree (that tree is the Agents tab's own,
/// so the caller draws it), and the scrolled section's extent. `tree_floor` is the fewest rows the bottom half keeps
/// (`TREE_MIN`, or `CHAT_MIN` while a chat is open); the split setting does not move the
/// top rows. In a short body the chat's higher floor can.
pub(crate) fn paint_docked_body(
    frame: &mut Frame,
    area: Rect,
    feed: Option<&HomeFeed>,
    share: usize,
    tree_floor: usize,
    scroll: &mut PanelScroll,
) -> DockedHome {
    with_docked_theme(|th| {
        let w = usize::from(area.width);
        let body = usize::from(area.height);
        let empty = HomeData::default();
        let home = feed.map_or(&empty, |feed| &feed.data);
        let rate = feed.and_then(|feed| rate_row(th, feed, w));
        let running = match feed {
            Some(_) => running_head(th, w, None, home.jobs.len()),
            None => vec![section(th, "RUNNING", "waiting for the daemon feed")],
        };
        let share_h = (body * share / 100).max(1);
        // The roomy layout lists every waiting build; where that costs the tree its share, the Home condenses.
        let below = home_below(th, home, w, usize::MAX);
        // The tree yields rows until ACCOUNTS, QUEUE, DEVICES, WAITING and the RUNNING heading with one lane fit.
        let list_min = below.len() + running.len() + 3;
        // The floor holds one row of the tree's counts. The rows they take beyond it come on top, so they hide no lane.
        let counts_more = crate::ui::tabs::agents::classic_header_rows(w).saturating_sub(1);
        // An open chat keeps its floor whatever share `s` asks, so the message box keeps its rows; a list floor stays within
        // its share.
        let tree_min = if tree_floor > TREE_MIN { tree_floor } else { share_h.min(tree_floor) } + counts_more;
        // While builds run or wait, the tree also keeps its whole split share: a short body condenses instead.
        let builds = home.builds.iter().flatten().next().is_some();
        let tree_keeps = if builds { share_h.max(tree_min) } else { tree_min };
        if body.saturating_sub(list_min) >= tree_keeps {
            // A list can give up rows, and the top rows are cut from the end.
            // The tree gives the rate row its line too, while it keeps what it keeps.
            let rate_line = rate.is_some() && body.saturating_sub(list_min + 1) >= tree_keeps;
            let top_min = list_min + usize::from(rate_line);
            let top_h = body - share_h.max(tree_min).min(body.saturating_sub(top_min));
            let rate = rate.filter(|_| top_h > list_min);
            let mut top = match feed {
                Some(_) => {
                    let room = top_h.saturating_sub(below.len() + running.len() + 1 + usize::from(rate.is_some()));
                    running_rows(th, home, 0, w, room.max(1), running)
                }
                None => running,
            };
            top.extend(rate);
            top.extend(below);
            // The tree starts after the rendered rows and their spacers.
            let tree_start = top.len().min(top_h);
            let tree_h = body - tree_start;
            let buf = frame.buffer_mut();
            for (line, row) in top.iter().take(top_h).enumerate() {
                paint(buf, th, area, area.y + line as u16, row);
            }
            let tree = if tree_h == 0 {
                Rect { height: 0, ..area }
            } else {
                let tree_y = area.y + tree_start as u16;
                paint(buf, th, area, tree_y, &section_rule(th, "AGENTS", &format!("s split {share}%"), Slot::Title, Slot::Focus));
                Rect { y: tree_y + 1, height: tree_h as u16 - 1, ..area }
            };
            return DockedHome { tree, condensed: false, list: Rect::default(), list_total: 0 };
        }

        let side_by_side = w >= 110;
        let left_w = if side_by_side { beside_left(home, w) } else { w };
        let right_w = if side_by_side { w - left_w - 2 } else { w };
        let queue_all = queue_section(th, home, left_w, true, BUILD_NAME_W);
        let device_all = device_rows(th, &home.devices, right_w);
        let mut accounts_all = vec![section(th, "ACCOUNTS", "window use · ↻ time to reset")];
        accounts_all.extend(accounts_rows(th, &home.accounts, w, false));
        let active_lanes = home.lanes.iter().filter(|lane| lane.state.active()).count() + home.jobs.len();
        // The heading a band too short for a lane draws in place of `running`; its note can push it onto one row more.
        let noted = match feed {
            Some(_) if active_lanes > 0 => running_head(th, w, Some(&format!("+{active_lanes} more  ")), home.jobs.len()),
            _ => running.clone(),
        };
        let running_wanted = match feed {
            Some(_) => running.len() + 2 + active_lanes + usize::from(rate.is_some()),
            None => running.len(),
        };
        let running_band = (running_wanted, (running.len() + 3).min(running_wanted), noted.len());
        let accounts_wanted = accounts_all.len();
        let queue_wanted = queue_all.len();
        let device_wanted = device_all.len();
        let waiting_wanted = waiting_rows(th, home, w, usize::MAX).len();
        let bands: Vec<(usize, usize, usize)> = if side_by_side {
            vec![
                (queue_wanted.max(device_wanted), 4usize.min(queue_wanted).max(3usize.min(device_wanted)), 1),
                running_band,
                (accounts_wanted, 3usize.min(accounts_wanted), 1),
                (waiting_wanted, 3usize.min(waiting_wanted), 1),
            ]
        } else {
            vec![
                (queue_wanted, 4usize.min(queue_wanted), 1),
                running_band,
                (accounts_wanted, 3usize.min(accounts_wanted), 1),
                (device_wanted, 3usize.min(device_wanted), 1),
                (waiting_wanted, 3usize.min(waiting_wanted), 1),
            ]
        };
        // WAITING, the last band, takes the rows left over the minimums before the others grow.
        let (heights, tree_h) = condensed_heights(body, share_h, &bands, tree_floor, builds, bands.len() - 1);
        let (queue_h, running_h, accounts_h, device_h, waiting_h) = if side_by_side {
            (heights[0], heights[1], heights[2], device_wanted.min(heights[0]), heights[3])
        } else {
            (heights[0], heights[1], heights[2], heights[3], heights[4])
        };
        let running_view: Vec<Row> = match feed {
            Some(_) => {
                // The rate row needs the heading, the column header, one lane and the notice above it.
                let rate = rate.filter(|_| running_h >= running.len() + 4);
                let room = running_h.saturating_sub(running.len() + 1 + usize::from(rate.is_some()));
                let head = if running_h < running.len() + 2 { noted } else { running };
                let rows = running_rows(th, home, 0, w, room, head);
                rows.into_iter().chain(rate).take(running_h).collect()
            }
            None => running.into_iter().take(running_h).collect(),
        };
        let accounts_view = window_rows(
            accounts_all,
            accounts_h,
            0,
            Some(&format!("+{} more  ", accounts_wanted.saturating_sub(accounts_h))),
            th,
        );
        let queue_scrolls = queue_h > 0 && queue_wanted > queue_h;
        let list_total = queue_wanted.saturating_sub(1);
        let queue_view = list_rows(queue_all, queue_h, queue_scrolls.then_some(&mut *scroll), th);
        let waiting_view = waiting_rows(th, home, w, waiting_h);
        let device_view = window_rows(
            device_all,
            device_h,
            0,
            Some(&format!("+{} more  ", device_wanted.saturating_sub(device_h))),
            th,
        );
        let buf = frame.buffer_mut();
        let mut y = area.y;
        for row in &running_view {
            paint(buf, th, area, y, row);
            y += 1;
        }
        for row in &accounts_view {
            paint(buf, th, area, y, row);
            y += 1;
        }
        let mut list = Rect::default();
        if queue_scrolls {
            let width = if side_by_side { (left_w as u16).min(area.width) } else { area.width };
            list = Rect { x: area.x, y, width, height: queue_h as u16 };
        }
        let top = if side_by_side {
            beside(queue_view, device_view, left_w)
        } else {
            queue_view.into_iter().chain(device_view).collect()
        };
        for row in top.iter().chain(&waiting_view) {
            paint(buf, th, area, y, row);
            y += 1;
        }
        let tree = if tree_h == 0 {
            Rect { height: 0, ..area }
        } else {
            paint(buf, th, area, y, &section_rule(th, "AGENTS", &format!("condensed · s split {share}%"), Slot::Title, Slot::Focus));
            Rect { y: y + 1, height: tree_h as u16 - 1, ..area }
        };
        DockedHome { tree, condensed: true, list, list_total }
    })
}

/// Repaints the AGENTS rule above `tree` once its rows are painted: `rows` is the first and last tree entry on
/// screen (1-based) and the entry count. The `condensed` prefix is kept only when the whole line still fits.
pub(crate) fn paint_agents_rule(buf: &mut Buffer, tree: Rect, share: usize, condensed: bool, rows: (usize, usize, usize)) {
    let (first, last, total) = rows;
    let mut place = if last - first + 1 < total {
        format!("rows {first}-{last} of {total} · j/k scroll · s split {share}%")
    } else {
        format!("{total} row{} · s split {share}%", if total == 1 { "" } else { "s" })
    };
    if condensed {
        let prefixed = format!("condensed · {place}");
        if "AGENTS  ".width() + prefixed.width() <= usize::from(tree.width) {
            place = prefixed;
        }
    }
    with_docked_theme(|th| paint(buf, th, tree, tree.y - 1, &section_rule(th, "AGENTS", &place, Slot::Title, Slot::Focus)));
}

/// The rule under the live strip, with the active tab's cells lit.
pub(crate) fn paint_screen_rule(buf: &mut Buffer, th: &Theme, area: Rect, active: usize) {
    if area.height <= 1 {
        return;
    }
    let w = usize::from(area.width);
    let mut start = 0;
    let mut len = 0;
    let mut found = false;
    for x in 0..w {
        match crate::ui::strip::tab_at(active, w, x) {
            Some(index) if index == active => {
                if !found {
                    start = x;
                    found = true;
                }
                len += 1;
            }
            _ if found => break,
            _ => {}
        }
    }
    let start = if found { start } else { 0 };
    let rule = Row::new()
        .s("─".repeat(start.min(w)), th.fg(Slot::Border))
        .s("━".repeat(len), th.fg(Slot::Focus))
        .rule(th.fg(Slot::Border));
    paint(buf, th, area, area.y + 1, &rule);
}
