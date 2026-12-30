//! The provider registry: the provider for each wire protocol, keyed by the `api` a catalog row
//! names. A `ProviderEntry` is one provider; the table is fixed for the life of the process.
//!
//! The shipped protocol, openai-completions, installs itself on the first lookup. Every other
//! protocol lives in its own crate, such as frank-ai-anthropic or frank-ai-scripted, and the binary
//! or test that serves it calls `install` with that crate's entry before the first request. The
//! table is then those entries plus the shipped one.
//!
//! Providers install once, before the first request, so the table never changes while requests
//! run. The miss error lists the registered apis.

use anyhow::{Result, bail};
use frank_registry::{Keyed, Registry};

use crate::openai_completions::OpenAiCompletions;
use crate::openai_responses::OpenAiResponses;
use crate::provider::Provider;

/// One provider: the `api` its rows name, its implementation, and the catalog rows it adds.
pub struct ProviderEntry {
    pub api: &'static str,
    pub provider: &'static dyn Provider,
    /// The TOML of the `[[models]]` rows this provider adds to the catalog, or `None`. A shipped
    /// protocol adds none: its rows are in the shipped catalog. A row whose `(provider, id)` a
    /// catalog already has is not added again.
    pub catalog_rows: fn() -> Option<&'static str>,
    /// Whether the chat's model list offers this provider's rows. A row left out is still in the
    /// catalog, so a run that names it by selector uses it.
    pub listed: fn() -> bool,
}

impl Keyed for ProviderEntry {
    fn key(&self) -> &'static str {
        self.api
    }
}

pub fn no_rows() -> Option<&'static str> {
    None
}

pub fn always() -> bool {
    true
}

static OPENAI_COMPLETIONS: ProviderEntry = ProviderEntry {
    api: "openai-completions",
    provider: &OpenAiCompletions,
    catalog_rows: no_rows,
    listed: always,
};

static OPENAI_RESPONSES: ProviderEntry = ProviderEntry {
    api: "openai-responses",
    provider: &OpenAiResponses,
    catalog_rows: no_rows,
    listed: always,
};

static BUILTIN: [&ProviderEntry; 2] = [&OPENAI_COMPLETIONS, &OPENAI_RESPONSES];

static PROVIDERS: Registry<ProviderEntry> = Registry::new();

/// Installs the shipped providers and `extra`. Fails when a provider is already installed, which
/// includes any request having gone out first, or when `extra` repeats an api.
pub fn install(extra: &[&'static ProviderEntry]) -> Result<()> {
    let all: Vec<&'static ProviderEntry> = BUILTIN
        .iter()
        .copied()
        .chain(extra.iter().copied())
        .collect();
    PROVIDERS.install(&all)?;
    Ok(())
}

/// The provider for `api`. The error names `api` and lists the registered apis.
pub fn lookup(api: &str) -> Result<&'static dyn Provider> {
    let entries = PROVIDERS.entries_or_install(&BUILTIN);
    if let Some(entry) = entries.iter().find(|entry| entry.api == api) {
        return Ok(entry.provider);
    }
    let mut registered: Vec<&str> = entries.iter().map(|entry| entry.api).collect();
    registered.sort_unstable();
    bail!(
        "unknown api '{api}'; registered apis: {}",
        registered.join(", ")
    )
}

/// Whether the chat's model list offers the rows of `api`. An api no provider is installed for is
/// listed, so its row fails with the lookup's own error when picked.
pub fn listed(api: &str) -> bool {
    PROVIDERS
        .entries()
        .iter()
        .find(|entry| entry.api == api)
        .is_none_or(|entry| (entry.listed)())
}

/// The catalog rows the installed providers add. Reads the table as it stands and never settles
/// it, so loading the catalog before `install` does not block the install.
pub(crate) fn catalog_rows() -> impl Iterator<Item = &'static str> {
    PROVIDERS
        .entries()
        .iter()
        .filter_map(|entry| (entry.catalog_rows)())
}
