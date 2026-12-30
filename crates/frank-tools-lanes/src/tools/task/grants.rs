//! The task tool's refusals for an item's per-seat `models` map.

use super::params::TaskItem;
use crate::spawn_host::SpawnHost;

/// The `models` key prefix naming a seat's step-down model for one tree: `stepDown:<seat>`.
pub const STEP_DOWN_GRANT: &str = "stepDown:";

/// Refuses an item's `models` map when a key, less an optional [`STEP_DOWN_GRANT`] prefix, is not a loaded seat or a model id `SpawnHost::find_model` rejects, as `model_of` does. An absent or empty map is fine.
pub(super) fn models_refusal(item: &TaskItem, host: &dyn SpawnHost, seats: &[String]) -> Result<(), String> {
    let Some(models) = item.models.as_ref() else {
        return Ok(());
    };
    for (key, id) in models {
        let seat = key.strip_prefix(STEP_DOWN_GRANT).unwrap_or(key);
        if !seats.iter().any(|known| known == seat) {
            return Err(format!(
                "unknown seat `{seat}` in `models`; loaded seats: {}",
                seats.join(", ")
            ));
        }
        host.find_model(id)
            .map_err(|error| format!("models `{key}`: {error:#}"))?;
    }
    Ok(())
}

/// The `seat=model, seat=model` string for an item's non-empty `models` map, else `None`.
pub(super) fn models_pairs(item: &TaskItem) -> Option<String> {
    let models = item.models.as_ref().filter(|models| !models.is_empty())?;
    Some(
        models
            .iter()
            .map(|(seat, model)| format!("{seat}={model}"))
            .collect::<Vec<_>>()
            .join(", "),
    )
}
