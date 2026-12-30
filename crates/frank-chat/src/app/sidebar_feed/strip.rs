//! `panel.tabs` and the document's extension tabs into old Frank's strip and its selection. The
//! strip draws the tabs the settings name, in that order, titled and faced as the registry's column
//! says, and the column's own tab is what v2 selects while the column is the surface on screen.

use frank_panel::tabs::Registry;
use frank_settings::panel::PanelDesign;
use frank_sidebar::{ColumnFace, ColumnTab, ExtensionTab};
use frank_tui_chat::chat::model::{CardBody, Entry, ToolCard};

use super::super::Ui;
use super::super::panel::paints_rows;
use crate::state::Sidebar;

pub(super) fn publish(ui: &Ui<'_>) {
    apply_order(&ui.panel_tabs, &ui.panel_tab_groups, ui.state.sidebar.registry());
    frank_sidebar::set_extension_tabs(extension_tabs(ui));
    frank_sidebar::set_rules_rows(rules_rows(ui));
}

/// The Rules card's rows for the docked column: one string per rule that fired, formatted as the
/// chat's Rules tab draws it (`frank-panel-tabs` rules.rs). With no rule fired it is the theme's
/// empty line, as the chat's tab draws. `frank-chat` does not depend on `frank-panel-tabs`, so the
/// format is written here.
fn rules_rows(ui: &Ui<'_>) -> Vec<String> {
    let rows: Vec<String> = ui
        .state
        .drawn_entries()
        .iter()
        .flat_map(|entry| match entry {
            Entry::Tool(ToolCard {
                body: CardBody::Rules(rows),
                ..
            }) => rows.as_slice(),
            _ => &[],
        })
        .map(|row| {
            format!(
                "{} ×{} {}",
                row.rule,
                row.count,
                row.last_matched.replace('\n', " ")
            )
        })
        .collect();
    if rows.is_empty() {
        vec![ui.look.panel.theme.panel_empty.clone()]
    } else {
        rows
    }
}

thread_local! {
    /// What the installed catalog was built from, so a publish that changes none of it builds nothing.
    static PUBLISHED: std::cell::RefCell<Option<(Vec<String>, Vec<usize>, Vec<frank_panel::tabs::ColumnTab>)>> =
        const { std::cell::RefCell::new(None) };
}

/// The sidebar's tab for the registry's column tab `tab`.
fn column_tab(tab: &frank_panel::tabs::ColumnTab) -> ColumnTab {
    ColumnTab {
        id: match &tab.id {
            std::borrow::Cow::Borrowed(id) => *id,
            std::borrow::Cow::Owned(_) => unreachable!("the registry's column ids are the static COLUMN ids"),
        },
        label: tab.label.clone(),
        short: tab.short.clone(),
        face: match tab.face {
            frank_panel::tabs::ColumnFace::Native => ColumnFace::Native,
            frank_panel::tabs::ColumnFace::Rows => ColumnFace::Rows,
        },
    }
}

