use super::task::TaskSettings;
use super::*;

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "task.serialLaunchLimit",
    category: Category::Lanes,
    ty: SettingTy::Int,
    default: "4",
    doc: "A `task` call with exactly one item counts as a serial launch. The call after task.serialLaunchLimit serial launches in a row is refused while a child of that parent runs, before any lane starts, and the refusal tells the parent to start the remaining children in one `task` call (`tasks` with every child); with no child running a one-item call starts and the streak begins again at 1. A call with two or more items resets the count. 0 turns the gate off. Reviewer and verifier seats are not counted.",
    project_settable: true,
    apply: Apply::NextTurn,
    scope: Scope::Agent,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "task.serialLaunchLimit" => settings.get::<TaskSettings>().serial_launch_limit.to_string(),
        _ => return None,
    })
}
