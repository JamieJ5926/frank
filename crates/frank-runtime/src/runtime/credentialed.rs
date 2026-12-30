use super::*;

impl Setup {
    /// The model a run starts on when nothing names one and no safe login qualifies: the
    /// `defaultModel` of the first shipped provider, in catalog order, that is not switched off in
    /// `disabled` and whose credential resolves (`ProviderRow::has_credential`), or whose own-login
    /// model row resolves a usable credential for a kept provider. A provider with
    /// no `defaultModel` can still supply a chat row via login and `config models add`:
    /// after all provider defaults, take the first enabled row with a resolved account.
    /// When a layer or profile sets `enabledProviders` and leaves out a provider the walk would
    /// have taken, that provider is the error instead.
    pub fn credentialed_model(
        &self,
        accounts: &frank_ai::accounts::AccountsFile,
        rows: &[ModelRow],
        disabled: &[String],
    ) -> Result<Option<ModelRow>> {
        let providers = frank_ai::catalog::providers(&self.agent_dir)?;
        let model_for = |provider: &frank_ai::catalog::ProviderRow| -> Option<ModelRow> {
            let id = provider.default_model.as_deref()?;
            let row = rows
                .iter()
                .find(|row| row.model.provider == provider.id && row.model.id == id)
                .cloned()?;
            let own_login_kept =
                row.reads_own_login() && self.kept_providers.contains(&provider.id);
            (provider.has_credential(&accounts.accounts) || own_login_kept).then_some(row)
        };
        if let Some(row) = providers
            .iter()
            .filter(|provider| !disabled.contains(&provider.id))
            .find_map(model_for)
        {
            return Ok(Some(row));
        }
        // Appended rows keep catalog order. A later add cannot displace a working default.
        // Resolve the whole account list just as a route does, including disabled accounts.
        let path = frank_archive::accounts::file_path(&self.agent_dir)?;
        let now = frank_types::now_ms();
        for row in rows {
            if row.accounts.is_empty() || disabled.contains(&row.model.provider) {
                continue;
            }
            if let Ok(Some(step)) = frank_ai::accounts::route_step(row, accounts, &path, now) {
                if !step.accounts.is_empty() {
                    if step.accounts.iter().any(|account| match &account.credential {
                        frank_ai::accounts::AccountCredential::Env { var } => {
                            std::env::var(var).is_ok_and(|value| !value.trim().is_empty())
                        }
                        _ => true,
                    }) {
                        return Ok(Some(step.row));
                    }
                } else if step.row.reads_own_login()
                    && self.kept_providers.contains(&step.row.model.provider)
                {
                    return Ok(Some(step.row));
                }
            }
        }
        if self.global_only.origin("enabledProviders").is_some()
            && let Some(provider) = providers.iter().find(|provider| {
                disabled.contains(&provider.id)
                    && !self
                        .global_only
                        .settings
                        .enabled_providers
                        .contains(&provider.id)
                    && model_for(provider).is_some()
            })
        {
            bail!("provider {} is off: not in enabledProviders", provider.id);
        }
        Ok(None)
    }

    /// The error a route refusal becomes when a person named the model and nothing signs in for it:
    /// the short first-run line for its provider. `refused` comes back untouched in safe mode, for a
    /// kept provider, when an account of the row's is on file, for a row with its own command that
    /// does not read its own login, for a provider with no row or no sign-in, and when the provider has
    /// a credential.
    pub fn sign_in_or(
        &self,
        refused: anyhow::Error,
        row: &ModelRow,
        accounts: &frank_ai::accounts::AccountsFile,
    ) -> anyhow::Error {
        if frank_settings::safe::active() || self.kept_providers.contains(&row.model.provider) {
            return refused;
        }
        if accounts
            .accounts
            .iter()
            .any(|account| row.accounts.contains(&account.label))
        {
            return refused;
        }
        if !row.credential_command.is_empty() && !row.reads_own_login() {
            return refused;
        }
        let Ok(providers) = frank_ai::catalog::providers(&self.agent_dir) else {
            return refused;
        };
        let Some(provider) = providers
            .iter()
            .find(|provider| provider.id == row.model.provider)
        else {
            return refused;
        };
        if provider.auth == frank_ai::catalog::AuthKind::None
            || provider.has_credential(&accounts.accounts)
        {
            return refused;
        }
        match no_credential(
            &self.agent_dir,
            Some(provider.id.as_str()),
            &self.person_disabled_providers,
        ) {
            Ok(text) => anyhow::anyhow!(text),
            Err(_) => refused,
        }
    }
}