/// Puts the column's strip in the `panel.tabs` order and into the `panel.tabGroups` groups, drawn from
/// `registry`'s column. The ids the registry has no column tab for are dropped. The group sizes count the ids
/// of `panel.tabs`, so each kept id is counted in the group its position in `panel.tabs` falls in. The
/// column tabs `panel.tabs` leaves out go to the strip as the tabs `frank --tab` and `/panel` may pin.
pub fn apply_order(ids: &[String], groups: &[usize], registry: &Registry) {
    let column = registry.column();
    if matches!(registry.design(), PanelDesign::Redesign) {
        // Under redesign every registry column tab shows in registry order, in one group: no More slot
        // and nothing absent.
        let same = PUBLISHED.with(|slot| {
            slot.borrow().as_ref().is_some_and(|(published_ids, published_groups, published_column)| {
                published_groups.len() == 1
                    && published_groups[0] == column.len()
                    && published_ids.len() == column.len()
                    && published_ids
                        .iter()
                        .zip(column)
                        .all(|(id, tab)| id.as_str() == tab.id.as_ref())
                    && *published_column == column
            })
        });
        if same {
            return;
        }
        let shown: Vec<ColumnTab> = column.iter().map(column_tab).collect();
        let sizes = [shown.len()];
        PUBLISHED.with(|slot| {
            *slot.borrow_mut() = Some((
                column.iter().map(|tab| tab.id.to_string()).collect(),
                sizes.to_vec(),
                column.to_vec(),
            ));
        });
        frank_sidebar::set_column_tabs(shown, &sizes, Vec::new());
        return;
    }
    // Nothing to build when the settings, the groups and the registry's column are the ones already published:
    // the catalog is a function of exactly those three.
    let same = PUBLISHED.with(|slot| {
        slot.borrow().as_ref().is_some_and(|(published_ids, published_groups, published_column)| {
            published_ids == ids
                && published_groups == groups
                && *published_column == column
        })
    });
    if same {
        return;
    }
    PUBLISHED.with(|slot| {
        *slot.borrow_mut() = Some((
            ids.to_vec(),
            groups.to_vec(),
            column.to_vec(),
        ));
    });
    let mut shown: Vec<ColumnTab> = Vec::with_capacity(ids.len());
    let mut sizes: Vec<usize> = Vec::new();
    // Home shows first under redesign even when `panel.tabs` does not name it.
    if let Some(home) = column.iter().find(|tab| tab.id == "home")
        && !ids.iter().any(|id| id == home.id.as_ref())
    {
        shown.push(column_tab(home));
        if !groups.is_empty() {
            sizes.push(1);
        }
    }
    for (index, id) in ids.iter().enumerate() {
        let Some(tab) = column.iter().find(|tab| tab.id == id.as_str()) else { continue };
        let mut end = 0;
        let group = groups
            .iter()
            .position(|size| {
                end += size;
                index < end
            })
            .unwrap_or(groups.len().saturating_sub(1));
        if sizes.len() <= group {
            sizes.resize(group + 1, 0);
        }
        sizes[group] += 1;
        shown.push(column_tab(tab));
    }
    let absent = column
        .iter()
        .filter(|tab| !shown.iter().any(|shown| shown.id == tab.id.as_ref()))
        .map(column_tab)
        .collect();
    // An empty panel.tabGroups is the flat strip: no group sizes at all.
    let sizes = if groups.is_empty() { Vec::new() } else { sizes };
    frank_sidebar::set_column_tabs(shown, &sizes, absent);
}

/// Makes the selection one: the column owns it while the column paints (docked or popup), and
/// v2's own panel owns it while the HUD paints, so the document is built for the tab on screen.
pub(super) fn sync_selection(ui: &mut Ui<'_>) {
    if super::super::panel::paints_rows(ui.state.sidebar.mode) {
        // A restored tab is pushed into the column first (sidebar_feed publish), so the column is not read back yet.
        if ui.state.sidebar.restored_column() {
            return;
        }
        // The column's own tab is the selection once the user picks it. The selection is read from the
        // strip's built-in id, which an extension tab has none of, so an extension tab names no built-in id. A
        // read-back of the tab already selected is no pick, so it does not end a pending restore.
        if let Some(id) = frank_sidebar::active_builtin()
            && id != ui.state.sidebar.selected_id()
        {
            ui.state.sidebar.select_id(id);
        }
    } else {
        show_selected(&ui.state.sidebar);
    }
}

/// Shows the v2 selection in the column for a built-in tab, so the tab `/panel <tab>` named is the one the column paints before `sync_selection` reads the column back. An extension tab has no column tab, so nothing is pushed and the read-back keeps the column's tab.
pub(super) fn show_selected(sidebar: &Sidebar) {
    if selected_is_column_tab(sidebar) {
        frank_sidebar::show(sidebar.selected_id());
    }
}

fn selected_is_column_tab(sidebar: &Sidebar) -> bool {
    let id = sidebar.selected_id();
    sidebar.registry().column().iter().any(|tab| tab.id == id)
}

/// The column owns the selection while it paints, and it starts at the chat's start tab, not at the column's 0.
pub(crate) fn seed_column(sidebar: &Sidebar) {
    if paints_rows(sidebar.mode) {
        show_selected(sidebar);
    }
}

