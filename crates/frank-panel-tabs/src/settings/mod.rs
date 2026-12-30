//! The Settings tab: every settings key grouped by its table, the selected key's value, source,
//! default, when a change applies and description. The filter and the inline Enter edit both live in [`View`], and the redesign's Config
//! page shares that filter across its sections. Lifted from old Frank's `ui/tabs/settings.rs`; its
//! old prefs and models.toml key list is replaced by the settings registry's listing, which is also
//! what `frank config show` prints. The filter word `changed` keeps the keys whose value is not the
//! default.

mod detail;
mod edit;
mod sections;
pub(crate) use sections::without_changed;

use std::borrow::Cow;
use std::cell::Cell;

use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::SettingView;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{TabDef, TabSource, Title, empty_rows, panel_row};
use edit::Editing;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(frank_settings::panel::PanelTab::Settings.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_settings.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        views,
        width,
        height,
        ..
    } = *source;
    let view = &views.settings;
    let Some(settings) = document.settings.as_deref() else {
        return empty_rows(look, &look.theme.panel_empty);
    };
    let matching = sections::grouped(&sections::filtered(settings, &view.filter));
    view.count.set(matching.len());
    let selected = view.selected.get().min(matching.len().saturating_sub(1));
    view.selected.set(selected);
    let editing = view.editing.as_ref().filter(|editing| {
        matching
            .get(selected)
            .is_some_and(|row| row.id == editing.id)
    });
    let mut out = vec![filter_row(look, view), Line::raw("")];
    out.extend(detail::lines(
        look,
        matching.get(selected).copied(),
        editing.and_then(|editing| editing.shown(look)),
        usize::from(width),
        height,
    ));
    out.push(Line::raw(""));
    let edit = editing.map(|editing| editing.lines(look, usize::from(width)));
    out.extend(sections::lines(look, selected, &matching, edit));
    out
}

/// The filter row: the text and caret while the filter has the keys, the text once it is closed, and
/// the themed hint while there is no text, so the read-only tab names the key that opens the filter.
fn filter_row(look: &PanelLook, view: &View) -> Line<'static> {
    if view.filtering {
        let text = format!("{}{}", view.filter, look.theme.panel_settings_filter_caret);
        return panel_row(look, &look.theme.panel_label_filter, &text);
    }
    if !view.filter.is_empty() {
        return panel_row(look, &look.theme.panel_label_filter, &view.filter);
    }
    let mut line = panel_row(look, &look.theme.panel_label_filter, "");
    line.spans.push(Span::styled(
        look.theme.panel_settings_filter_hint.clone(),
        Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
    ));
    line
}

/// A key's value as the tab prints it: the themed empty-value text for the empty string, so an
/// empty value never reads as a missing column.
fn shown<'a>(look: &'a PanelLook, value: &'a str) -> &'a str {
    if value.is_empty() {
        &look.theme.panel_settings_empty_value
    } else {
        value
    }
}

/// What Enter hands the chat to write: the key's id and the typed or chosen value.
#[derive(Debug, Clone)]
pub struct Commit {
    pub id: String,
    pub value: String,
}

/// What the tab remembers between repaints: the filter text (one value shared by every section of
/// the redesign's Config page), whether it takes the keys, the inline Enter edit while one is open,
/// the commit Enter has not handed over yet, which of the filtered keys the cursor marks, and how
/// many keys the filter left at the last paint, which bounds the cursor. The chat's Sidebar owns it
/// through `TabViews`.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub(crate) filter: String,
    filtering: bool,
    editing: Option<Editing>,
    commit: Option<Commit>,
    selected: Cell<usize>,
    count: Cell<usize>,
}

