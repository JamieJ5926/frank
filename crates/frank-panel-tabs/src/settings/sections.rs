//! The Settings tab's key list: the keys a filter leaves, grouped by category in the order each
//! category first appears in the listing. A row keeps the registry's own order inside its category,
//! so the list reads the same as `frank config show`. Under a filter, the keys only a description
//! matches come below every key matched by its id, grouped the same way.

use frank_tui::fuzzy_filter;
use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::{SettingSource, SettingView};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{View, table_header};

/// The filter word that keeps only the keys whose value is not the default.
const CHANGED: &str = "changed";

/// `query` without its `changed` words, or `None` when it has none.
pub fn without_changed(query: &str) -> Option<String> {
    let words: Vec<&str> = query.split_whitespace().collect();
    let rest: Vec<&str> = words
        .iter()
        .copied()
        .filter(|word| !word.eq_ignore_ascii_case(CHANGED))
        .collect();
    (rest.len() < words.len()).then(|| rest.join(" "))
}

/// Whether a layer set `view` to a value other than its default. The registry writes a list default
/// as TOML (`["a", "b"]`) and a list value as `a,b`, so the two compare without that punctuation.
fn changed(view: &SettingView) -> bool {
    fn bare(text: &str) -> impl Iterator<Item = char> {
        text.chars()
            .filter(|c| !matches!(c, '[' | ']' | '{' | '}' | '"' | ' '))
    }
    !matches!(view.source, SettingSource::Builtin | SettingSource::App)
        && !bare(&view.value).eq(bare(&view.default))
}

impl View {
    /// How many keys the filter left at the last paint of the Settings rows.
    pub(crate) fn matched(&self) -> usize {
        self.count.get()
    }
}

/// The keys a filter leaves, each list in registry order.
pub struct Matches<'a> {
    /// The keys whose id matches.
    by_id: Vec<&'a SettingView>,
    /// The keys whose id does not match and whose description does.
    by_doc: Vec<&'a SettingView>,
}

/// The keys `query` leaves: those whose id matches it, and those whose description holds every word
/// of it, in any case. An id matches when it contains the query, in any case; when no id in
/// `settings` contains it, the ids that match it fuzzily do, so an abbreviation finds its key. An
/// empty query keeps every key, and the word `changed` keeps the changed ones among those the other
/// words match.
pub fn filtered<'a>(settings: &'a [SettingView], query: &str) -> Matches<'a> {
    let rest = without_changed(query);
    let keys: Vec<&SettingView> = settings
        .iter()
        .filter(|view| rest.is_none() || changed(view))
        .collect();
    let query = rest.as_deref().unwrap_or(query).trim().to_lowercase();
    let contains = |view: &SettingView| view.id.to_lowercase().contains(&query);
    let (by_id, others): (Vec<&SettingView>, Vec<&SettingView>) = if settings.iter().any(contains) {
        keys.into_iter().partition(|key| contains(key))
    } else {
        let kept = fuzzy_filter(&keys, &query, |view| view.id.as_str());
        keys.into_iter()
            .partition(|key| kept.iter().any(|hit| std::ptr::eq(*hit, *key)))
    };
    let by_doc = others
        .into_iter()
        .filter(|key| {
            key.doc.as_ref().is_some_and(|doc| {
                let doc = doc.to_lowercase();
                query.split_whitespace().all(|word| doc.contains(word))
            })
        })
        .collect();
    Matches { by_id, by_doc }
}

/// One category's keys, in registry order.
pub struct Section<'a> {
    pub category: &'a str,
    pub keys: Vec<&'a SettingView>,
}

/// The keys grouped by category, in the order each category first appears.
pub fn sections<'a>(keys: &[&'a SettingView]) -> Vec<Section<'a>> {
    let mut sections: Vec<Section<'a>> = Vec::new();
    for key in keys {
        match sections
            .iter_mut()
            .find(|section| section.category == key.category)
        {
            Some(section) => section.keys.push(key),
            None => sections.push(Section {
                category: key.category.as_str(),
                keys: vec![key],
            }),
        }
    }
    sections
}

/// The keys in the order the list draws them: the id matches, then the description matches, each
/// category by category, registry order inside a category. The cursor and the detail block both
/// index this one order.
pub fn grouped<'a>(matches: &Matches<'a>) -> Vec<&'a SettingView> {
    [&matches.by_id, &matches.by_doc]
        .into_iter()
        .flat_map(|keys| sections(keys))
        .flat_map(|section| section.keys)
        .collect()
}

/// The grouped list as painted rows: a category header, then its keys. `keys` is in [`grouped`] order,
/// so a category with both id and description matches can have a header in each part.
/// The key at position `selected` carries the cursor glyph and draws its value in the selected-tab
/// colour. `edit` is the open edit's rows, drawn under that key.
pub fn lines(
    look: &PanelLook,
    selected: usize,
    keys: &[&SettingView],
    mut edit: Option<Vec<Line<'static>>>,
) -> Vec<Line<'static>> {
    let source_cells = keys
        .iter()
        .map(|key| key.source.label().len())
        .max()
        .unwrap_or(0);
    let mut out = Vec::new();
    let mut position = 0;
    for section in keys.chunk_by(|a, b| a.category == b.category) {
        out.push(table_header(look, &section[0].category));
        for &key in section {
            let mut row = key_row(look, key, position == selected, source_cells);
            if position == selected
                && let Some(edit) = edit.take()
            {
                // The column follows the first row whose first span is the cursor glyph. An empty
                // span ahead of this row's glyph leaves that to the edit's marked row, when it
                // has one.
                let marked = edit.iter().any(|line| {
                    line.spans
                        .first()
                        .is_some_and(|span| span.content == look.theme.panel_hooks_cursor.as_str())
                });
                if marked {
                    row.spans.insert(0, Span::raw(""));
                }
                out.push(row);
                out.extend(edit);
            } else {
                out.push(row);
            }
            position += 1;
        }
    }
    out
}

/// One key's row: the cursor column, the id, a `*` when the value is not the default, the source
/// padded to the widest source, then the value and, for a toggle row, its write target last. The painter cuts a row at the end, so a narrow panel shortens the value and keeps the
/// source.
fn key_row(
    look: &PanelLook,
    key: &SettingView,
    selected: bool,
    source_cells: usize,
) -> Line<'static> {
    let value = if selected {
        look.theme.panel_tab_selected
    } else {
        look.theme.panel_value
    };
    let cursor = if selected {
        look.theme.panel_hooks_cursor.clone()
    } else {
        " ".repeat(look.theme.panel_hooks_cursor.chars().count())
    };
    Line::from(vec![
        Span::raw(cursor),
        Span::styled(
            key.id.clone(),
            Style::default().fg(Color::Indexed(look.theme.panel_label)),
        ),
        Span::styled(
            if changed(key) { "* " } else { "  " },
            Style::default().fg(Color::Indexed(look.theme.panel_title)),
        ),
        Span::styled(
            format!("{:<source_cells$}", key.source.label()),
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ),
        Span::raw("  "),
        Span::styled(
            super::shown(look, &key.value).to_owned(),
            Style::default().fg(Color::Indexed(value)),
        ),
        Span::styled(
            if key.write_to.is_empty() {
                String::new()
            } else {
                format!(" write:{}", key.write_to)
            },
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ),
    ])
}
