//! `/studio`: the `frank studio` rows as a chat overlay. The left list picks a row and the right
//! half draws the component that row changes, with the colour being typed already on it. Enter
//! saves through the write `frank studio` makes; Esc closes and the stored look is never touched,
//! so the preview is gone with the overlay. The painters are the chat's own, the ones the gallery
//! draws with.

use std::cell::Cell;

use frank_runtime::runtime::setup::Setup;
use frank_settings::fx::{BUILTIN_PRESETS, FxSettings, FxSlotSettings, PART_NAMES};
use frank_settings::{Group, Settings};
use frank_theme::chat_theme;
use frank_tui::fx::FxSurface;
use frank_tui::wordmark::{Header, Palette};
use frank_tui_chat::chat::Look;
use frank_tui_chat::chat::footer::{FooterData, draw_footer};
use frank_tui_chat::chat::input_box::draw_input_box;
use frank_tui_chat::chat::model::{CardBody, ToolCard, ToolStatus};
use frank_tui_chat::chat::tool_card::card_rows;
use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::studio::{self, Edit, ROWS};

/// The row the `b` key jumps to: the footer activity build segment.
const BUILD_ROW: &str = "footer-activity-build";

const STATUS: &str = "j/k move  b footer activity build  0-9 colour  Enter saves  [/] preset  p part  l loop  Esc closes";

/// What a key does to the overlay.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Close,
    Save,
}

/// One fx row's saved slot, and whether it differs from the built-in slot.
#[derive(Debug, Clone)]
struct Saved {
    slot: FxSlotSettings,
    marked: bool,
}

impl Saved {
    fn new(slot: FxSlotSettings, surface: FxSurface) -> Self {
        let marked = slot != builtin_slot(surface);
        Self { slot, marked }
    }
}

/// The shipped slot for `surface`, read from the fx group's built-in defaults. `FxSlotSettings`
/// has no `Default`; the built-in layer is the table the settings file falls back to.
fn builtin_slot(surface: FxSurface) -> FxSlotSettings {
    let defaults: FxSettings =
        toml::from_str(<FxSettings as Group>::DEFAULTS).expect("the built-in fx defaults parse");
    defaults.entries()[surface.index()].1.clone()
}

/// The open `/studio` overlay.
#[derive(Debug, Clone)]
pub struct View {
    selected: usize,
    /// Digits typed for the selected colour row, applied on Enter.
    digits: String,
    preset: String,
    part_at: usize,
    r#loop: bool,
    status: String,
    /// Per `ROWS` index: the saved slot of an fx row, `None` for a colour row.
    saved: Vec<Option<Saved>>,
}

impl View {
    /// Opens the overlay on the first row. The saved slots are read once here; a save updates its
    /// own row, so the marks follow the file without a reload.
    pub fn open(settings: &Settings) -> Self {
        let saved = ROWS
            .iter()
            .map(|row| match row.edit {
                Edit::Fx { surface } => {
                    Some(Saved::new(studio::current_slot(settings, surface), surface))
                }
                Edit::Colour { .. } => None,
            })
            .collect();
        let mut view = Self {
            selected: 0,
            digits: String::new(),
            preset: String::new(),
            part_at: 0,
            r#loop: false,
            status: STATUS.to_owned(),
            saved,
        };
        view.load_fx();
        view
    }

    /// Takes the selected fx row's saved preset, part and loop into the draft. A colour row keeps
    /// the draft as it is, as `frank studio` does.
    fn load_fx(&mut self) {
        let Some(Some(saved)) = self.saved.get(self.selected) else {
            return;
        };
        self.preset = saved.slot.preset.clone();
        self.part_at = PART_NAMES
            .iter()
            .position(|name| *name == saved.slot.part)
            .unwrap_or(0);
        self.r#loop = saved.slot.r#loop;
    }

    fn move_to(&mut self, index: usize) {
        self.selected = index;
        self.digits.clear();
        self.load_fx();
    }

