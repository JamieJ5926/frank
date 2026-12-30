use std::collections::BTreeMap;

use frank_archive::accounts;
use frank_runtime::runtime::setup::Setup;

pub(super) fn check_usable(setup: &Setup, name: &str, set: &BTreeMap<String, String>) -> Result<(), String> {
    let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let loaded =
        accounts::load(&setup.agent_dir, auth_dir).map_err(|error| format!("{error:#}"))?;
    let policy = setup
        .global_only
        .settings
        .get::<frank_settings::providers::AccountsSettings>()
        .cooldown_policy();
    let disabled = &setup.global_only.settings.disabled_providers;
    for (role, model) in set {
        let row = frank_ai::catalog::find(model, &setup.agent_dir)
            .map_err(|error| format!("{error:#}"))?;
        frank_archive::accounts::route_for_row(
            &row,
            &loaded.file,
            &setup.agent_dir,
            None,
            policy,
            disabled,
        )
        .map_err(|error| {
            format!("modelSets.{name}: {role} = {model} has no usable account: {error:#}")
        })?;
    }
    Ok(())
}
