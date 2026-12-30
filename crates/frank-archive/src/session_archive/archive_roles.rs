use super::*;

/// `sessionSearch.archiveRoles`, with `tool` always added because a lane's tool-call rows are `tool` rows,
/// and the custom kinds (background tasks and jobs, the advisor, rule interrupts) always added so their
/// labels are written. The list names every other role; no other custom role is captured by default.
pub(super) fn default_roles(settings: &frank_settings::Settings) -> Vec<String> {
    let mut roles = settings
        .get::<SessionSearchSettings>()
        .archive_roles
        .clone();
    for role in [
        "tool",
        "custom:background-task",
        "custom:background-job",
        "custom:advisor",
        "custom:rule-interrupt",
    ] {
        if !roles.iter().any(|r| r == role) {
            roles.push(role.to_owned());
        }
    }
    roles
}