    /// One key press, with the same keys `frank studio` takes.
    pub fn key(&mut self, code: KeyCode) -> Outcome {
        let row = &ROWS[self.selected];
        match code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Enter => return Outcome::Save,
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_to((self.selected + 1) % ROWS.len());
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_to((self.selected + ROWS.len() - 1) % ROWS.len());
            }
            KeyCode::Char('b') => {
                let at = ROWS.iter().position(|row| row.id == BUILD_ROW).unwrap_or(0);
                self.move_to(at);
                self.status = "footer activity build".to_owned();
            }
            KeyCode::Char(ch) if ch.is_ascii_digit() => {
                if matches!(row.edit, Edit::Colour { .. }) && self.digits.len() < 3 {
                    self.digits.push(ch);
                }
            }
            KeyCode::Backspace => {
                self.digits.pop();
            }
            KeyCode::Char(step @ ('[' | ']')) => {
                if matches!(row.edit, Edit::Fx { .. }) {
                    let back = if step == '[' {
                        BUILTIN_PRESETS.len() - 1
                    } else {
                        1
                    };
                    let at = BUILTIN_PRESETS
                        .iter()
                        .position(|preset| preset.0 == self.preset)
                        .unwrap_or(BUILTIN_PRESETS.len() - 1);
                    self.preset = BUILTIN_PRESETS[(at + back) % BUILTIN_PRESETS.len()]
                        .0
                        .to_owned();
                }
            }
            KeyCode::Char('p') => {
                if matches!(row.edit, Edit::Fx { .. }) {
                    self.part_at = (self.part_at + 1) % PART_NAMES.len();
                }
            }
            KeyCode::Char('l') => {
                let Edit::Fx { surface } = row.edit else {
                    return Outcome::Stay;
                };
                if matches!(surface.id(), "toolRunning" | "compacting") {
                    self.r#loop = !self.r#loop;
                } else {
                    self.status = "loop is only valid on toolRunning and compacting".to_owned();
                }
            }
            _ => {}
        }
        Outcome::Stay
    }

    /// Writes the selected row through the same write `frank studio` makes. Loads its own
    /// `Setup`, the way the other chat commands do, and keeps the overlay open with the result.
    pub fn save(&mut self, trust_override: Option<bool>) {
        let setup = match Setup::load(trust_override) {
            Ok(setup) => setup,
            Err(error) => {
                self.status = format!("{error:#}");
                return;
            }
        };
        let result = studio::save_draft(
            &setup,
            setup.loaded.settings.theme_name(),
            self.selected,
            &self.digits,
            &self.preset,
            self.part_at,
            self.r#loop,
        );
        self.status = match result {
            Ok(line) => {
                if let Edit::Fx { surface } = ROWS[self.selected].edit {
                    let slot = FxSlotSettings {
                        preset: self.preset.clone(),
                        part: PART_NAMES[self.part_at].to_owned(),
                        r#loop: self.r#loop,
                        wordmark: self.saved[self.selected]
                            .as_ref()
                            .and_then(|saved| saved.slot.wordmark.clone()),
                    };
                    self.saved[self.selected] = Some(Saved::new(slot, surface));
                }
                line
            }
            Err(error) => format!("{error:#}"),
        };
        self.digits.clear();
    }

    /// Whether the row's value differs from the built-in look or the built-in fx slot.
    fn marked(&self, index: usize, look: &chat_theme::Look) -> bool {
        let row = &ROWS[index];
        match row.edit {
            Edit::Fx { .. } => self.saved[index].as_ref().is_some_and(|saved| saved.marked),
            Edit::Colour { .. } => studio::differs_from_builtin(studio::colour_of(look, row), row),
        }
    }

    fn list_lines(&self, look: &Look) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mut category = None;
        for (index, row) in ROWS.iter().enumerate() {
            if category != Some(row.category) {
                lines.push(Line::from(Span::styled(
                    row.category,
                    Style::default().add_modifier(Modifier::BOLD),
                )));
                category = Some(row.category);
            }
            let selected = index == self.selected;
            let marker = if selected { ">" } else { " " };
            let star = if self.marked(index, &look.theme) {
                "*"
            } else {
                " "
            };
            let extra = if selected && !self.digits.is_empty() {
                format!("  colour {}", self.digits)
            } else if selected {
                match row.edit {
                    Edit::Fx { .. } => format!(
                        "  {} / {} / loop={}",
                        self.preset, PART_NAMES[self.part_at], self.r#loop
                    ),
                    Edit::Colour { .. } => format!("  states: {}", row.states),
                }
            } else {
                String::new()
            };
            let style = if selected {
                Style::default().fg(Color::Indexed(look.theme.select_selected))
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                format!("{marker}{star} {}{extra}", row.label),
                style,
            )));
        }
        lines.push(Line::from(format!(
            "writes {}",
            ROWS[self.selected].write_note()
        )));
        lines.push(Line::from(self.status.clone()));
        lines
    }

    /// Draws the selected row's first component on `area`, with the patched look: the painters the
    /// gallery draws with, so the mockup is the component as the chat paints it.
    fn draw_mockup(&self, frame: &mut Frame<'_>, area: Rect, look: &Look, footer: &FooterData) {
        let row = &ROWS[self.selected];
        let Some(component) = row.components.first() else {
            return;
        };
        match *component {
            "input" => {
                draw_input_box(
                    frame,
                    area,
                    look,
                    footer,
                    &["studio preview".to_owned()],
                    &[],
                    None,
                    None,
                    &Cell::new(0),
                    "enter",
                    "enter",
                    "esc",
                    true,
                );
            }
            "footer" => {
                // The three states the footer's activity slot is asked to show: nothing running,
                // one kind, and all three. The patched look reaches every one.
                let mut y = area.y;
                let bottom = area.y.saturating_add(area.height);
                for (label, kinds) in [("0 kinds", 0), ("1 kind", 1), ("3 kinds", 3)] {
                    if y >= bottom {
                        break;
                    }
                    frame.render_widget(Paragraph::new(Line::from(label)), Rect { y, height: 1, ..area });
                    y = y.saturating_add(1);
                    if y >= bottom {
                        break;
                    }
                    let mut data = footer.clone();
                    data.activities = studio::sample_activities(studio::sample_kind(row), kinds);
                    data.activity_index = 0;
                    draw_footer(frame, Rect { y, height: 1, ..area }, &data, look);
                    y = y.saturating_add(1);
                }
            }
            "toolCard" => {
                let card = ToolCard {
                    id: "studio-preview".to_owned(),
                    name: "read".to_owned(),
                    args: "src/main.rs".to_owned(),
                    note: String::new(),
                    status: ToolStatus::Pending,
                    started: None,
                    body: CardBody::Text(String::new()),
                };
                let lines: Vec<Line<'static>> = card_rows(&card, look, false, area.width)
                    .into_iter()
                    .map(|row| row.line)
                    .collect();
                frame.render_widget(Paragraph::new(lines), area);
            }
            "panel" => {
                let lines = vec![
                    Line::from(Span::styled(
                        "panel",
                        Style::default().fg(Color::Indexed(look.theme.panel_border)),
                    )),
                    Line::from(Span::styled(
                        "tab",
                        Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
                    )),
                ];
                frame.render_widget(Paragraph::new(lines), area);
            }
            "wordmark" => {
                let [r, g, b] = look.theme.startup_wordmark;
                let lines = look.startup_lettering.lines(
                    area.width,
                    usize::from(area.height),
                    &Header {
                        first: "F R A N K   /   gallery",
                        second: "v0.0.0 (sample)   ·   ~/sample   ·   daemon running   ·   0 lanes running",
                    },
                    &Palette {
                        mark: Color::Rgb(r, g, b),
                        dim: Color::Indexed(look.theme.select_description),
                    },
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            _ => {}
        }
    }

    /// Paints the card over `area`: the row list on the left, the mockup on the right.
    pub fn paint(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        look: &Look,
        footer: &FooterData,
    ) {
        frame.render_widget(Clear, area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Indexed(look.theme.panel_border)))
            .title("studio");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        // The wordmark's mockup takes the columns its narrow cut needs, so half of an 80-column card
        // still shows the lettering the chat draws.
        let half = inner.width / 2;
        let mockup = if ROWS[self.selected].components.first() == Some(&"wordmark") {
            half.max(look.startup_lettering.narrow_width())
        } else {
            half
        };
        let halves =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(mockup)]).split(inner);
        frame.render_widget(Paragraph::new(self.list_lines(look)), halves[0]);
        // The colour being typed shows on the mockup before Enter writes it. A row with no colour
        // ignores the patch.
        let mut painted = look.clone();
        if let Ok(colour) = self.digits.parse::<u8>() {
            studio::patch_colour(&mut painted.theme, &ROWS[self.selected], colour);
        }
        self.draw_mockup(frame, halves[1], &painted, footer);
    }
}
