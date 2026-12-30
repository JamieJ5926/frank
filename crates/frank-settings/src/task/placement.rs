use super::*;

/// The `task.placementPlaybooks` and `task.placementValues` values, as the settings view prints them.
/// Called only for those two ids.
pub fn value(settings: &Settings, id: &str) -> String {
    let task = settings.get::<TaskSettings>();
    match id {
        "task.placementPlaybooks" => format!("[{}]", task.placement_playbooks.join(", ")),
        _ => format!("[{}]", task.placement_values.join(", ")),
    }
}
