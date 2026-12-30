//! Flattens the wire lane list into the rows the Lanes tab draws.
//!
//! Source: `crates/frank_tui/src/lane_tree.rs` at b134a9536 (the sibling fold), reshaped onto
//! `LaneInfo`. The list arrives in pre-order with a `parent` id and a wire `depth`. A parent whose
//! direct children outnumber the threshold folds its whole hidden subtree into one `Collapsed`
//! row, so every lane is either drawn or counted by a fold.

use super::tree_toggle::aggregate;
use frank_types::LaneState;
use frank_panel_wire::LaneInfo;
use std::collections::HashMap;

/// One drawn row: a lane, or the summary of a run of lanes the tree folded. `trail` has one entry
/// per tree level above and including the row, root children first: `true` when a later sibling
/// follows at that level. A flat row and a root have an empty trail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row<'a> {
    Lane {
        trail: Vec<bool>,
        lane: &'a LaneInfo,
    },
    Collapsed {
        trail: Vec<bool>,
        count: usize,
        state: LaneState,
    },
}

impl Row<'_> {
    /// The lanes this row stands for: one for a lane, every hidden lane for a fold.
    pub fn lanes(&self) -> usize {
        match self {
            Row::Lane { .. } => 1,
            Row::Collapsed { count, .. } => *count,
        }
    }
}

/// Flat mode lists every lane in wire order with no trail. Tree mode nests each lane under its
/// parent and folds a parent's children when they outnumber `collapse`. A lane whose parent is not
/// in the list is a root, so no lane is dropped.
pub fn flatten(lanes: &[LaneInfo], tree: bool, collapse: usize) -> Vec<Row<'_>> {
    if !tree {
        return lanes
            .iter()
            .map(|lane| Row::Lane {
                trail: Vec::new(),
                lane,
            })
            .collect();
    }
    let index: HashMap<&str, usize> = lanes
        .iter()
        .enumerate()
        .map(|(i, lane)| (lane.id.as_str(), i))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); lanes.len()];
    let mut roots = Vec::new();
    for (i, lane) in lanes.iter().enumerate() {
        match lane.parent.as_deref().and_then(|parent| index.get(parent)) {
            Some(&parent) => children[parent].push(i),
            None => roots.push(i),
        }
    }
    let mut out = Vec::with_capacity(lanes.len());
    for root in roots {
        emit(lanes, &children, root, Vec::new(), collapse, &mut out);
    }
    out
}

fn emit<'a>(
    lanes: &'a [LaneInfo],
    children: &[Vec<usize>],
    index: usize,
    trail: Vec<bool>,
    collapse: usize,
    out: &mut Vec<Row<'a>>,
) {
    let lane = &lanes[index];
    out.push(Row::Lane {
        trail: trail.clone(),
        lane,
    });
    let kids = &children[index];
    if kids.len() > collapse {
        let mut hidden = Vec::new();
        subtree(children, kids, &mut hidden);
        let mut trail = trail;
        trail.push(false);
        out.push(Row::Collapsed {
            trail,
            count: hidden.len(),
            state: aggregate(hidden.iter().map(|&i| lanes[i].state)),
        });
    } else {
        for (i, &kid) in kids.iter().enumerate() {
            let mut kid_trail = trail.clone();
            kid_trail.push(i + 1 < kids.len());
            emit(lanes, children, kid, kid_trail, collapse, out);
        }
    }
}

fn subtree(children: &[Vec<usize>], kids: &[usize], out: &mut Vec<usize>) {
    for &kid in kids {
        out.push(kid);
        subtree(children, &children[kid], out);
    }
}
