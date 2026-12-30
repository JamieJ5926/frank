use super::*;
use crate::lanes::LanesSettings;

/// `lanes.refillWidth` is empty or one of the width names, so a bad value fails the load rather than
/// silently launching units at the default width.
pub fn check(settings: &Settings) -> Result<()> {
    let width = &settings.get::<LanesSettings>().refill_width;
    ensure!(
        width.is_empty() || frank_loader::brief::Width::parse(width).is_some(),
        "lanes.refillWidth must be empty or one of {}, got \"{width}\"",
        frank_loader::brief::Width::NAMES.join(", ")
    );
    let level = &settings.get::<LanesSettings>().refill_priority;
    if !level.is_empty()
        && let Err(error) = priority::check_level(settings, level)
    {
        bail!("lanes.refillPriority: {error}");
    }
    ensure!(
        settings.get::<LanesSettings>().call_timeout_secs >= 1,
        "lanes.callTimeoutSecs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<LanesSettings>().land_timeout_secs >= 1,
        "lanes.landTimeoutSecs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<LanesSettings>().max_tool_trees >= 1,
        "lanes.maxToolTrees must be at least 1, got 0"
    );
    Ok(())
}
