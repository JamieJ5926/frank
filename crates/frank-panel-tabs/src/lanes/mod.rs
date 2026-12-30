//! The Lanes tab: one row per agent lane, in wire order or as a tree.
//!
//! Source: `crates/frank_tui/src/panel_lanes_info.rs` at b134a9536 (the status glyphs and the
//! row columns). The flatten and fold live in `lane_tree`, the tree flag and the fold's state rule
//! in `tree_toggle`.

use super::*;
use frank_panel_wire::LaneStep;
use frank_settings::panel::PanelTab;
use lane_tree::Row;

pub(crate) mod lane_tree;
mod tree_toggle;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Lanes.id()),
    title: Title::Themed(title),
    rows,
};

/// The Lanes view: the tree flag the chat sidebar holds, `panel.laneRows` (`0` draws every row)
/// and `panel.treeCollapseThreshold`.
#[derive(Debug, Clone, Copy)]
pub struct LaneView {
    pub tree: bool,
    pub rows: usize,
    pub collapse: usize,
}

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_lanes.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        footer,
        lanes: view,
        ..
    } = *source;
    let lanes = document.lanes.as_deref().unwrap_or_default();
    if lanes.is_empty() {
        return empty_rows(look, &look.theme.panel_empty_lanes);
    }
    let flat = lane_tree::flatten(lanes, view.tree, view.collapse);
    let shown = if view.rows == 0 {
        flat.len()
    } else {
        flat.len().min(view.rows)
    };
    let dim = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
    let mode = if view.tree {
        &look.theme.panel_lane_mode_tree
    } else {
        &look.theme.panel_lane_mode_flat
    };
    let table = flat[..shown]
        .iter()
        .map(|row| row_of(look, footer, row))
        .collect();
    let mut rows = vec![Line::styled(mode.clone(), dim)];
    rows.extend(panel_rows(look, table));
    let hidden: usize = flat[shown..].iter().map(Row::lanes).sum();
    if hidden > 0 {
        rows.push(Line::styled(
            look.theme
                .panel_lane_more
                .replace("{count}", &hidden.to_string()),
            dim,
        ));
    }
    rows
}

fn row_of(look: &PanelLook, footer: &FooterLook, row: &Row<'_>) -> PanelRow {
    match row {
        Row::Lane { trail, lane } => {
            let cost = cost(
                lane.cost_micros
                    .and_then(|micros| i64::try_from(micros).ok()?.checked_mul(1000)),
                footer,
            );
            PanelRow::new(
                format!("{}{}", connectors(look, trail), short_id(&lane.id)),
                joined([
                    Some(cost.as_str()),
                    lane.step.map(LaneStep::mark),
                    lane.model.as_deref(),
                ]),
            )
            .state(glyph_word(look, lane.state, &lane.action))
            .tone(status_tone(lane.state))
        }
        Row::Collapsed {
            trail,
            count,
            state,
        } => PanelRow::new(format!("{}{count} lanes", connectors(look, trail)), "")
            .state(glyph_word(look, *state, ""))
            .tone(status_tone(*state)),
    }
}

/// The tree guides before a row: a trunk or blank per ancestor level, then the branch or last
/// connector for the row itself.
fn connectors(look: &PanelLook, trail: &[bool]) -> String {
    let Some((&more, ancestors)) = trail.split_last() else {
        return String::new();
    };
    let mut guides = String::new();
    for &open in ancestors {
        if open {
            guides.push_str(&look.theme.panel_lane_trunk);
        } else {
            guides.extend(std::iter::repeat_n(
                ' ',
                look.theme.panel_lane_trunk.chars().count(),
            ));
        }
    }
    guides.push_str(if more {
        &look.theme.panel_lane_branch
    } else {
        &look.theme.panel_lane_last
    });
    guides
}

/// A session lane's id is its 36-character UUID; the first eight characters name it. A child's
/// own name stays whole.
fn short_id(id: &str) -> &str {
    let bytes = id.as_bytes();
    let uuid = bytes.len() == 36 && [8, 13, 18, 23].iter().all(|&at| bytes[at] == b'-');
    if uuid { &id[..8] } else { id }
}
