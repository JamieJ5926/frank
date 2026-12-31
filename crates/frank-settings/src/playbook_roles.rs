use super::*;
use crate::lanes::LanesSettings;

/// The `playbooks` key. The old picker read its row after the core rows, so it extends REGISTRY there.
pub const PLAYBOOKS_ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "playbooks",
        category: Category::Skills,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Extra playbook paths, loaded before the default playbook folders so they win a name clash. Each entry resolves against the directory of the settings file that sets it, and `~` expands. An entry is a directory of playbooks or one `.md` file. A project list replaces the global list.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
];

/// The `lanes.playbookRoles` row, kept out of `lanes.rs` so that file stays under its size budget.
pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "lanes.playbookRoles",
    category: Category::Lanes,
    ty: SettingTy::Str,
    default: "",
    doc: "Path to the TOML table that maps each playbook to the seat a refill unit runs as. A `[playbook.<stem>]` entry gives `role`, `shape` (`unit` or `lead`) and `loop`; a unit whose brief names a playbook the table lacks runs on the `[defaults]` role when the table has one, else on `lanes.refillSeat`. Empty, the shipped value, keeps `lanes.refillSeat` for every unit. Global layer only: the daemon reads no project layer.",
    project_settable: false,
    apply: Apply::NewProcess,
    scope: Scope::Machine,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let lanes = settings.get::<LanesSettings>();
    match id {
        "lanes.playbookRoles" => Some(lanes.playbook_roles.clone()),
        _ => None,
    }
}
