//! The side panel's tab registry.
//!
//! One [`TabDef`] per tab, each with its strip title and its row builder. The built-in tabs come
//! first, in `PanelTab` order, with Home ahead under redesign, then one tab per tab a loaded
//! extension published. Every tab reads the panel server's [`PanelState`] document. A new built-in
//! tab adds its `TAB` to [`TABS`] at its [`PanelTab`] index, which the assertion below keeps true.

use std::borrow::Cow;
use std::path::Path;

use frank_settings::panel::{PanelDesign, PanelTab};
use frank_fmt::token_format::{TokenFormat, format_tokens};
use frank_theme::chat_theme::Look;
use frank_tui_chat::chat::look::FooterLook;
use frank_tui_chat::chat::model::RuleCardRow;
use frank_tui_chat::chat::{PanelLook, RowPiece};
use frank_panel_wire::{ExtensionTabView, PanelState, RuleView, TodoItemStatus};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

pub mod agents;
pub mod devices;
pub mod extensions;
mod home_tab;
pub mod hooks;
pub mod inbox;
pub mod lanes;
pub mod models;
pub mod portal;
pub mod portal_theme;
pub mod providers;
pub mod queue;
pub mod rules;
pub mod sessions;
pub mod settings;
pub mod theme;
mod redesign;
use redesign::REDESIGN_TABS;
mod tone;
pub mod todos;
pub mod usage;
pub mod web;
pub use lanes::LaneView;
/// The project name and colour rule the daemon feed resolves, shared by every surface.
pub use frank_panel_wire::project;

#[derive(Debug, Clone)]
pub struct TabDef {
    /// The tab's registry id: a built-in `PanelTab::id()`, or `ext.<extension>.<tab>`.
    pub id: Cow<'static, str>,
    pub title: Title,
    pub rows: fn(&TabSource<'_>) -> Vec<Line<'static>>,
}

/// A tab's title: themed for a built-in tab, or the name the extension gave it.
#[derive(Debug, Clone)]
pub enum Title {
    Themed(fn(&PanelLook) -> String),
    Named(String),
}

impl TabDef {
    pub fn title(&self, look: &PanelLook) -> String {
        match &self.title {
            Title::Themed(title) => title(look),
            Title::Named(name) => name.clone(),
        }
    }
}

/// Everything a row builder reads: the panel document, the chat's text table, the theme's panel
/// look, `panel.todoPreviewRows`, `panel.agentRows`, the Lanes view and the tabs' kept view state.
#[derive(Copy, Clone)]
pub struct TabSource<'a> {
    pub document: &'a PanelState,
    pub texts: &'a Look,
    pub look: &'a PanelLook,
    /// The footer's cost rule, which the panel's charges read.
    pub footer: &'a FooterLook,
    /// The bands a token count prints in, the footer's and this panel's own.
    pub tokens: TokenFormat<'a>,
    /// This tab's registry id.
    pub tab: &'a str,
    /// The tab body's first visible row. The Inbox tab reads it to place its item rows.
    pub top: usize,
    /// `panel.detailPreviewBytes`.
    pub preview_bytes: usize,
    /// Rows a collapsed todo preview keeps. `0` draws every row.
    pub preview_rows: usize,
    /// The Rules card's rows, one per rule that fired; the Rules tab draws them.
    pub rules: &'a [RuleCardRow],
    pub lanes: LaneView,
    pub agent_rows: usize,
    pub views: &'a TabViews,
    /// The body's width in cells, the width the chat's own renderer lays rows out at.
    pub width: u16,
    /// The body's height in rows: what the window shows of the tab body. A tab sizes its own blocks
    /// by it, such as the Config tab's description.
    pub height: u16,
    /// The chat's text table and theme, which the chat's message cards draw with.
    pub chat: &'a frank_tui_chat::chat::Look,
    /// The theme file the loaded look came from, which the Theme tab lists on its path line.
    pub theme_path: Option<&'a Path>,
    /// The loaded theme's name, which the Theme tab's header shows. `None` with `--no-themes`.
    pub theme_name: Option<&'a str>,
    /// The configured rules for the Config page's Rules section.
    pub config_rules: &'a [RuleView],
}

/// The view state each tab keeps between paints, owned by the chat's Sidebar so it survives tab and
/// session switches.
#[derive(Debug, Clone, Default)]
pub struct TabViews {
    pub agents: agents::subscribe::AgentsView,
    pub settings: settings::View,
    pub hooks: hooks::select::Cursor,
    pub extensions: hooks::select::Cursor,
}

/// The built-in tabs, in `PanelTab` order. The extension tail appends after this at startup.
pub const TABS: &[TabDef] = &[
    todos::TAB,
    devices::TAB,
    lanes::TAB,
    sessions::TAB,
    queue::TAB,
    usage::TAB,
    models::TAB,
    settings::TAB,
    hooks::TAB,
    extensions::TAB,
    providers::TAB,
    agents::TAB,
    inbox::TAB,
    rules::TAB,
];

