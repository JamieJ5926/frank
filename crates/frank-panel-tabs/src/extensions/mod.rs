//! The Extensions tab: the loaded extensions by harness, the skills on offer, and the detail of the
//! entry at the cursor, drawn under it.

mod runtime;
mod skills;

use std::borrow::Cow;

use frank_settings::panel::PanelTab;
use frank_panel_wire::{ExtensionsView, LoadedExtensionView, PanelState, SkillView};
use ratatui::style::{Color, Style};
use ratatui::text::Line;

use super::hooks::select::Cursor;
use super::{PanelLook, TabDef, TabSource, Title, empty_rows, panel_row};

pub use runtime::rows as TAB_ROWS;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Extensions.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_extensions.clone()
}

/// The Extensions tab's rows. The cursor entry's detail follows it, so the card that scrolls to the
/// entry shows the detail with it.
fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        views,
        preview_bytes,
        ..
    } = *source;
    let Some(view) = document.extensions.as_ref() else {
        return empty_rows(look, &look.theme.panel_empty);
    };
    let cursor = views.extensions.get(entry_count(view));
    let listed = list(look, view, cursor);
    let mut rows = listed.rows;
    if let Some(&(row, entry)) = listed.entries.get(cursor) {
        let under = row + 1;
        rows.splice(under..under, detail(look, entry, preview_bytes));
    }
    rows
}

/// Moves the Extensions cursor by `delta` through the entries and returns the body row it now sits on,
/// for the HUD to scroll to. `None` when the document lists no entry.
pub fn step_cursor(
    document: &PanelState,
    look: &PanelLook,
    cursor: &Cursor,
    delta: isize,
) -> Option<usize> {
    let view = document.extensions.as_ref()?;
    let at = cursor.step(delta, entry_count(view));
    list(look, view, at).entries.get(at).map(|&(row, _)| row)
}

/// The cursor's range: one entry per loaded extension and one per skill, each of which `list` draws a row for.
fn entry_count(view: &ExtensionsView) -> usize {
    view.loaded.len() + view.skills.len()
}

/// The list rows, and the body row each entry draws on, in draw order. One walk builds both, so the row
/// the HUD scrolls to is the row the cursor's glyph is painted on: the detail goes under that row, so it
/// never moves it.
struct List<'a> {
    rows: Vec<Line<'static>>,
    entries: Vec<(usize, Entry<'a>)>,
}

fn list<'a>(look: &PanelLook, view: &'a ExtensionsView, cursor: usize) -> List<'a> {
    let mut rows = Vec::new();
    let mut entries = Vec::new();
    if view.loaded.is_empty() {
        rows.extend(empty_rows(look, &look.theme.panel_empty));
    }
    for (harness, group) in grouped(&view.loaded, |extension| extension.harness.as_str()) {
        rows.push(group_label(harness, look));
        for extension in group {
            let at = entries.len();
            entries.push((rows.len(), Entry::Extension(extension)));
            rows.push(entry_row(
                look,
                at == cursor,
                &extension.name,
                &format!("{}  {}", extension.provides, extension.state),
            ));
        }
    }

    rows.push(heading(&look.theme.panel_extensions_skills, look));
    if view.skills.is_empty() {
        rows.extend(empty_rows(look, &look.theme.panel_empty));
    }
    for (source, group) in grouped(&view.skills, |skill| skill.source.as_str()) {
        rows.push(group_label(source, look));
        for skill in group {
            let at = entries.len();
            entries.push((rows.len(), Entry::Skill(skill)));
            rows.push(entry_row(
                look,
                at == cursor,
                &skill.name,
                &skill.description,
            ));
        }
    }
    List { rows, entries }
}

/// An entry's row: the cursor glyph in front of its name when the cursor is on it, else blanks as wide as
/// the glyph, so the names line up as the Hooks body lines them up.
fn entry_row(look: &PanelLook, selected: bool, name: &str, value: &str) -> Line<'static> {
    let name = if selected {
        format!("{}{name}", look.theme.panel_hooks_cursor)
    } else {
        format!(
            "{}{name}",
            " ".repeat(look.theme.panel_hooks_cursor.chars().count())
        )
    };
    panel_row(look, &name, value)
}

#[derive(Clone, Copy)]
enum Entry<'a> {
    Extension(&'a LoadedExtensionView),
    Skill(&'a SkillView),
}

fn heading(text: &str, look: &PanelLook) -> Line<'static> {
    Line::styled(
        text.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )
}

/// A group's name over its rows, in the label colour.
fn group_label(text: &str, look: &PanelLook) -> Line<'static> {
    Line::styled(
        text.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_label)),
    )
}

/// `items` grouped by `key`, in the order each key first appears.
fn grouped<T>(items: &[T], key: impl Fn(&T) -> &str) -> Vec<(&str, Vec<&T>)> {
    let mut groups: Vec<(&str, Vec<&T>)> = Vec::new();
    for item in items {
        match groups.iter().position(|(name, _)| *name == key(item)) {
            Some(at) => groups[at].1.push(item),
            None => groups.push((key(item), vec![item])),
        }
    }
    groups
}

/// The detail rows under the cursor's entry, set in past its name. A skill shows its path and its
/// `SKILL.md` preview, capped at `preview_bytes`. An extension carries no path, so it shows its harness
/// and what it provides.
fn detail(look: &PanelLook, entry: Entry<'_>, preview_bytes: usize) -> Vec<Line<'static>> {
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let indent = " ".repeat(look.theme.panel_hooks_cursor.chars().count() + 2);
    let line = |text: &str| Line::styled(format!("{indent}{text}"), body);
    match entry {
        Entry::Extension(extension) => vec![
            line(&format!("{}  {}", extension.harness, extension.provides)),
            line(&format!("{} {}", look.theme.panel_label_state, extension.state)),
        ],
        Entry::Skill(skill) => {
            let preview = skills::preview(&skill.path, preview_bytes);
            std::iter::once(skill.path.as_str())
                .chain(preview.lines())
                .map(line)
                .collect()
        }
    }
}
