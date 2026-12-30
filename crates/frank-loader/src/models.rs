//! The one model-precedence rule a launch reads: launch override, then playbook frontmatter, then
//! the profile's playbook row, then the profile's role row, then the role's own default.
//!
//! Every level is a file, and this module is the only place that orders them. `@alias` entries
//! resolve through the `modelRoles` setting, and an alias with no row is skipped with a diagnostic
//! rather than failing the launch, which is the rule `modelRoles` already follows at trunk.

use std::collections::BTreeMap;

use frank_types::ThinkingLevel;

use crate::playbook_header::Playbook;
use crate::profile::Profile;

/// What one launch knows about its levels. Every optional level being `None` is today's run with
/// no profile and no playbook, which must resolve exactly as it did before this rule existed.
pub struct Request<'a> {
    /// The role folder name, the key the profile's `[models]` row is looked up by.
    pub role: &'a str,
    pub launch: Option<&'a str>,
    pub launch_thinking: Option<ThinkingLevel>,
    pub playbook: Option<&'a Playbook>,
    pub profile: Option<&'a Profile>,
    /// The role folder's own `model` entries, in file order, already combined with its fallbacks.
    pub role_models: &'a [String],
    pub role_thinking: Option<ThinkingLevel>,
    /// Model aliases and role fallbacks: when the role names no entry at all, `resolve` falls back to `model_roles.get(role)`.
    pub model_roles: &'a BTreeMap<String, String>,
}

/// The rows a launch uses and any alias the launch skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub models: Vec<String>,
    pub thinking: Option<ThinkingLevel>,
    pub diagnostics: Vec<String>,
}

/// Order the levels, then expand every `@alias`.
pub fn resolve(request: &Request<'_>) -> Resolved {
    let playbook_model = request.playbook.and_then(|playbook| playbook.model.clone());
    let profile_playbook = request
        .playbook
        .and_then(|playbook| request.profile?.playbooks.get(&playbook.name).cloned());
    let profile_role = request
        .profile
        .and_then(|profile| profile.models.get(request.role).cloned());
    let launch = request
        .launch
        .map(str::trim)
        .filter(|model| !model.is_empty());

    let entries = if let Some(model) = launch {
        vec![model.to_owned()]
    } else if let Some(model) = playbook_model {
        vec![model]
    } else if let Some(rows) = profile_playbook {
        rows
    } else if let Some(rows) = profile_role {
        rows
    } else {
        request.role_models.to_vec()
    };

    let mut diagnostics = Vec::new();
    let mut models = Vec::new();
    let no_entries = entries.is_empty();
    for entry in entries {
        match expand_alias(&entry, request.model_roles) {
            Some(model) => models.push(model),
            None => diagnostics.push(format!(
                "model alias {entry} for role `{}` has no modelRoles row: skipped",
                request.role
            )),
        }
    }
    // The row makes a saved pick live for a role that names no model entry at all. A role that
    // does name entries resolves to what they say or to nothing: falling back here would let a
    // stale `@alias` in the profile's own slot win as a profile row.
    if no_entries
        && let Some(fallback) = request
            .model_roles
            .get(request.role)
            .map(|model| model.trim())
            .filter(|model| !model.is_empty())
    {
        models.push(fallback.to_owned());
    }

    let thinking = request
        .launch_thinking
        .or_else(|| {
            request
                .playbook
                .and_then(|playbook| playbook.thinking_level)
        })
        .or(request.role_thinking);
    Resolved {
        models,
        thinking,
        diagnostics,
    }
}

/// One model row with its `@alias` resolved through `modelRoles`: `None` when the alias has no
/// row or the row is blank, and the trimmed row itself otherwise.
pub fn expand_alias(row: &str, model_roles: &BTreeMap<String, String>) -> Option<String> {
    match row.trim().strip_prefix('@') {
        Some(alias) => model_roles
            .get(alias)
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty()),
        None => Some(row.trim().to_owned()).filter(|row| !row.is_empty()),
    }
}

/// The profile's rows for the role, rendered for `/profile` and the docs: `role: model` lines in
/// role-name order, empty when the profile names none.
pub fn profile_rows(profile: &Profile) -> Vec<String> {
    let mut rows = Vec::new();
    for (role, models) in &profile.models {
        rows.push(format!("{role}: {}", models.join(", ")));
    }
    for (playbook, models) in &profile.playbooks {
        rows.push(format!("playbook {playbook}: {}", models.join(", ")));
    }
    rows
}
