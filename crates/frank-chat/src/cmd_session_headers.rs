//! The per-project header rows of the `/resume` picker's all-projects scope.

use std::collections::HashMap;

use frank_session::session::SessionListing;
use frank_tui_chat::chat::SelectItem;

use super::state::PickRow;

/// In the all-projects scope, puts each project's rows behind one header row, in first-appearance
/// order. Any other scope returns the rows as they are.
pub(super) fn with_project_headers(
    sessions: &[SessionListing],
    rows: Vec<PickRow>,
    all_projects: bool,
) -> Vec<PickRow> {
    if !all_projects {
        return rows;
    }
    let mut groups: Vec<(&str, Vec<PickRow>)> = Vec::new();
    let mut slots: HashMap<&str, usize> = HashMap::new();
    for (session, row) in sessions.iter().zip(rows) {
        let slot = *slots.entry(session.project.as_str()).or_insert_with(|| {
            groups.push((session.project.as_str(), Vec::new()));
            groups.len() - 1
        });
        groups[slot].1.push(row);
    }
    groups
        .into_iter()
        .flat_map(|(project, rows)| {
            let header = PickRow {
                item: SelectItem {
                    value: String::new(),
                    label: project.to_owned(),
                    description: None,
                    hint: None,
                    directory: false,
                },
                search: String::new(),
                default: false,
                current: false,
            };
            std::iter::once(header).chain(rows)
        })
        .collect()
}