const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Whether a built-in tab's id is the borrowed id `expected`. Only a built-in tab has one.
const fn builtin_id(def: &TabDef, expected: &str) -> bool {
    match &def.id {
        Cow::Borrowed(id) => str_eq(id, expected),
        Cow::Owned(_) => false,
    }
}

const _: () = {
    assert!(TABS.len() == PanelTab::COUNT);
    let mut i = 0;
    while i < PanelTab::COUNT {
        assert!(builtin_id(&TABS[i], PanelTab::ALL[i].id()));
        i += 1;
    }
};

/// Every tab this run can show: the built-in head, then one tab per tab a loaded extension
/// published, in the order the extensions loaded. Built once at startup and rebuilt when the
/// loaded extensions change, so an unload drops the extension's tab on the next redraw.
#[derive(Debug, Clone)]
pub struct Registry {
    defs: Vec<TabDef>,
    column: Vec<ColumnTab>,
}

/// How the docked column and the popup draw one tab's body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnFace {
    /// The column's own renderer for the built-in tab with this id.
    Native,
    /// The lines this tab's `rows` function produces, painted by the column as they are.
    Rows,
}

/// One tab the docked column and the popup draw, in the order they draw them: the settings id the
/// column selects it by, the label it shows, the short label it shows when the full one does not
/// fit, and how its body is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnTab {
    pub id: Cow<'static, str>,
    pub label: Cow<'static, str>,
    pub short: Cow<'static, str>,
    pub face: ColumnFace,
}

/// The column's tabs in the order it has always drawn them: id and label.
const COLUMN: [(&str, &str); 17] = [
    ("agents", "Agents"),
    ("usage", "Usage"),
    ("devices", "Devices"),
    ("models", "Models"),
    ("extensions", "Extensions"),
    ("settings", "Settings"),
    ("proxy", "Proxy"),
    ("todos", "Todos"),
    ("hooks", "Hooks"),
    ("gates", "Gates"),
    ("units", "Units"),
    ("sessions", "Sessions"),
    ("providers", "Providers"),
    ("irc", "IRC"),
    ("queue", "Queue"),
    ("inbox", "Inbox"),
    ("rules", "Rules"),
];

/// The redesign column and tab order: the settings id the column selects a tab by, its full
/// label, its short label when the full one does not fit, and how its body is drawn.
pub const REDESIGN: [(&str, &str, &str, ColumnFace); 9] = [
    ("home", "Home", "Home", ColumnFace::Native),
    ("agents", "Agents", "Agents", ColumnFace::Native),
    ("inbox", "Work", "Work", ColumnFace::Native),
    ("usage", "Usage", "Usage", ColumnFace::Native),
    ("models", "Roles", "Roles", ColumnFace::Native),
    ("devices", "Devices", "Dev", ColumnFace::Native),
    ("sessions", "Sessions", "Sess", ColumnFace::Native),
    ("settings", "Config", "Conf", ColumnFace::Rows),
    ("theme", "Theme", "Theme", ColumnFace::Rows),
];

impl Registry {
    pub fn build(design: PanelDesign, tabs: &[ExtensionTabView]) -> Self {
        // Classic uses COLUMN as it has always drawn it. Under redesign the column follows
        // REDESIGN; Home comes from `home_tab::with_home`, so its entry is skipped.
        let column: Vec<ColumnTab> = match design {
            PanelDesign::Classic => COLUMN
                .iter()
                .map(|&(id, label)| ColumnTab {
                    id: Cow::Borrowed(id),
                    label: Cow::Borrowed(label),
                    short: Cow::Borrowed(label),
                    face: ColumnFace::Native,
                })
                .collect(),
            PanelDesign::Redesign => REDESIGN
                .iter()
                .skip(1)
                .map(|&(id, label, short, face)| ColumnTab {
                    id: Cow::Borrowed(id),
                    label: Cow::Borrowed(label),
                    short: Cow::Borrowed(short),
                    face,
                })
                .collect(),
        };
        let mut defs = TABS.to_vec();
        if matches!(design, PanelDesign::Redesign) {
            defs = REDESIGN_TABS.to_vec();
        }
        defs.extend(tabs.iter().map(|tab| TabDef {
            id: Cow::Owned(tab.id.clone()),
            title: Title::Named(tab.title.clone()),
            rows: extensions::TAB_ROWS,
        }));
        home_tab::with_home(design, defs, column)
    }

    /// The design this registry was built for: Home heads the built-in tabs only under redesign.
    pub fn design(&self) -> PanelDesign {
        if self.defs.iter().any(|def| builtin_id(def, "home")) {
            PanelDesign::Redesign
        } else {
            PanelDesign::Classic
        }
    }

