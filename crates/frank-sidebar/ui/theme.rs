//! The Frank TUI palette. The current one is copied on the draw path.

use std::sync::RwLock;

use ratatui::style::Color;

/// Three stops used to color a value gradient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gradient {
    pub start: Color,
    pub mid: Color,
    pub end: Color,
}

const HEAT: Gradient = Gradient {
    start: Color::Rgb(120, 200, 130),
    mid: Color::Rgb(215, 205, 100),
    end: Color::Rgb(225, 85, 80),
};
const COOL: Gradient = Gradient {
    start: Color::Rgb(110, 170, 230),
    mid: Color::Rgb(150, 130, 230),
    end: Color::Rgb(225, 85, 80),
};

/// All semantic colors used by the Frank TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub bg: Color,
    pub text: Color,
    pub text_strong: Color,
    pub dim: Color,
    pub faint: Color,
    pub title: Color,
    pub info: Color,
    pub highlight: Color,
    pub selected_bg: Color,
    pub selected_fg: Color,
    pub surface: Color,
    pub code_bg: Color,
    pub raised_bg: Color,
    pub divider: Color,
    /// The border of the pane that holds the keys: the docked column's divider and the popup card.
    /// `None` when `panel.focusMark` is off, so no pane is marked.
    pub focus_accent: Option<Color>,
    pub meter_bg: Color,
    pub misc: Color,
    pub box_cpu: Color,
    pub box_mem: Color,
    pub box_net: Color,
    pub box_proc: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
    pub cpu: Gradient,
    pub temp: Gradient,
    pub used: Gradient,
    pub free: Gradient,
    pub cached: Gradient,
    pub available: Gradient,
    pub download: Gradient,
    pub upload: Gradient,
    pub process: Gradient,
    /// The Agents tab's row colours, one per role, from the `role*` theme keys.
    pub role_frank: Color,
    pub role_planner: Color,
    pub role_explorer: Color,
    pub role_implementer: Color,
    pub role_reviewer: Color,
}

impl Palette {
    /// The built-in palette matching the existing hard-coded appearance.
    pub const DEFAULT: Palette = Palette {
        bg: Color::Reset,
        text: Color::Indexed(252),
        text_strong: Color::Indexed(255),
        dim: Color::Rgb(128, 128, 128),
        faint: Color::Indexed(240),
        title: Color::Rgb(95, 215, 255),
        info: Color::Rgb(95, 175, 255),
        highlight: Color::Indexed(215),
        selected_bg: Color::Indexed(237),
        selected_fg: Color::Indexed(255),
        surface: Color::Indexed(235),
        code_bg: Color::Indexed(236),
        raised_bg: Color::Rgb(48, 48, 56),
        divider: Color::Rgb(95, 95, 95),
        focus_accent: None,
        meter_bg: Color::Rgb(60, 60, 64),
        misc: Color::Rgb(175, 135, 255),
        box_cpu: Color::Rgb(95, 175, 255),
        box_mem: Color::Rgb(95, 215, 175),
        box_net: Color::Rgb(175, 135, 255),
        box_proc: Color::Rgb(255, 215, 0),
        ok: Color::Rgb(95, 215, 95),
        warn: Color::Rgb(255, 135, 0),
        err: Color::Rgb(255, 95, 95),
        cpu: HEAT,
        temp: HEAT,
        used: HEAT,
        free: COOL,
        cached: COOL,
        available: COOL,
        download: COOL,
        upload: COOL,
        process: HEAT,
        role_frank: Color::Indexed(208),
        role_planner: Color::Indexed(183),
        role_explorer: Color::Indexed(81),
        role_implementer: Color::Indexed(78),
        role_reviewer: Color::Indexed(203),
    };
}

impl Default for Palette {
    fn default() -> Self {
        Self::DEFAULT
    }
}

// Rail colors are painted as these keys, not as the look's own values: a look value equal to
// a built-in index would be remapped a second time. `remap_buffer` maps each key to its color
// once; `remap_rail` (ui/tabs/agents.rs) maps the rail keys to the look's rail colors.
// The keys are Rgb because the look's colors are always Indexed (`sidebar_feed::theme::palette`), so no
// look value can equal a key; an Indexed key such as 242 would collide with a look's progress-rail colour.
pub const PROGRESS_KEY_FILLED: Color = Color::Rgb(255, 0, 6);
pub const PROGRESS_KEY_EMPTY: Color = Color::Rgb(255, 0, 7);
// The chat divider's two colours are painted as these keys: `focus_accent` and `divider` are look values, so a
// look value equal to a built-in index would be remapped a second time too.
pub const DIVIDER_KEY_FOCUS: Color = Color::Rgb(255, 0, 8);
pub const DIVIDER_KEY_DIM: Color = Color::Rgb(255, 0, 9);

/// Replaces semantic palette colors and rail keys in a completed frame buffer, remapping both
/// built-in slots and the rail keys to the target look. When palette colors duplicate, the first
/// entry wins.
pub fn remap_buffer(buf: &mut ratatui::buffer::Buffer, from: &Palette, to: &Palette) {
    let source = [
        from.bg, from.text, from.text_strong, from.dim, from.faint, from.title, from.info,
        from.highlight, from.selected_bg, from.selected_fg, from.surface, from.code_bg,
        from.raised_bg, from.divider, from.meter_bg, from.misc, from.box_cpu, from.box_mem,
        from.box_net, from.box_proc, from.ok, from.warn, from.err,
        DIVIDER_KEY_FOCUS, DIVIDER_KEY_DIM,
    ];
    let target = [
        to.bg, to.text, to.text_strong, to.dim, to.faint, to.title, to.info,
        to.highlight, to.selected_bg, to.selected_fg, to.surface, to.code_bg,
        to.raised_bg, to.divider, to.meter_bg, to.misc, to.box_cpu, to.box_mem,
        to.box_net, to.box_proc, to.ok, to.warn, to.err,
        // `focus_accent` is None when panel.focusMark is off; the divider then paints no key, so Reset is never written.
        to.focus_accent.unwrap_or(Color::Reset), to.divider,
    ];
    for cell in buf.content.iter_mut() {
        if cell.fg != Color::Reset
            && let Some(index) = source.iter().position(|color| *color == cell.fg) {
                cell.fg = target[index];
            }
        if cell.bg == Color::Reset {
            if to.bg != Color::Reset {
                cell.bg = to.bg;
            }
        } else if let Some(index) = source.iter().position(|color| *color == cell.bg) {
            cell.bg = target[index];
        }
    }
}

static CURRENT: RwLock<Palette> = RwLock::new(Palette::DEFAULT);

/// Returns a copy of the current palette.
pub fn current() -> Palette {
    *CURRENT.read().unwrap_or_else(|error| error.into_inner())
}

/// Replaces the current palette.
pub fn set_current(palette: Palette) {
    *CURRENT.write().unwrap_or_else(|error| error.into_inner()) = palette;
}

