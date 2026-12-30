//! v2's provider rows as old Frank's `ProviderRow`s, published into old Frank's Providers tab
//! before it draws. One row per provider in the catalog, over the base url it calls, with
//! `key: set` when any of that provider's models resolves a credential and `key: missing` when
//! none does. The rows come from the chat's own credential read (the one v2's panel tab makes), so
//! the adapter runs no command and never writes a `providers.d` on old Frank's home.

use frank_sidebar::providers;
use frank_commands::provider_admin::{ProviderRow, ProviderSource};
use frank_panel_wire::{CredentialInfo, ProviderInfo};

use super::super::Ui;

pub(super) fn publish(ui: &Ui<'_>) {
    let Some(read) = ui.state.providers.rows() else {
        return;
    };
    providers::publish_rows(rows(&read));
}

/// The row's endpoint column: its base url, with `off` in front when `disabledProviders` lists its
/// provider, so the row shows the switch.
fn endpoint(info: &ProviderInfo) -> String {
    if info.off {
        format!("off {}", info.base_url)
    } else {
        info.base_url.clone()
    }
}

fn rows(read: &[ProviderInfo]) -> Vec<ProviderRow> {
    let mut rows: Vec<ProviderRow> = Vec::with_capacity(read.len());
    for info in read {
        let set = match &info.credential {
            CredentialInfo::Command | CredentialInfo::Env | CredentialInfo::Login => true,
            CredentialInfo::Unset | CredentialInfo::Failing { .. } => false,
        };
        match rows.iter_mut().find(|row| row.name == info.provider) {
            Some(row) => {
                row.key_set |= set;
                if !row.active.contains(&info.id) {
                    row.active.push(info.id.clone());
                }
            }
            None => rows.push(ProviderRow {
                name: info.provider.clone(),
                source: ProviderSource::Descriptor,
                endpoint: endpoint(info),
                key_env: String::new(),
                key_set: set,
                active: vec![info.id.clone()],
                available: Vec::new(),
                editable: false,
            }),
        }
    }
    rows
}