    /// The tabs the docked column and the popup draw, in order.
    pub fn column(&self) -> &[ColumnTab] {
        &self.column
    }

    pub fn len(&self) -> usize {
        self.defs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    pub fn id(&self, index: usize) -> Option<&str> {
        self.defs.get(index).map(|def| def.id.as_ref())
    }

    pub fn position(&self, id: &str) -> Option<usize> {
        self.defs.iter().position(|def| def.id.as_ref() == id)
    }

    pub fn title(&self, index: usize, look: &PanelLook) -> Option<String> {
        self.defs.get(index).map(|def| def.title(look))
    }

    /// The title an extension tab was published with, `None` for a themed built-in title.
    pub fn named_title(&self, index: usize) -> Option<&str> {
        match &self.defs.get(index)?.title {
            Title::Named(name) => Some(name),
            Title::Themed(_) => None,
        }
    }

    /// The tab's rows for this frame; `None` past the end.
    pub fn rows(&self, index: usize, source: &TabSource<'_>) -> Option<Vec<Line<'static>>> {
        self.defs.get(index).map(|def| (def.rows)(source))
    }

    /// The ids, head first.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.defs.iter().map(|def| def.id.as_ref())
    }
}

pub use tone::{Tone, glyph_word, phase_word, phase_tone, status_glyph, status_tone, tone_colour};

/// A span of time as `2.9s` under ten seconds, else `m:ss`, or `h:mm:ss` from an hour.
pub fn duration(ms: u64) -> String {
    if ms < 10_000 {
        return format!("{:.1}s", ms as f64 / 1000.0);
    }
    let secs = ms / 1000;
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        hours => format!("{hours}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    }
}

/// The non-empty parts joined by single spaces.
pub fn joined<'a>(parts: impl IntoIterator<Item = Option<&'a str>>) -> String {
    parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// One row of a tab's table. A `state` word draws first in the value, in its tone's colour. A row
/// with a tone and no state word draws its label in the tone's colour.
#[derive(Debug, Clone)]
pub struct PanelRow {
    label: String,
    state: Option<String>,
    tone: Option<Tone>,
    bar: Vec<Span<'static>>,
    value: String,
}

impl PanelRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            state: None,
            tone: None,
            bar: Vec::new(),
            value: value.into(),
        }
    }

    pub fn state(mut self, word: impl Into<String>) -> Self {
        self.state = Some(word.into());
        self
    }

    pub fn tone(mut self, tone: Option<Tone>) -> Self {
        self.tone = tone;
        self
    }

    /// A meter bar drawn between the label and the value.
    pub fn bar(mut self, bar: Vec<Span<'static>>) -> Self {
        self.bar = bar;
        self
    }
}

fn build_row(look: &PanelLook, label_cells: usize, row: PanelRow) -> Line<'static> {
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let value_style = Style::default().fg(Color::Indexed(look.theme.panel_value));
    let tone_style = row
        .tone
        .map(|tone| Style::default().fg(Color::Indexed(tone_colour(look, tone))));
    let label_style = match (&row.state, tone_style) {
        (None, Some(style)) => style,
        _ => Style::default().fg(Color::Indexed(look.theme.panel_label)),
    };
    let mut label = row.label;
    let pad = label_cells.saturating_sub(label.chars().count());
    label.extend(std::iter::repeat_n(' ', pad));
    let mut label = Some(label);
    let mut bar = row.bar;
    let mut value = Some((row.state, row.value));
    let mut spans = Vec::new();
    for piece in &look.row_format {
        match piece {
            RowPiece::Text(text) => spans.push(Span::styled(text.clone(), body)),
            RowPiece::Label => {
                spans.extend(label.take().map(|text| Span::styled(text, label_style)));
            }
            RowPiece::Value => {
                let Some((state, text)) = value.take() else {
                    continue;
                };
                if !bar.is_empty() {
                    spans.append(&mut bar);
                    spans.push(Span::styled(" ", body));
                }
                match state {
                    Some(word) => {
                        spans.push(Span::styled(word, tone_style.unwrap_or(value_style)));
                        if !text.is_empty() {
                            spans.push(Span::styled(format!(" {text}"), value_style));
                        }
                    }
                    None => spans.push(Span::styled(text, value_style)),
                }
            }
        }
    }
    Line::from(spans)
}

/// A tab's table: every label padded to the longest one so the values read as a column, each row
/// built from the theme's `rowFormat`.
pub fn panel_rows(look: &PanelLook, rows: Vec<PanelRow>) -> Vec<Line<'static>> {
    let label_cells = rows
        .iter()
        .map(|row| row.label.chars().count())
        .max()
        .unwrap_or(0);
    rows.into_iter()
        .map(|row| build_row(look, label_cells, row))
        .collect()
}

