use std::collections::BTreeSet;

use super::brief_check::KnownLane;

/// The ids of the caller's ancestors: its parent, that lane's parent, and so on up the chain. A
/// parent missing from `lanes` ends the walk, and an id seen twice ends it too, so a cycle in the
/// parent links cannot loop.
pub(super) fn ancestor_ids(owner: &str, lanes: &[KnownLane]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut current = owner;
    while let Some(parent) = lanes.iter().find(|lane| lane.id == current).and_then(|lane| lane.parent.as_deref()) {
        if !out.insert(parent.to_owned()) {
            break;
        }
        current = parent;
    }
    out
}
