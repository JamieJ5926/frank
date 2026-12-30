//! What a profile does to each role: the model row that wins for every seat under the profile, and
//! where that row comes from. `frank profile show`, `frank profile list` and the chat's `/profile`
//! print this one table, so the three never disagree.
//!
//! Source: old Frank `crates/frank_chat/src/profile.rs` (`resolve_profile_name`, the profile
//! listing) at earlier Frank release 362917b0 for the listing shape; reference repository `cli/profile-bootstrap.ts`
//! for the per-role effective-model view. The resolution is `frank_loader::models::resolve`.

use frank_loader::models::{self, Request};
use frank_loader::profile::{Profile, Profiles};
use frank_loader::{Seat, Seats};

use frank_config::app::AppDoc;
use crate::runtime::setup::ROOT_ROLE;
use frank_settings::Settings;

pub use frank_rpc::port::RoleModel;

/// One profile in `frank profile list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRow {
    pub name: String,
    pub active: bool,
    /// The profile's folder, or `built-in` for one that ships inside the binary.
    pub source: String,
    pub roles: usize,
}

/// Every profile, in name order, with the one named `active` marked.
pub fn list(profiles: &Profiles, active: &str) -> Vec<ProfileRow> {
    profiles
        .all()
        .map(|profile| ProfileRow {
            name: profile.name.clone(),
            active: profile.name == active,
            source: profile
                .dir
                .as_ref()
                .map_or_else(|| "built-in".to_owned(), |dir| dir.display().to_string()),
            roles: profile.models.len(),
        })
        .collect()
}

/// The winning model for every seat, then for every role the profile names that has no seat.
pub fn roles(
    seats: &Seats,
    profile: &Profile,
    settings: &Settings,
    app: &AppDoc,
    resolvable: &dyn Fn(&str) -> bool,
) -> Vec<RoleModel> {
    let mut rows: Vec<RoleModel> = seats
        .seats
        .iter()
        .map(|seat| role_row(seat, profile, settings, app, resolvable))
        .collect();
    if !rows.iter().any(|row| row.role == ROOT_ROLE) {
        rows.push(role_row_for(
            ROOT_ROLE,
            &[],
            profile,
            settings,
            app,
            resolvable,
        ));
    }
    for role in profile.models.keys() {
        if !rows.iter().any(|row| &row.role == role) {
            let mut row = role_row_for(role, &[], profile, settings, app, resolvable);
            row.source = "profile, no such seat".to_owned();
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| a.role.cmp(&b.role));
    rows
}

fn role_row(
    seat: &Seat,
    profile: &Profile,
    settings: &Settings,
    app: &AppDoc,
    resolvable: &dyn Fn(&str) -> bool,
) -> RoleModel {
    role_row_for(&seat.name, &seat.models, profile, settings, app, resolvable)
}

fn role_row_for(
    role: &str,
    seat_models: &[String],
    profile: &Profile,
    settings: &Settings,
    app: &AppDoc,
    resolvable: &dyn Fn(&str) -> bool,
) -> RoleModel {
    let resolved = models::resolve(&Request {
        role,
        launch: None,
        launch_thinking: None,
        playbook: None,
        profile: Some(profile),
        role_models: seat_models,
        role_thinking: None,
        model_roles: &settings.model_roles,
    });
    let default_model = || {
        settings
            .default_model
            .clone()
            .unwrap_or_else(|| app.default_model.clone())
    };
    let Some(model) = resolved.models.iter().find(|row| resolvable(row)).cloned() else {
        return RoleModel {
            role: role.to_owned(),
            model: default_model(),
            source: "defaultModel".to_owned(),
        };
    };
    let model_roles_row = settings
        .model_roles
        .get(role)
        .map(|row| row.trim())
        .filter(|row| !row.is_empty());
    // `[models] root = []` names no row, the same way `profile_names_root` reads it.
    let profile_names_role = profile
        .models
        .get(role)
        .is_some_and(|rows| !rows.is_empty());
    let source = if profile_names_role {
        "profile".to_owned()
    } else {
        match seat_models.iter().find(|entry| {
            models::expand_alias(entry, &settings.model_roles).as_deref() == Some(&model)
        }) {
            Some(entry) if entry.trim().starts_with('@') => {
                format!("modelRoles {}", entry.trim())
            }
            // No seat entry produced the row: it is the `modelRoles.<role>` fallback `resolve`
            // applies when the role names no entry at all, not the seat's own pick.
            None if model_roles_row == Some(model.as_str()) => format!("modelRoles {role}"),
            _ => "seat".to_owned(),
        }
    };
    RoleModel {
        role: role.to_owned(),
        model,
        source,
    }
}

/// The table `frank profile show` and `/profile` print: a header, then one `role  model  (source)`
/// line per role with the role column padded to the longest name.
pub fn render(name: &str, roles: &[RoleModel]) -> String {
    let width = roles.iter().map(|row| row.role.len()).max().unwrap_or(0);
    let mut text = format!("Profile: {name}");
    for row in roles {
        text.push_str(&format!(
            "\n{:<width$}  {}  ({})",
            row.role, row.model, row.source
        ));
    }
    text
}

/// The table `frank profile list` prints, one line per profile.
pub fn render_list(rows: &[ProfileRow]) -> String {
    let width = rows.iter().map(|row| row.name.len()).max().unwrap_or(0);
    let mut text = String::new();
    for row in rows {
        text.push_str(&format!(
            "{} {:<width$}  {}  {} roles\n",
            if row.active { '*' } else { ' ' },
            row.name,
            row.source,
            row.roles
        ));
    }
    text
}