/// One panel row with its label unpadded, for a list whose labels are the keys of its own rows.
pub fn panel_row(look: &PanelLook, label: &str, value: &str) -> Line<'static> {
    build_row(look, 0, PanelRow::new(label, value))
}

/// The one row a tab with nothing to show draws: `text`, in the dim colour.
pub fn empty_rows(look: &PanelLook, text: &str) -> Vec<Line<'static>> {
    vec![Line::styled(
        text.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
    )]
}

/// A count as the panel draws it: `999`, `1.2k`, `14k`, `1.4M`, `n/a` when the journal did not
/// record it. The footer's context text reads the same way.
pub fn count(value: Option<u64>, tokens: &TokenFormat<'_>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |value| format_tokens(value, tokens))
}

/// Nano-USD as dollars the way the footer draws a charge, with the footer look's decimals, or `n/a`
/// when the call could not be priced.
pub fn cost(nano_usd: Option<i64>, footer: &FooterLook) -> String {
    nano_usd.map_or_else(
        || "n/a".to_owned(),
        |nano| frank_tui_chat::chat::footer::usd_text(nano, footer),
    )
}

/// A block heading in the dim colour the HUD's phase headings use, capitalised when the theme's
/// `panelHeadingCapitalised` is set.
pub fn heading(look: &PanelLook, text: &str) -> Line<'static> {
    let mut chars = text.chars();
    let text = match chars.next() {
        Some(first) if look.theme.panel_heading_capitalised => {
            first.to_uppercase().chain(chars).collect()
        }
        _ => text.to_owned(),
    };
    Line::styled(
        text,
        Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
    )
}

/// An epoch millisecond timestamp as `HH:MM:SS` on the local clock, `-` when out of range.
pub fn local_clock(at_ms: u64) -> String {
    i64::try_from(at_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(
            || "-".to_owned(),
            |at| {
                at.with_timezone(&chrono::Local)
                    .format("%H:%M:%S")
                    .to_string()
            },
        )
}

/// A todo status's marker and its colour.
#[derive(Debug, Clone, Copy)]
pub struct TodoMark<'a> {
    pub marker: &'a str,
    pub colour: u8,
}

/// The markers and colours a todo row draws with, one per status, and the blocked suffix.
#[derive(Debug, Clone, Copy)]
pub struct TodoMarks<'a> {
    pub pending: TodoMark<'a>,
    pub in_progress: TodoMark<'a>,
    pub done: TodoMark<'a>,
    pub abandoned: TodoMark<'a>,
    pub blocked: TodoMark<'a>,
    pub blocked_suffix: &'a str,
}

impl<'a> TodoMarks<'a> {
    /// The panel's own markers (the HUD's), coloured from the panel look: done and abandoned dim,
    /// in progress in the title colour, blocked in the hot meter colour. The suffix is the chat
    /// theme's.
    pub fn panel(look: &'a PanelLook, texts: &'a Look) -> Self {
        let mark = |marker: &'a str, colour| TodoMark { marker, colour };
        Self {
            pending: mark(&look.theme.todo_pending_marker, look.theme.panel_body),
            in_progress: mark(&look.theme.todo_in_progress_marker, look.theme.panel_title),
            done: mark(&look.theme.todo_done_marker, look.theme.panel_tab_dim),
            abandoned: mark(&look.theme.todo_abandoned_marker, look.theme.panel_tab_dim),
            blocked: mark(&look.theme.todo_blocked_marker, look.theme.panel_meter_hot),
            blocked_suffix: &texts.todo_blocked_suffix,
        }
    }

    fn of(&self, status: TodoItemStatus) -> TodoMark<'a> {
        match status {
            TodoItemStatus::Pending => self.pending,
            TodoItemStatus::InProgress => self.in_progress,
            TodoItemStatus::Completed => self.done,
            TodoItemStatus::Abandoned => self.abandoned,
            TodoItemStatus::Blocked => self.blocked,
        }
    }
}

/// One todo task row: the status's marker, text and blocked suffix in the status's colour, the
/// text on one line.
pub fn todo_line(
    marks: &TodoMarks<'_>,
    status: TodoItemStatus,
    text: &str,
    blocker: Option<&str>,
) -> Line<'static> {
    let TodoMark { marker, colour } = marks.of(status);
    let style = Style::default().fg(Color::Indexed(colour));
    let mut spans = vec![
        Span::styled(format!("{marker} "), style),
        Span::styled(text.replace('\n', " "), style),
    ];
    if let (TodoItemStatus::Blocked, Some(reason)) = (status, blocker.filter(|r| !r.is_empty())) {
        spans.push(Span::styled(
            marks.blocked_suffix.replace("{reason}", reason),
            style,
        ));
    }
    Line::from(spans)
}
