//! Column layout for the Models roles edit table: widths from the area,
//! ellipsis clipping, and the row, fallback and detail line builders.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::ui::kit;

const MARK_W: usize = 2;
const ROLE_W: usize = 20;
/// The edit table's Role floor: Role 12 with Model 5 leaves the 37-cell thinking strip whole at
/// the 58-cell content width of the 60-column docked panel.
pub(super) const ROLE_MIN: usize = 12;
/// The seven thinking level names joined by a space: the strip the edit rows draw.
const THINK_W: usize = 37;
const THINK_MIN: usize = 6;
const FALLBACKS_W: usize = 9;
const FALLBACKS_MIN: usize = 2;
const GAP: usize = 1;
const SKILLS_MAX: usize = 16;
const PLAYBOOK_MAX: usize = 16;
/// Model never clips below the width of its header.
const MODEL_FLOOR: usize = 5;
const SELECTED_BG: Color = Color::Indexed(237);
const MARKER_W: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Col {
    Role,
    Model,
    Thinking,
    Skills,
    Playbook,
    Fallbacks,
}

impl Col {
    pub(super) const ALL: [Self; 6] = [
        Self::Role,
        Self::Model,
        Self::Thinking,
        Self::Skills,
        Self::Playbook,
        Self::Fallbacks,
    ];

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Role => "Role",
            Self::Model => "Model",
            Self::Thinking => "Thinking",
            Self::Skills => "Skills",
            Self::Playbook => "Playbook",
            Self::Fallbacks => "Fallbacks",
        }
    }
}

/// Takes up to `cap` cells off `deficit` and returns them.
fn take(deficit: &mut usize, cap: usize) -> usize {
    let taken = (*deficit).min(cap);
    *deficit -= taken;
    taken
}

/// Column widths for one area. Model is never hidden: it keeps `model_min`,
/// the longest display id (the caller caps it). When the four mandatory
/// columns do not fit, Role shrinks to its floor, Model to `MODEL_FLOOR`,
/// Fallbacks to its floor and then hides, and Thinking shrinks to `THINK_MIN`
/// last, so the 37-cell thinking strip stays whole at the 58-cell content
/// width of the 60-column docked panel. Skills and Playbook take only the room
/// left over, so they hide first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Columns {
    total: usize,
    role: usize,
    model: usize,
    thinking: usize,
    skills: usize,
    playbook: usize,
    fallbacks: usize,
}

impl Columns {
    pub(super) fn for_width(width: usize, extras: bool, model_min: usize) -> Self {
        let used = |visible: usize, role: usize, model: usize, thinking: usize, fallbacks: usize| {
            MARK_W + (visible - 1) * GAP + role + model + thinking + fallbacks
        };
        let mut role = ROLE_W;
        let mut model = model_min.max(MODEL_FLOOR);
        let mut thinking = THINK_W;
        let mut fallbacks = FALLBACKS_W;
        // Three gaps separate Role, Model, Thinking and Fallbacks while all four show.
        let mut visible = 4;
        let mut deficit = used(visible, role, model, thinking, fallbacks).saturating_sub(width);
        role -= take(&mut deficit, role - ROLE_MIN);
        model -= take(&mut deficit, model - MODEL_FLOOR);
        fallbacks -= take(&mut deficit, fallbacks - FALLBACKS_MIN);
        if deficit > 0 {
            // A hidden column costs no gap either.
            deficit = deficit.saturating_sub(fallbacks + GAP);
            fallbacks = 0;
            visible -= 1;
        }
        thinking -= take(&mut deficit, thinking - THINK_MIN);
        let (skills, playbook) = if extras {
            // Two more gaps when both extras show.
            let room = width
                .saturating_sub(used(visible, role, model, thinking, fallbacks))
                .saturating_sub(2 * GAP);
            let skills = SKILLS_MAX.min(room / 2);
            (skills, PLAYBOOK_MAX.min(room - skills))
        } else {
            (0, 0)
        };
        // A hidden column costs no gap, so Model takes whatever is left over.
        visible += usize::from(skills > 0) + usize::from(playbook > 0);
        let spacing = MARK_W + (visible - 1) * GAP;
        let cells = role + model + thinking + fallbacks + skills + playbook;
        Self {
            total: width,
            role,
            model: model + width.saturating_sub(spacing + cells),
            thinking,
            skills,
            playbook,
            fallbacks,
        }
    }

