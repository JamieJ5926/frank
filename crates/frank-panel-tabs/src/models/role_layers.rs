//! The role rows: each `modelRoles` key and the model it resolves to. Lifts old Frank
//! `ui/tabs/role_layers.rs`, cut to the one layer Frank v2 has. A role's value is a catalog id or
//! `provider/id`, resolved like `defaultModel`; the tab shows the value as written and marks it
//! unresolved when no catalog row answers to it. The file rows, one per role folder and playbook,
//! are the other source: `file_rows` is the one place that decides which file wins each field.

use std::collections::{BTreeMap, BTreeSet};

use frank_loader::RoleFolder;
use frank_loader::playbook_header::Playbook;
use frank_loader::profile::Profile;
use frank_panel_wire::{CellOwner, CellView, FileRowKind, FileRowView, RoleRowView};

/// One role's row, in draw order, with whether its model is in the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleLayer {
    pub role: String,
    pub model: Option<String>,
    /// Whether `model` names a row in the catalog. `false` for a role with no row.
    pub resolved: bool,
}

/// The role rows in `order`, each with its model from `model_roles`. A role with no row keeps its
/// place so the operator can set it, which is why the order comes from `roles_order` and not from
/// the map.
pub fn layers(
    order: &[&str],
    model_roles: &BTreeMap<String, String>,
    catalog: &[(&str, &str)],
) -> Vec<RoleLayer> {
    order
        .iter()
        .map(|role| {
            let model = model_roles.get(*role).cloned();
            let resolved = model
                .as_deref()
                .is_some_and(|value| resolves(value, catalog));
            RoleLayer {
                role: (*role).to_owned(),
                model,
                resolved,
            }
        })
        .collect()
}

/// Whether a role value names a catalog row: a bare id, or `provider/id` whose both halves match.
fn resolves(value: &str, catalog: &[(&str, &str)]) -> bool {
    match value.split_once('/') {
        Some((provider, id)) => catalog.iter().any(|(p, i)| *p == provider && *i == id),
        None => catalog.iter().any(|(_, id)| *id == value),
    }
}

/// The file rows: one per role folder name, from the nearest folder that holds it (`scan` returns
/// ascending precedence, so the last of a name wins), in the order those winners arrived, then one
/// per playbook in name order. Each model is the value that wins under the loader's precedence,
/// tagged with the file that owns it, so an edit writes that file.
pub fn file_rows(
    roles: &[RoleFolder],
    playbooks: &BTreeMap<String, Playbook>,
    profile: Option<&Profile>,
) -> Vec<FileRowView> {
    let mut seen = BTreeSet::new();
    let mut nearest: Vec<&RoleFolder> = roles
        .iter()
        .rev()
        .filter(|role| seen.insert(role.name.as_str()))
        .collect();
    nearest.reverse();
    let mut rows: Vec<FileRowView> = nearest
        .into_iter()
        .map(|role| role_row(role, profile))
        .collect();
    rows.extend(
        playbooks
            .values()
            .map(|playbook| playbook_row(playbook, profile)),
    );
    rows
}

/// A role's model is the profile's row when it has one, else `role.toml`'s. The rest of the spec is
/// the folded value the loader already picked.
fn role_row(role: &RoleFolder, profile: Option<&Profile>) -> FileRowView {
    let model = match profile.and_then(|profile| profile.models.get(&role.name)?.first()) {
        Some(value) => Some(cell(value, CellOwner::ProfileToml)),
        None => role
            .spec
            .model
            .as_deref()
            .map(|value| cell(value, CellOwner::RoleToml)),
    };
    let thinking = role
        .spec
        .reasoning
        .as_ref()
        .map(|effort| effort.as_str().to_owned())
        .or_else(|| {
            role.agent
                .thinking_level
                .map(|level| level.name().to_owned())
        });
    FileRowView {
        kind: FileRowKind::Role,
        name: role.name.clone(),
        model,
        fallbacks: role.spec.fallback_chain.clone().unwrap_or_default(),
        thinking,
        width: role
            .spec
            .width_floor
            .and_then(|width| u16::try_from(width).ok()),
    }
}

/// A playbook's own frontmatter model beats the profile's row, which is the rule the launch uses.
fn playbook_row(playbook: &Playbook, profile: Option<&Profile>) -> FileRowView {
    let model = match playbook.model.as_deref() {
        Some(value) => Some(cell(value, CellOwner::Playbook)),
        None => profile
            .and_then(|profile| profile.playbooks.get(&playbook.name)?.first())
            .map(|value| cell(value, CellOwner::ProfileToml)),
    };
    FileRowView {
        kind: FileRowKind::Playbook,
        name: playbook.name.clone(),
        model,
        fallbacks: Vec::new(),
        thinking: playbook.thinking_level.map(|level| level.name().to_owned()),
        width: playbook.width,
    }
}

fn cell(value: &str, owner: CellOwner) -> CellView {
    CellView {
        value: value.to_owned(),
        owner,
    }
}

impl From<&RoleLayer> for RoleRowView {
    fn from(layer: &RoleLayer) -> Self {
        Self {
            role: layer.role.clone(),
            model: layer.model.clone(),
        }
    }
}
