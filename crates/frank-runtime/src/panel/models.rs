use frank_panel_wire::{ModelRowView, ModelsInfo};

use super::PanelInputs;

/// The models section, absent when the catalog, the role rows and the file rows are all empty.
pub(super) fn models_section(inputs: &PanelInputs) -> Option<ModelsInfo> {
    if inputs.catalog.is_empty() && inputs.roles.is_empty() && inputs.files.is_empty() {
        return None;
    }
    let home = inputs.default_model.as_ref();
    let models = inputs
        .catalog
        .iter()
        .map(|row| ModelRowView {
            id: row.id.clone(),
            provider: row.provider.clone(),
            name: (row.name != row.id).then(|| row.name.clone()),
            home: home.is_some_and(|(provider, id)| *provider == row.provider && *id == row.id),
            window_tokens: row.window_tokens,
            usage_tokens: row.usage_tokens,
            reasoning: row.reasoning,
            input: row.input.clone(),
            max_tokens: row.max_tokens,
            accounts: row.accounts.clone(),
            input_price_nano_usd: row.input_price_nano_usd,
            output_price_nano_usd: row.output_price_nano_usd,
        })
        .collect();
    let roles = inputs.roles.to_vec();
    Some(ModelsInfo {
        show_usage: inputs.models_show_usage,
        models,
        roles,
        files: inputs.files.to_vec(),
    })
}
