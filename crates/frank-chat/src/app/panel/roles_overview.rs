use std::collections::BTreeMap;
use std::sync::Mutex;

use frank_panel_wire::RoleRowView;
use frank_rpc::port::ModelChoice;

/// The sidebar role the docked overview last followed, so a key that leaves the sidebar on the same
/// role moves nothing.
static LAST_SIDEBAR_ROLE: Mutex<Option<String>> = Mutex::new(None);

/// The `modelRoles` rows in draw order: the roles a seat names first, then every other key by name.
pub(super) fn role_rows(
    model_roles: &BTreeMap<String, String>,
    seats: &[String],
    catalog: &[ModelChoice],
) -> Vec<RoleRowView> {
    let keys: Vec<String> = model_roles.keys().cloned().collect();
    let order =
        frank_panel::tabs::models::roles_order::ordered(seats.iter().map(String::as_str), &keys);
    let catalog: Vec<(&str, &str)> = catalog
        .iter()
        .map(|row| (row.provider.as_str(), row.id.as_str()))
        .collect();
    frank_panel::tabs::models::role_layers::layers(&order, model_roles, &catalog)
        .iter()
        .map(RoleRowView::from)
        .collect()
}

/// Moves the docked Roles overview's cursor to the row of the role the sidebar's cursor is on, but
/// only when that role changed since the last call. The sidebar's lock is released before the
/// editor's is taken, so the two are never held together.
pub(in crate::app) fn role_overview_cursor(rows: &[RoleRowView]) {
    let name = frank_sidebar::models_roles_view::selected_role_name();
    let mut seen = LAST_SIDEBAR_ROLE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if *seen == name {
        return;
    }
    let index = name
        .as_deref()
        .and_then(|name| rows.iter().position(|row| row.role == name));
    *seen = name;
    if let Some(index) = index {
        frank_panel::tabs::models::roles_edit_table::editor().cursor = index;
    }
}