/// Selects the column tab `word` names, for `/panel`: its painted label ignoring ASCII case, else
/// its 1-based place in the painted strip. The labels are `panel.tabs` through the registry's column, in that
/// order, as `publish` orders them; extension titles are not among them. Shows the hit in the column and
/// returns whether a label matched.
pub(super) fn show_painted(ui: &mut Ui<'_>, word: &str) -> bool {
    publish(ui);
    let registry = ui.state.sidebar.registry();
    let column = registry.column();
    // Under redesign `apply_order` paints every column tab in registry order, so the places follow that order.
    let painted: Vec<&frank_panel::tabs::ColumnTab> = if matches!(registry.design(), PanelDesign::Redesign) {
        column.iter().collect()
    } else {
        ui.panel_tabs
            .iter()
            .filter_map(|id| column.iter().find(|tab| tab.id == id.as_str()))
            .collect()
    };
    let place = word
        .parse::<usize>()
        .ok()
        .and_then(|place| place.checked_sub(1));
    let hit = painted
        .iter()
        .position(|tab| tab.label.eq_ignore_ascii_case(word))
        .or(place.filter(|place| *place < painted.len()));
    let Some(at) = hit else {
        return show_built_in(ui, word);
    };
    let id = painted[at].id.to_string();
    ui.state.sidebar.select_id(&id);
    frank_sidebar::show(&id);
    true
}

/// `/panel <tab>` for a built-in column tab `panel.tabs` leaves out (Hooks, Gates, Providers, Queue),
/// by its v2 id or its label. The column adds it to its strip, as `frank --tab` does.
fn show_built_in(ui: &mut Ui<'_>, word: &str) -> bool {
    let Some(tab_id) = ui
        .state
        .sidebar
        .registry()
        .column()
        .iter()
        .find(|tab| tab.id.eq_ignore_ascii_case(word) || tab.label.eq_ignore_ascii_case(word))
        .map(|tab| tab.id.to_string())
    else {
        return false;
    };
    if frank_sidebar::tab_index(&tab_id).is_none() {
        return false;
    }
    ui.state.sidebar.reach(&tab_id);
    ui.state.sidebar.select_id(&tab_id);
    frank_sidebar::show(&tab_id);
    true
}

/// Shows the tab a restart carried in the column once the strip order is set: its painted label, which
/// also names a column-only tab, else the v2 selection's tab. A label no painted tab carries (Fleet saved
/// under `redesign`, restored under classic) falls back to the saved tab id, which the selection holds. The
/// snapshot holds the label and the last built-in id, so a label that a built-in and an extension both paint
/// names the built-in only when the selection is that built-in (or it is column-only, with no v2 id); else it
/// names the extension slot, shown by index because `show` matches built-ins first.
pub(super) fn show_restored(sidebar: &Sidebar) {
    pin_reached(sidebar);
    let selected = sidebar.selected_id();
    let saved_built_in = |index: usize| {
        frank_sidebar::builtin_id_at(index)
            .is_some_and(|id| id == selected || sidebar.registry().position(id).is_none())
    };
    let hit = sidebar.take_restored_label().and_then(|label| {
        let slots: Vec<usize> = (0..frank_sidebar::tab_count())
            .filter(|index| frank_sidebar::label_at(*index).eq_ignore_ascii_case(&label))
            .collect();
        slots
            .iter()
            .copied()
            .find(|index| saved_built_in(*index))
            .or_else(|| slots.iter().copied().find(|index| frank_sidebar::builtin_id_at(*index).is_none()))
            .or_else(|| slots.first().copied())
    });
    match hit {
        Some(index) => frank_sidebar::show_index(index),
        None => show_selected(sidebar),
    }
}

/// Pins every built-in tab the chat reached outside `panel.tabs` into the column, through the same
/// `tab_index` pin `/panel <tab>` takes. v2 enables those tabs on restore, so the column must hold them too,
/// or a later `/panel <tab>` on one finds v2 selecting a tab the strip does not draw.
fn pin_reached(sidebar: &Sidebar) {
    for id in sidebar.reached_ids() {
        if sidebar.registry().column().iter().any(|tab| tab.id == id.as_str()) {
            frank_sidebar::tab_index(id);
        }
    }
}

/// The document's extension tabs, whose id, title and body are the shape the strip takes.
fn extension_tabs(ui: &Ui<'_>) -> Vec<ExtensionTab> {
    ui.document
        .as_ref()
        .and_then(|document| document.extensions.as_ref())
        .map(|view| {
            view.tabs
                .iter()
                .map(|tab| ExtensionTab {
                    id: tab.id.clone(),
                    title: tab.title.clone(),
                    body: tab.body.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

