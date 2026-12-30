use super::*;
use frank_loader::brief::Width;

/// A preset carries launch values the item schema never sees, so the load range-checks what the
/// item path validates at the schema: `accountUsage` is a percent and `width` names a width.
pub fn check(settings: &Settings) -> Result<()> {
    for (seat, level) in &settings.get::<TaskSettings>().seat_priority {
        if let Err(error) = super::super::priority::check_level(settings, level) {
            bail!("task.seatPriority.{seat}: {error}");
        }
    }
    for (name, preset) in &settings.get::<TaskSettings>().presets {
        if let Some(usage) = preset
            .budget
            .as_ref()
            .and_then(|budget| budget.account_usage)
        {
            ensure!(
                (1..=100).contains(&usage),
                "task.presets.{name}.budget.accountUsage must be between 1 and 100, got {usage}"
            );
        }
        if let Some(width) = &preset.width
            && Width::parse(width).is_none()
        {
            bail!(
                "task.presets.{name}.width must be one of {}, got \"{width}\"",
                Width::NAMES.join(", ")
            );
        }
        if let Some(panel) = &preset.panel {
            for entry in panel {
                if let Some(error) = super::super::task_reviewers::reviewer_level_error(entry) {
                    bail!("task.presets.{name}.panel: {error}");
                }
            }
        }
        if let Some(playbooks) = &preset.playbooks {
            // `Some(empty)` would refuse every item using the preset; omit the key to allow any playbook.
            ensure!(
                !playbooks.is_empty(),
                "task.presets.{name}.playbooks must not be empty: omit it to allow any playbook, or list at least one playbook"
            );
            for (index, entry) in playbooks.iter().enumerate() {
                let trimmed = entry.trim();
                ensure!(
                    !trimmed.is_empty(),
                    "task.presets.{name}.playbooks entries must not be empty"
                );
                ensure!(
                    !playbooks[..index].iter().any(|prev| prev.trim() == trimmed),
                    "task.presets.{name}.playbooks must not contain duplicate entry \"{entry}\""
                );
            }
        }
    }
    Ok(())
}