/// The Settings tab's keys while it is selected. `/` takes the keys for the filter; then a
/// printable character narrows it, backspace widens it, enter keeps the filter and gives the keys
/// back, and escape drops the filter and gives the keys back. While an inline Enter edit is open,
/// enter hands its value, if it has one, to the chat to write and leaves the edit open until
/// [`finish_edit`], escape drops the edit, and the edit takes the rest (`Editing::key`). With the filter closed, up
/// and down move the key the cursor marks and the detail block describes, and stop at the first and
/// last key the filter leaves. `false` leaves the key to the chat, so a message still types unless
/// the filter or an edit has the keys.
pub fn key(view: &mut View, name: &str) -> bool {
    if let Some(editing) = view.editing.as_mut() {
        match name {
            "enter" => {
                view.commit = editing.value().map(|value| Commit {
                    id: editing.id.clone(),
                    value: value.to_owned(),
                });
            }
            "escape" => view.editing = None,
            _ => return editing.key(name),
        }
        return true;
    }
    if view.filtering {
        match name {
            "enter" => view.filtering = false,
            "escape" => {
                view.filtering = false;
                view.filter.clear();
                view.selected.set(0);
            }
            "backspace" => {
                view.filter.pop();
                view.selected.set(0);
            }
            character if printable(character) => {
                view.filter.push_str(character);
                view.selected.set(0);
            }
            _ => return false,
        }
        return true;
    }
    match name {
        "/" => view.filtering = true,
        "down" => view
            .selected
            .set((view.selected.get() + 1).min(view.count.get().saturating_sub(1))),
        "up" => view.selected.set(view.selected.get().saturating_sub(1)),
        _ => return false,
    }
    true
}

/// PageUp and PageDown move the cursor by `page` keys, Home and End to the first and last key the
/// filter leaves. `name` is the chat's key name. `false` while the filter or an edit has the keys,
/// when the filter leaves no key, and for any other key.
pub fn page_key(view: &mut View, name: &str, page: usize) -> bool {
    if view.filtering || view.editing.is_some() || view.count.get() == 0 {
        return false;
    }
    let last = view.count.get() - 1;
    let selected = view.selected.get();
    view.selected.set(match name {
        "pageUp" => selected.saturating_sub(page),
        "pageDown" => selected.saturating_add(page).min(last),
        "home" => 0,
        "end" => last,
        _ => return false,
    });
    true
}

/// The key the cursor marks, in the order the tab draws: the same filtered-then-grouped list `rows`
/// reads, so the chat acts on the row the panel shows.
pub fn selected_row<'a>(view: &View, settings: &'a [SettingView]) -> Option<&'a SettingView> {
    let matching = sections::grouped(&sections::filtered(settings, &view.filter));
    let selected = view.selected.get().min(matching.len().saturating_sub(1));
    matching.get(selected).copied()
}

/// Puts rows read again in place of `rows`. The cursor stays on the key it marked, so an open edit
/// stays under its key when new values change which keys the filter leaves.
pub fn replace_rows(view: &View, rows: &mut Option<Vec<SettingView>>, fresh: Vec<SettingView>) {
    if let Some(marked) = rows.as_deref().and_then(|rows| selected_row(view, rows))
        && let Some(at) = sections::grouped(&sections::filtered(&fresh, &view.filter))
            .iter()
            .position(|row| row.id == marked.id)
    {
        view.selected.set(at);
    }
    *rows = Some(fresh);
}

/// Opens an inline edit on the selected key: false while the filter takes the keys, an edit is
/// already open, or the filter leaves no selected row. `members` names a key's fixed values; such a
/// key opens a list on its shown value. Any other key opens its shown value as text, or an empty
/// string when the value is `unset`.
pub fn begin_edit(
    view: &mut View,
    settings: &[SettingView],
    members: impl FnOnce(&str) -> Option<&'static [&'static str]>,
) -> bool {
    if view.filtering || view.editing.is_some() {
        return false;
    }
    let Some(row) = selected_row(view, settings) else {
        return false;
    };
    view.editing = Some(Editing::new(&row.id, &row.value, members(&row.id)));
    true
}

/// Whether the open edit is a list of values, which takes the cursor keys.
pub fn choosing(view: &View) -> bool {
    view.editing.as_ref().is_some_and(Editing::choosing)
}

/// Takes the commit an Enter left for the chat to write, if one is waiting. The edit stays open until
/// the chat answers with [`finish_edit`].
pub fn take_commit(view: &mut View) -> Option<Commit> {
    view.commit.take()
}

/// Ends the open edit when its value was written; a refused value stays in the edit, with the error
/// under it.
pub fn finish_edit(view: &mut View, written: Result<(), String>) {
    match written {
        Ok(()) => view.editing = None,
        Err(error) => {
            if let Some(editing) = view.editing.as_mut() {
                editing.refuse(error);
            }
        }
    }
}

fn printable(name: &str) -> bool {
    let mut characters = name.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => !character.is_control(),
        _ => false,
    }
}

/// A table's header row, in the panel's title colour.
fn table_header(look: &PanelLook, table: &str) -> Line<'static> {
    Line::styled(
        table.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )
}
