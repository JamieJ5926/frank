//! v2's theme as old Frank's sidebar palette, so one theme file colours the chat and the sidebar.
//! A role v2's theme has no colour for keeps old Frank's built-in value.

use frank_sidebar::theme::{self, Palette};
use frank_tui_chat::chat::Look;
use ratatui::style::Color;

use super::super::Ui;

pub(super) fn publish(ui: &Ui<'_>) {
    theme::set_current(palette(&ui.look));
}

/// The sidebar palette `look` gives. The chat publishes it before each paint, and the gallery
/// publishes it before it draws the column.
pub fn palette(look: &Look) -> Palette {
    let panel = &look.panel;
    Palette {
        text: Color::Indexed(panel.theme.panel_body),
        text_strong: Color::Indexed(panel.theme.panel_value),
        dim: Color::Indexed(panel.theme.panel_label),
        faint: Color::Indexed(panel.theme.panel_tab_dim),
        title: Color::Indexed(panel.theme.panel_title),
        info: Color::Indexed(look.theme.link_colour),
        highlight: Color::Indexed(panel.theme.panel_tab_selected),
        selected_bg: Color::Indexed(look.theme.selection_bg),
        selected_fg: Color::Indexed(look.theme.selection_fg),
        code_bg: Color::Indexed(look.theme.inline_code_bg),
        divider: Color::Indexed(panel.theme.panel_border),
        focus_accent: look.focus_mark.then_some(Color::Indexed(look.theme.focus_accent)),
        ok: Color::Indexed(look.theme.tool_ok),
        warn: Color::Indexed(look.theme.tool_pending),
        err: Color::Indexed(look.theme.tool_fail),
        role_frank: Color::Indexed(look.theme.role_frank),
        role_planner: Color::Indexed(look.theme.role_planner),
        role_explorer: Color::Indexed(look.theme.role_explorer),
        role_implementer: Color::Indexed(look.theme.role_implementer),
        role_reviewer: Color::Indexed(look.theme.role_reviewer),
        ..Palette::DEFAULT
    }
}