    fn width(self, col: Col) -> usize {
        match col {
            Col::Role => self.role,
            Col::Model => self.model,
            Col::Thinking => self.thinking,
            Col::Skills => self.skills,
            Col::Playbook => self.playbook,
            Col::Fallbacks => self.fallbacks,
        }
    }
}

pub(super) struct Cell {
    text: String,
    style: Style,
}

impl Cell {
    pub(super) fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

/// Model id as the roles tables show it: the `cli-proxy/` route prefix is
/// dropped. The stored value keeps the prefix.
/// Cut from the front, so the end of `text`, where typing lands, stays visible.
pub(super) fn clip_start(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    std::iter::once('…').chain(text.chars().skip(len - (width - 1))).collect()
}

pub(super) fn display_model(raw: &str) -> &str {
    raw.trim_start_matches("cli-proxy/")
}

pub(super) fn emphasis() -> Style {
    Style::default()
        .fg(crate::ui::theme::Palette::DEFAULT.highlight)
        .add_modifier(Modifier::BOLD)
}

pub(super) fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// Plain style for a populated cell, dim for an absent one.
pub(super) fn filled(present: bool) -> Style {
    if present {
        Style::default()
    } else {
        dim()
    }
}

/// One table row: a selection mark, then the six cells in `Col::ALL` order.
/// `highlight` marks the cell of the field being edited.
pub(super) fn table_line(
    columns: Columns,
    cells: [Cell; 6],
    selected: bool,
    highlight: Option<Col>,
) -> Line<'static> {
    let paint = |style: Style| {
        if selected {
            style.bg(SELECTED_BG)
        } else {
            style
        }
    };
    let mark = if selected { "> " } else { "  " };
    let mut spans = vec![Span::styled(mark, paint(Style::default()))];
    let mut first = true;
    for (col, cell) in Col::ALL.into_iter().zip(cells) {
        if columns.width(col) == 0 {
            continue;
        }
        if !first {
            spans.push(Span::styled(" ", paint(Style::default())));
        }
        first = false;
        let style = if highlight == Some(col) {
            cell.style.add_modifier(Modifier::REVERSED)
        } else {
            cell.style
        };
        spans.push(Span::styled(
            kit::clip(&cell.text, columns.width(col)),
            paint(style),
        ));
    }
    Line::from(spans)
}

/// A fallback line, indented so its text sits under the Model column. The
/// selected fallback keeps its ` <` marker inside the Model column, and drops
/// it when the width has no room for it.
pub(super) fn fallback_line(columns: Columns, fallback: &str, marked: bool) -> Line<'static> {
    let style = if marked { emphasis() } else { dim() };
    let indent = (MARK_W + columns.role + GAP).min(columns.total);
    let avail = columns.total - indent;
    let marker = if marked && avail >= MARKER_W {
        MARKER_W
    } else {
        0
    };
    let body = columns.model.min(avail).saturating_sub(marker);
    let mut spans = vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(kit::cut(&format!("→ {fallback}"), body), style),
    ];
    if marker > 0 {
        spans.push(Span::styled(" <", style));
    }
    Line::from(spans)
}

/// An open draft that has no cell of its own, as a detail line with `label` before it.
pub(super) fn draft_line(columns: Columns, label: &str, draft: &str) -> Line<'static> {
    let indent = (MARK_W + columns.role + GAP).min(columns.total);
    let room = (columns.total - indent).saturating_sub(label.chars().count());
    detail_line(columns, &format!("{label}{}", clip_start(draft, room)), true)
}

/// A detail line under the selected role, indented like a fallback line.
pub(super) fn detail_line(columns: Columns, text: &str, highlight: bool) -> Line<'static> {
    let style = if highlight { emphasis() } else { dim() };
    let indent = (MARK_W + columns.role + GAP).min(columns.total);
    let body = kit::cut(text, columns.total - indent);
    Line::from(vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(body, style),
    ])
}
