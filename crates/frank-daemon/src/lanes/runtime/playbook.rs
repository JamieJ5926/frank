//! A seat's default playbook, for a brief that names none.

use super::TaskSettings;

/// The seat's default playbook from `task.seatPlaybooks` else `task.defaultPlaybook`, `.md` stripped,
/// for a brief that names none. An empty result (a `none`/empty seat row) reads as no playbook.
pub fn seat_default_playbook(seat: &str, task: &TaskSettings) -> Option<String> {
    let named = frank_tools_lanes::tools::task::default_playbook(seat, task);
    let named = named.strip_suffix(".md").unwrap_or(named);
    (!named.is_empty()).then(|| named.to_owned())
}
