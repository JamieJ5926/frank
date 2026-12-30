//! The Extensions tab: the loaded extensions by harness, the skills on offer, and the Selected
//! Detail pane for the entry at the cursor.

mod runtime;
mod skills;

use std::borrow::Cow;

use frank_settings::panel::PanelTab;
use frank_panel_wire::{LoadedExtensionView, SkillView};
use ratatui::style::{Color, Style};
use ratatui::text::Line;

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

/// The Extensions tab's rows. The Selected Detail pane describes the first entry at or below
/// `source.top`, or the last entry when the cursor sits past them all.
fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        top,
        preview_bytes,
        ..
    } = *source;
    let Some(view) = document.extensions.as_ref() else {
        return empty_rows(look, &look.theme.panel_empty);
    };

    let mut rows = Vec::new();
    let mut entries = Vec::new();
    if view.loaded.is_empty() {
        rows.extend(empty_rows(look, &look.theme.panel_empty));
    }
    for (harness, group) in grouped(&view.loaded, |extension| extension.harness.as_str()) {
        rows.push(group_label(harness, look));
        for extension in group {
            entries.push((rows.len(), Entry::Extension(extension)));
            rows.push(panel_row(
                look,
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
            entries.push((rows.len(), Entry::Skill(skill)));
            rows.push(panel_row(look, &skill.name, &skill.description));
        }
    }

    let Some(&(_, entry)) = entries.iter().find(|(at, _)| *at >= top).or(entries.last()) else {
        return rows;
    };
    rows.push(Line::default());
    rows.push(heading(&look.theme.panel_hooks_selected, look));
    rows.extend(detail(look, entry, preview_bytes));
    rows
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

/// The Selected Detail rows for one entry. A skill shows its `SKILL.md` preview, capped at
/// `preview_bytes`. An extension carries no path, so it shows its harness and what it provides.
fn detail(look: &PanelLook, entry: Entry<'_>, preview_bytes: usize) -> Vec<Line<'static>> {
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let name = Style::default().fg(Color::Indexed(look.theme.panel_title));
    match entry {
        Entry::Extension(extension) => vec![
            Line::styled(extension.name.clone(), name),
            Line::styled(
                format!("{}  {}", extension.harness, extension.provides),
                body,
            ),
            panel_row(look, &look.theme.panel_label_state, &extension.state),
        ],
        Entry::Skill(skill) => {
            let mut lines = vec![
                Line::styled(skill.name.clone(), name),
                Line::styled(skill.path.clone(), body),
            ];
            let preview = skills::preview(&skill.path, preview_bytes);
            lines.extend(
                preview
                    .lines()
                    .map(|line| Line::styled(line.to_owned(), body)),
            );
            lines
        }
    }
}
