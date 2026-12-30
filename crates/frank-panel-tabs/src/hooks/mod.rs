//! The Hooks tab: the hooks the connected extensions declare, grouped by the band they run in,
//! then the detail of the hook the tab describes.
//!
//! Source: old Frank `frank_chat/src/ui/tabs/hooks.rs` @ b134a9536 and its `hook_live.rs`, reshaped
//! so the rows come from the panel document's `hooks` section instead of a bus tally read in the
//! tab, and so every word is a theme key.

use super::*;
use frank_settings::panel::PanelTab;
use frank_types::hook::HookBand;
use frank_panel_wire::{HookInfo, PanelState};
use ratatui::style::Modifier;

mod live;
pub mod select;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Hooks.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_hooks.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        views,
        ..
    } = *source;
    let hooks = document.hooks.as_deref().unwrap_or_default();
    if hooks.is_empty() {
        return super::empty_rows(look, &look.theme.panel_empty_hooks);
    }
    let count = hooks.len();
    let selected = views.hooks.get(count);
    let view = live::view(hooks, selected);
    let mut rows = Vec::new();
    for group in &view.groups {
        rows.push(heading(look, &group_name(look, group.band)));
        for hook in &group.hooks {
            let name = format!("{} {}", hook.name, hook.event);
            let name = if view.is_selected(hook) {
                format!("{}{name}", look.theme.panel_hooks_cursor)
            } else {
                format!(
                    "{}{name}",
                    " ".repeat(look.theme.panel_hooks_cursor.chars().count())
                )
            };
            rows.push(super::panel_row(look, &name, &live::summary(look, hook)));
        }
    }
    if let Some(focus) = view.focus {
        rows.push(Line::default());
        rows.push(heading(look, &look.theme.panel_hooks_selected));
        rows.extend(detail(look, focus));
    }
    rows
}

/// The body row the cursor's hook draws on, so the panel can scroll it into view.
pub fn cursor_row(hooks: &[HookInfo], cursor: &select::Cursor) -> usize {
    let view = live::view(hooks, cursor.get(hooks.len()));
    view.focus.and_then(|focus| view.row_of(focus)).unwrap_or(0)
}

/// Moves the Hooks cursor by `delta` through `document`'s hooks and returns the body row it now
/// sits on, for the panel to scroll to. `None` when the document lists no hooks.
pub fn step_cursor(document: &PanelState, cursor: &select::Cursor, delta: isize) -> Option<usize> {
    let hooks = document.hooks.as_deref()?;
    cursor.step(delta, hooks.len());
    Some(cursor_row(hooks, cursor))
}

/// The selected hook: its name, the event it answers, the bus and the program or url it runs from,
/// and its last refusal with the reason.
fn detail(look: &PanelLook, hook: &HookInfo) -> Vec<Line<'static>> {
    vec![
        Line::styled(
            hook.name.clone(),
            Style::default()
                .fg(Color::Indexed(look.theme.panel_value))
                .add_modifier(Modifier::BOLD),
        ),
        super::panel_row(look, &look.theme.panel_label_event, &hook.event.to_string()),
        super::panel_row(
            look,
            &look.theme.panel_label_bus,
            &look.theme.panel_hooks_bus,
        ),
        super::panel_row(
            look,
            if hook.http {
                &look.theme.panel_label_url
            } else {
                &look.theme.panel_label_file
            },
            &hook.file,
        ),
        super::panel_row(
            look,
            &look.theme.panel_label_last_refused,
            &live::last_refused(look, hook),
        ),
    ]
}

fn group_name(look: &PanelLook, band: HookBand) -> String {
    match band {
        HookBand::Pre => look.theme.panel_hooks_pre.clone(),
        HookBand::Post => look.theme.panel_hooks_post.clone(),
        HookBand::Other => look.theme.panel_hooks_other.clone(),
    }
}

/// One group heading, in the tab-title colour so the bands separate at a glance.
fn heading(look: &PanelLook, text: &str) -> Line<'static> {
    Line::styled(
        text.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )
}
