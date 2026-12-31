//! The grouped Agents tree walk: `flatten` lays out the rows in paint order with their guide segments and colours, and
//! `drawn_rows` says which of them the open tree draws. An open batch draws no row: its workers take its place. A
//! playbook group's header and every row under it take the group's `playbook_color`.

use std::collections::BTreeSet;

use ratatui::style::Color;

use super::super::agent_colors::{GUIDE_GREY, guide_color, playbook_color, project_colour};
use super::agents_scope::{is_group_header, project_header_name};
use crate::ui::projects::project_colour_index;
use super::{Kind, Node, State, expanded, is_playbook_header, is_structure};

/// One flattened row: its depth in the tree, whether it ends its column, its guide segments (one per ancestor column; a
/// section and a batch add none) and its guide colour.
pub(super) type Flat = Vec<(Node, usize, bool, Vec<(String, Color)>, Color)>;

/// The colour of a playbook group's header and of every row under it: `playbook_color` of the group's bare name.
/// None for any other row.
fn playbook_group_colour(id: &str) -> Option<Color> {
    let (_, name) = id.rsplit_once("/playbook/").filter(|_| is_playbook_header(id))?;
    Some(playbook_color(name))
}

/// Whether `n` is a batch drawn open: it has no row of its own, and its workers sit where the row was.
pub(super) fn is_open_batch(n: &Node, st: &State) -> bool {
    n.kind == Kind::Batch && !n.kids.is_empty() && expanded(n, st)
}

/// The rows of `nodes` in paint order. `all` also walks the kids of closed sections and the open batches: the tree's every
/// row, not only the drawn ones. `last` is whether `nodes` end their column: false for the kids of a batch with a sibling
/// below it.
/// `group` is the colour of the playbook group `nodes` sit in: a header sets it for the rows under it, so every row of a
/// group draws in its playbook's colour. Ungrouped rows keep the per-lane guide colour. `listed` is the project colour keys
/// (`agents_scope::project_colour_keys`) which `project_colour` resolves each project title against.
pub(super) fn flatten(
    nodes: &[Node],
    st: &State,
    out: &mut Flat,
    depth: usize,
    last: bool,
    segments: Vec<(String, Color)>,
    all: bool,
    parent_colour: Color,
    group: Option<Color>,
    listed: &BTreeSet<&str>,
) {
    // A playbook's rows are siblings of its header, so its colour carries across them until the next header or section.
    let mut sibling_group: Option<Color> = None;
    for (i, n) in nodes.iter().enumerate() {
        let is_last = last && i + 1 == nodes.len();
        let header = playbook_group_colour(&n.id);
        // A standing chat's row takes its project's colour, as a project title does; the guides under it keep `own`.
        let project = match &n.chat {
            Some(chat) => Some(chat.project.as_str()).filter(|project| !project.is_empty()),
            None => project_header_name(&n.id).and(n.project.as_deref()),
        };
        sibling_group = if header.is_some() { header } else if n.id.contains("/section/") || is_group_header(&n.id) { None } else { sibling_group };
        let grouped = header.or(sibling_group).or(group);
        // only lane rows own a coloured guide, and only outside a playbook group
        let own = grouped.unwrap_or_else(|| if matches!(n.kind, Kind::Lane | Kind::Batch) && !is_structure(&n.id) && !n.id.contains("/section/") { guide_color(i) } else { GUIDE_GREY });
        // A project title draws in its project's colour; the guides under it keep `own`, so only the title changes.
        let row_colour = match project {
            Some(name) => project_colour_index(name)
                .map(Color::Indexed)
                .unwrap_or_else(|| project_colour(name, listed, &BTreeSet::new())),
            None if depth == 0 || grouped.is_some() => own,
            None => parent_colour,
        };
        if all || !is_open_batch(n, st) {
            out.push((n.clone(), depth, is_last, segments.clone(), row_colour));
        }
        if !n.kids.is_empty() && (all || expanded(n, st)) {
            let batch = n.kind == Kind::Batch;
            // A section adds no level: its Frank units start in the section's column. Nor does a batch: its workers take its column,
            // in its connector's colour, and only its last worker can end the column.
            let p = if batch || n.id.contains("/section/") { segments.clone() } else if depth == 0 { Vec::new() } else { let mut p = segments.clone(); p.push((if is_last { "   " } else { "│  " }.to_owned(), own)); p };
            flatten(&n.kids, st, out, depth + 1, !batch || is_last, p, all, if batch { row_colour } else { own }, grouped, listed);
        }
    }
}

/// Which rows of `every` (the whole tree in paint order, from `flatten(.., all: true)`) the open tree draws: a row is
/// drawn when every row above it at a shallower depth is expanded, unless it is an open batch. Read from the walk, not from
/// the ids, which need not be unique.
pub(super) fn drawn_rows(every: &Flat, st: &State) -> Vec<bool> {
    // `expanded_at[d]`: the latest row at depth `d` is reached and expanded, so the rows under it are too.
    let mut expanded_at: Vec<bool> = Vec::new();
    every
        .iter()
        .map(|(node, depth, ..)| {
            expanded_at.truncate(*depth);
            let reached = *depth == 0 || expanded_at.get(depth - 1).copied().unwrap_or(false);
            expanded_at.resize(depth + 1, false);
            expanded_at[*depth] = reached && expanded(node, st);
            reached && !is_open_batch(node, st)
        })
        .collect()
}
