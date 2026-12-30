use frank_runtime::runtime::setup::Setup;

pub(crate) fn role_use_list(trust_override: Option<bool>) -> Result<(), String> {
    let setup = Setup::load(trust_override).map_err(|error| format!("{error:#}"))?;
    if setup.loaded.settings.model_sets.is_empty() {
        println!("no modelSets defined; add one with frank config set modelSets.<name> '<toml>'");
        return Ok(());
    }
    let live = &setup.loaded.settings.model_roles;
    for (name, set) in &setup.loaded.settings.model_sets {
        let mark = if !set.is_empty()
            && set
                .iter()
                .all(|(role, model)| live.get(role) == Some(model))
        {
            '*'
        } else {
            ' '
        };
        let rows = set
            .iter()
            .map(|(role, model)| format!("{role}={model}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("{mark} {name}: {rows}");
    }
    Ok(())
}
