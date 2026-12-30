//! One parent's child rows, read from the [`super::Registry`] index without building the roster.

use std::borrow::Cow;

use crate::orch::{Lane, Orch, lane_seq, rows::lock};

impl Orch {
    /// The roster rows whose parent is `parent`, in admission order: its indexed lanes, and its
    /// archived rows whose archive write has not landed (see [`Orch::roster`]).
    pub(crate) fn children_of(&self, parent: &str) -> Vec<Cow<'_, Lane>> {
        let ids = self.lanes.children.get(parent).map_or(&[][..], Vec::as_slice);
        let mut rows: Vec<Cow<'_, Lane>> = ids
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .map(Cow::Borrowed)
            .collect();
        let live = rows.len();
        rows.extend(
            lock(&self.shared)
                .stranded
                .iter()
                .filter(|(id, _)| self.lanes.get(id).is_none())
                .filter_map(|(id, _)| self.archive.get(id))
                .filter(|lane| lane.parent.as_deref() == Some(parent))
                .map(Cow::Owned),
        );
        if rows.len() > live {
            rows.sort_by(|a, b| (lane_seq(&a.id), &a.id).cmp(&(lane_seq(&b.id), &b.id)));
            rows.dedup_by(|a, b| a.id == b.id);
        }
        rows
    }

    /// At least the number of parent-child edges in the roster: the bound of a walk down a subtree.
    pub(crate) fn child_edge_bound(&self) -> usize {
        self.order.len() + lock(&self.shared).stranded.len() + 1
    }
}
