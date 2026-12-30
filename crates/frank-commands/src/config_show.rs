//! `frank config` verbs and `frank roots`: the settings each key resolves to and where it came
//! from, the asset roots and path table, the seeding dry run, one value's resolution, and the live
//! watch and reload. `frank prompt dump` prints the prompt blocks the model
//! would be sent. The read-only verbs run the setup `runtime::build_agent` runs for agent dir,
//! trust and merged settings and build no agent. `prompt dump` also resolves the
//! default model row, because the `task` tool's roster belongs to the prompt it prints.

use frank_settings::lanes::LanesSettings;
use frank_settings::plan::PlanSettings;
use frank_settings::prompt::PromptSettings;
use frank_settings::task::TaskSettings;
use frank_settings::tools::ToolsSettings;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use frank_ai::accounts::AccountCredential;
use frank_rpc::daemon::LANE_DEPTH_ENV;
use frank_panel_wire::redact_url;

use frank_archive::accounts;
use frank_settings::assets;
use frank_config::app::CompactionLimits;
use frank_settings::paths;
use frank_config::roots;
use frank_runtime::generation::{Catalog, Generation};
use frank_runtime::live::SettingsManager;
use frank_runtime::overrides::RunOverrides;
use frank_runtime::prompt::{PromptSections, PromptTexts, SYSTEM_FILE, section_len};
use frank_runtime::runtime;
use frank_runtime::runtime::setup::Setup;
use frank_runtime::runtime::setup::listing;
use frank_session::session::compaction;
use frank_settings::changes::ChangeRow;
use frank_settings::manager::{
    BashDomain, ChatDomain, DomainSubscription, PanelDomain, SettingsDomain, SettingsSnapshot,
};
use frank_settings::why::Why;
use frank_settings::{self as settings, Layer};
use frank_runtime::shared::Shared;
use frank_tool_api::api::ToolHost;
use frank_tools_lanes::tools::task::{self, Subagents};
use frank_tool_api::schema;
use frank_config::meta::{Apply, Category};
use frank_fmt::tokens::count_tokens_exact;
use frank_loader::brief::{BriefFill, Width, lane_brief};
use frank_loader::context::ContextFile;
use frank_loader::prompt::{ContextPlan, over_budget, plan_context};
use frank_loader::rules::RuleFile;
use frank_loader::skills::{self, RoleSkills, Skill};
use frank_loader::{Seat, Seats};
use frank_theme::chat_theme;
use frank_types::Message;
use crate::config_show_row::ShowRow;

pub use crate::roots_cmd::{RootsCommand, roots_command};
use crate::roots_cmd::{print_roots, roots_path};

/// The setup `config show` lists. The `--overlay` file goes into the same slot `--config` fills, so
/// the load applies it in the run's order (`Setup::layer`, then `apply_run_overrides`).
fn load_setup(cwd: PathBuf, trust_override: Option<bool>, overlay: Option<&Path>) -> Result<Setup> {
    settings::set_config_override(overlay)?;
    Setup::load_in(cwd, trust_override)
}

/// Which listing [`run`] prints.
#[derive(Clone, Copy)]
pub enum View<'a> {
    /// `config show`. Scripts parse its plain lines, so it never says when a change takes effect.
    /// `key` keeps only the row with that id, and `why` adds where that value comes from.
    Show { key: Option<&'a str>, why: bool },
    /// `config schema`: the same rows, each settings key with when a change to it takes effect.
    /// `prefix` keeps only the rows under it. `closest` picks the key an unknown prefix was
    /// probably meant to be.
    Schema {
        prefix: Option<&'a str>,
        closest: fn(&str, &[&str]) -> Option<String>,
    },
}

/// When a change to the settings key `id` takes effect, in the words of the `Apply` doc comments.
/// `None` when `id` is not a settings key.
fn takes_effect(id: &str) -> Option<&'static str> {
    settings::lookup(id).map(|meta| match meta.apply {
        Apply::Live => "as soon as /reload returns",
        Apply::NextTurn => "on the next turn after /reload",
        Apply::NewAgent => {
            "after /reload, when the next agent is built (a new session or a task child), never in a running agent"
        }
        Apply::NewProcess => "only when the process starts",
    })
}

/// What `config schema` adds to the plain line of `id`; empty when `id` is not a settings key.
fn takes_effect_note(id: &str) -> String {
    takes_effect(id).map_or_else(String::new, |when| format!(" [takes effect {when}]"))
}

/// Whether `id` is `prefix` or sits under it (`prefix.…`), so `lane` does not match
/// `lanes.maxDepth`. `None` keeps every id.
fn under_prefix(id: &str, prefix: Option<&str>) -> bool {
    let Some(prefix) = prefix else { return true };
    id.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The plain line of one `config_api::schema_json` row: its id, value and source in the
/// `config show` line shape, then when a change takes effect and any table-row `fields`.
fn schema_line(entry: &serde_json::Value) -> String {
    let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let value = match entry.get("value") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let source = entry.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let mut line = if id == "roots" {
        if value.is_empty() {
            "roots".to_owned()
        } else {
            format!("roots\n{value}")
        }
    } else if source.is_empty() {
        format!("{id} = {value}")
    } else {
        format!("{id} = {value} ({source})")
    };
    match entry.get("takes_effect").and_then(|v| v.as_str()) {
        Some(when) => line.push_str(&format!(" [takes effect {when}]")),
        None => line.push_str(&takes_effect_note(id)),
    }
    if let Some(fields) = entry.get("fields").filter(|fields| !fields.is_null()) {
        line.push_str(&format!(" fields={fields}"));
    }
    line
}

/// The plain line of one row: `id = value (source)`, or the `roots` heading and its lines.
fn plain_line(row: &ShowRow) -> String {
    if row.id == "roots" {
        if row.value.is_empty() {
            "roots".to_owned()
        } else {
            format!("roots\n{}", row.value)
        }
    } else if row.source.is_empty() {
        format!("{} = {}", row.id, row.value)
    } else {
        format!("{} = {} ({})", row.id, row.value, row.source)
    }
}

/// The row of `key` below a table setting, such as `modelRoles.reviewer`, which the listing prints only as part of
/// its table. `None` when nothing sets it.
fn table_row(setup: &Setup, key: &str) -> Result<Option<ShowRow>> {
    let doc = settings::config_api::get_json(&setup.agent_dir, &setup.loaded, Some(key))
        .map_err(anyhow::Error::msg)?;
    let row = doc["settings"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["id"] == key && !(row["value"] == "" && row["source"] == "builtin"));
    let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    Ok(row.map(|row| ShowRow {
        id: key.to_owned(),
        kind: "setting".to_owned(),
        value: text(&row["value"]),
        source: text(&row["source"]),
        project_settable: row["project_settable"] == true,
        r#type: String::new(),
        doc: String::new(),
        default: String::new(),
        scope: row["scope"].as_str().unwrap_or_default().to_owned(),
    }))
}

/// The lines `config show --why` prints under `row`: where its value is set, the reason, and its newest change.
fn why_lines(row: &ShowRow, why: &Why) -> Vec<String> {
    let mut lines = vec![match (&why.file, why.line) {
        (Some(file), Some(line)) => format!("  set at {file}:{line}"),
        (Some(file), None) => format!("  set in {file}"),
        (None, _) if row.kind != "setting" => "  not a settings key, so no settings file sets it".to_owned(),
        (None, _) if row.source == "builtin" => "  the built-in default: no settings file sets it".to_owned(),
        (None, _) if row.source == "app" => "  the app config's default: no settings file sets it".to_owned(),
        (None, _) => format!("  set by {}", row.source),
    }];
    match &why.reason {
        Some(reason) => lines.push(format!("  reason: {}", reason.replace('\n', "\n          "))),
        None => lines.push("  reason: none recorded".to_owned()),
    }
    lines.push(match &why.change {
        Some(change) => format!("  last change: {} in {}", change_line(change), change.file),
        None => "  last change: none recorded".to_owned(),
    });
    lines
}

/// One change-log row as `frank config changes` prints it: when, the key, its old and new value (`-` when empty)
/// and who made it.
pub fn change_line(row: &ChangeRow) -> String {
    let dash = |value: &str| if value.is_empty() { "-".to_owned() } else { value.to_owned() };
    format!("{}  {}: {} -> {}  [{}]", row.time, row.key, dash(&row.old), dash(&row.new), row.who)
}

/// Prints the settings keys, each as `id = value (origin)`, then the accounts. `defaultModel`
/// falls back to the app config's `defaultModel` (embedded `app.toml`, or `FRANK_APP_CONFIG` when
/// set) when no settings layer sets it, the same fallback a run uses; every other settings key shows
/// the settings layers alone.
///
/// `--json` prints one JSON document instead: `{"schema_version":1,"settings":[…]}` with every
/// row the plain output prints, values already masked and redacted before serialization. `--why` adds
/// a `why` object to it.
/// `view` says which listing this is and which rows it keeps; a key or prefix that matches no row
/// fails before any row is printed.
pub async fn run(
    trust_override: Option<bool>,
    overlay: Option<&Path>,
    json: bool,
    view: View<'_>,
) -> Result<()> {
    let setup = load_setup(std::env::current_dir()?, trust_override, overlay)?;
    let diagnostics = setup.selected_profile().diagnostics;
    if !diagnostics.is_empty() {
        for diagnostic in &diagnostics {
            eprintln!("error: {diagnostic}");
        }
        let requested = format!("profile `{}`", setup.loaded.settings.active_profile);
        let report = frank_runtime::runtime::setup::config_check::check(
            &setup.agent_dir,
            &setup.cwd.join(&setup.app.project_config_dir),
            Some(setup.seed()),
        );
        for finding in report
            .problems
            .iter()
            .filter(|line| line.contains(&requested))
        {
            eprintln!("config check: {finding}");
        }
    }
    let model = Catalog::load(&setup.agent_dir)
        .and_then(|catalog| runtime::default_model_opt(&setup.loaded, &setup.app, &catalog))
        .ok()
        .flatten();
    let compaction_line = model
        .as_ref()
        .and_then(|row| row.compaction_threshold_tokens)
        .map(|tokens| format!("compaction.thresholdTokens = {tokens} (model)"));
    let max_tokens_line = model
        .as_ref()
        .and_then(|row| row.model.max_tokens)
        .map(|tokens| format!("maxTokens = {tokens} (model)"));
    let mut gateways = frank_ai::catalog::gateways(&setup.agent_dir)?;
    for gateway in gateways.values_mut() {
        gateway.base_url = redact_url(&gateway.base_url);
        // The program stays visible; its arguments may carry a secret.
        for arg in gateway.credential_command.iter_mut().skip(1) {
            *arg = "<redacted>".to_owned();
        }
    }
    let gateways_line = if gateways.is_empty() {
        "gateways = {} (builtin)".to_string()
    } else {
        format!(
            "gateways = {} ({})",
            serde_json::to_string(&gateways)?,
            setup.agent_dir.join("models.toml").display()
        )
    };
    let providers = frank_ai::catalog::providers(&setup.agent_dir)?;
    // The rows the plain output prints, in print order. Built before anything is printed so a
    // `--key` miss fails without partial output; the plain branch below prints them unchanged.
    let mut rows: Vec<ShowRow> = Vec::new();
    // Skip a synthetic row whose id is already present in `rows`: the registry row wins, so
    // --json/--key ids stay unique (model-derived `compaction.thresholdTokens`/`maxTokens`
    // collide with registry ids). The plain branch below does not use this macro.
    macro_rules! synthetic {
        ($id:expr, $value:expr, $source:expr) => {{
            let id = $id.to_owned();
            if !rows.iter().any(|r| r.id == id) {
                rows.push(ShowRow {
                    id,
                    kind: $source.to_owned(),
                    value: $value,
                    source: $source.to_owned(),
                    project_settable: false,
                    r#type: String::new(),
                    doc: String::new(),
                    default: String::new(),
                    scope: String::new(),
                }.with_registry());
            }
        }};
        ($id:expr, $value:expr, $source:expr, $kind:expr) => {{
            let id = $id.to_owned();
            if !rows.iter().any(|r| r.id == id) {
                rows.push(ShowRow {
                    id,
                    kind: $kind.to_owned(),
                    value: $value,
                    source: $source.to_owned(),
                    project_settable: false,
                    r#type: String::new(),
                    doc: String::new(),
                    default: String::new(),
                    scope: String::new(),
                }.with_registry());
            }
        }};
    }
    // The plain listing prints none of these rows, so it does not build them.
    let plain = !json && matches!(view, View::Show { key: None, .. });
    let projected = if plain {
        Vec::new()
    } else {
        listing::projected_sections(&setup)?
    };
    for (_category, section) in projected {
        for projected in &section {
            rows.push(ShowRow {
                project_settable: projected.project_settable,
                kind: "setting".to_owned(),
                id: projected.view.id.clone(),
                value: projected.view.value.clone(),
                source: listing::settings_d_label(&setup, &projected.view.id)
                    .unwrap_or_else(|| projected.view.source.label().into_owned()),
                r#type: String::new(),
                doc: String::new(),
                default: String::new(),
                scope: String::new(),
            }.with_registry());
        }
        if _category == Category::Context
            && let Some(tokens) = model
                .as_ref()
                .and_then(|row| row.compaction_threshold_tokens)
        {
            synthetic!("compaction.thresholdTokens", tokens.to_string(), "model");
        }
        if _category == Category::Models {
            if let Some(tokens) = model.as_ref().and_then(|row| row.model.max_tokens) {
                synthetic!("maxTokens", tokens.to_string(), "model");
            }
            // `gateways` was redacted above, before this serialization.
            synthetic!(
                "gateways",
                serde_json::to_string(&gateways)?,
                if gateways.is_empty() {
                    "builtin".to_owned()
                } else {
                    setup
                        .agent_dir
                        .join("models.toml")
                        .display()
                        .to_string()
                },
                "catalog"
            );
            // The preset expansion has run, so a shipped provider is on only when it is not listed in
            // `disabledProviders`.
            for provider in &providers {
                let enabled = !setup
                    .global_only
                    .settings
                    .disabled_providers
                    .contains(&provider.id);
                synthetic!(
                    &format!("provider.{}.enabled", provider.id),
                    enabled.to_string(),
                    "enabledProviders",
                    "provider"
                );
            }
        }
    }
    let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let loaded = accounts::load(&setup.agent_dir, auth_dir)?;
    for account in &loaded.file.accounts {
        let source = match &account.credential {
            AccountCredential::Command { .. }
            | AccountCredential::Stored { .. }
            | AccountCredential::Env { .. } => {
                accounts::file_path(&setup.agent_dir)?.display().to_string()
            }
            AccountCredential::LoginFile { path } => path.display().to_string(),
            AccountCredential::Oauth { store } => store.display().to_string(),
        };
        synthetic!(
            &format!("account.{}", account.label),
            format!("provider={} source={source}", account.provider),
            "",
            "account"
        );
    }
    let roots_file = roots_path(&setup)?;
    let registry = roots::RootRegistry::load(&roots_file)?;
    if !registry.specs().is_empty() {
        let mut roots = String::new();
        for spec in registry.specs() {
            roots.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                spec.label,
                spec.cwd.display(),
                spec.profile,
                spec.session_id.as_deref().unwrap_or("")
            ));
        }
        synthetic!("roots", roots.trim_end_matches('\n').to_owned(), "", "roots");
    }
    let (key, why) = match view {
        View::Show { key, why } => (key, why),
        View::Schema { prefix, closest } => {
            let doc = match frank_settings::config_api::schema_json(
                &setup.agent_dir,
                &setup.loaded,
                prefix,
            ) {
                Ok(doc) => doc,
                Err(first_error) => {
                    // A schema_json that refuses an unmatched prefix runs before the synthetic
                    // rows are appended, so read unfiltered to check the combined listing.
                    let full = frank_settings::config_api::schema_json(
                        &setup.agent_dir,
                        &setup.loaded,
                        None,
                    )
                    .map_err(|_| anyhow::Error::msg(first_error))?;
                    serde_json::json!({
                        "schema_version": full.get("schema_version").cloned().unwrap_or_else(|| serde_json::json!(1)),
                        "settings": full.get("settings").and_then(|s| s.as_array()).into_iter().flatten()
                            .filter(|row| row.get("id").and_then(|id| id.as_str()).is_some_and(|id| under_prefix(id, prefix)))
                            .cloned().collect::<Vec<_>>(),
                    })
                }
            };
            let mut entries: Vec<serde_json::Value> = doc
                .get("settings")
                .and_then(|settings| settings.as_array())
                .cloned()
                .unwrap_or_default();
            // Synthetic rows (models/providers/accounts/roots) stay CLI-only and follow registry rows.
            for row in rows
                .iter()
                .filter(|row| row.kind != "setting" && under_prefix(&row.id, prefix))
            {
                if !entries
                    .iter()
                    .any(|entry| entry.get("id").and_then(|id| id.as_str()) == Some(row.id.as_str()))
                {
                    entries.push(serde_json::to_value(row)?);
                }
            }
            if entries.is_empty() {
                let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
                match prefix {
                    Some(prefix) => match closest(prefix, &ids) {
                        Some(key) => {
                            bail!("no settings key matches `{prefix}`; the closest key is `{key}`")
                        }
                        None => bail!("no settings key matches `{prefix}`"),
                    },
                    None => bail!("no settings keys to list"),
                }
            }
            if json {
                let schema_version = doc
                    .get("schema_version")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!(1));
                let document = serde_json::json!({
                    "schema_version": schema_version,
                    "settings": entries,
                });
                println!("{}", serde_json::to_string_pretty(&document)?);
            } else {
                let lines: Vec<String> = entries.iter().map(schema_line).collect();
                println!("{}", lines.join("\n"));
            }
            return Ok(());
        }
    };
    if let Some(key) = key {
        rows.retain(|row| row.id == key);
        if rows.is_empty() {
            rows.extend(table_row(&setup, key)?);
        }
        if rows.is_empty() {
            bail!("unknown key `{key}`");
        }
    }
    let why = match key {
        Some(key) if why => {
            let mut why = settings::why::why(&setup.loaded, &setup.agent_dir, key)?;
            // The change log holds the reason of a write to a YAML file, which gets no comment.
            if why.reason.is_none()
                && let Some(change) = &why.change
                && change.key == key
                && !change.why.is_empty()
            {
                why.reason = Some(change.why.clone());
            }
            Some(why)
        }
        _ => None,
    };
    if json || key.is_some() {
        if !json {
            // `--key` without `--json` prints the matching plain lines.
            for row in &rows {
                println!("{}", plain_line(row));
                for line in why.iter().flat_map(|why| why_lines(row, why)) {
                    println!("{line}");
                }
            }
            return Ok(());
        }
        // One document on stdout; diagnostics above stay on stderr.
        let mut document = serde_json::json!({"schema_version": 1, "settings": rows});
        if let Some(why) = &why {
            document["why"] = serde_json::to_value(why)?;
        }
        println!("{}", serde_json::to_string_pretty(&document)?);
        return Ok(());
    }
    // The whole plain `config show` listing.
    for (category, section) in listing::sections(&setup)? {
        println!("# {}: {}", category.label(), category.about());
        for row in &section {
            match listing::settings_d_label(&setup, &row.id) {
                Some(label) => println!("{} = {} ({label})", row.id, row.value),
                None => println!("{}", listing::line(row)),
            }
        }
        if category == Category::Context
            && let Some(line) = &compaction_line
        {
            println!("{line}");
        }
        if category == Category::Models {
            if let Some(line) = &max_tokens_line {
                println!("{line}");
            }
            println!("{gateways_line}");
            // The preset expansion has run, so a shipped provider is on only when it is not listed in
            // `disabledProviders`.
            for provider in &providers {
                let enabled = !setup
                    .global_only
                    .settings
                    .disabled_providers
                    .contains(&provider.id);
                println!(
                    "provider.{}.enabled = {enabled} (enabledProviders)",
                    provider.id
                );
            }
        }
    }
    runtime::setup::print_warnings(&loaded.warnings);
    for account in &loaded.file.accounts {
        let source = match &account.credential {
            AccountCredential::Command { .. }
            | AccountCredential::Stored { .. }
            | AccountCredential::Env { .. } => {
                accounts::file_path(&setup.agent_dir)?.display().to_string()
            }
            AccountCredential::LoginFile { path } => path.display().to_string(),
            AccountCredential::Oauth { store } => store.display().to_string(),
        };
        println!(
            "account.{} = provider={} source={source}",
            account.label, account.provider
        );
    }
    if !registry.specs().is_empty() {
        println!("roots");
        print_roots(&registry);
    }
    Ok(())
}

/// Prints the asset roots, nearest first, then each `paths.toml` key resolved against the agent
/// directory. The `sessionDirEnv` variable, when set, replaces the sessions directory as a run
/// resolves it.
pub async fn paths(trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let roots = assets::roots(&setup.app, &setup.agent_dir, &setup.cwd);
    for (index, root) in roots.iter().enumerate() {
        println!("root {} = {}", index + 1, root.display());
    }
    println!(
        "defaults = {}",
        assets::defaults_dir(&setup.app, &setup.agent_dir).display()
    );
    for (key, path) in paths::resolved(&roots, &setup.agent_dir).map_err(anyhow::Error::msg)? {
        let path = if key == paths::SESSION_DIR_KEY {
            runtime::setup::session_dir(
                None,
                &setup.app.session_dir_env,
                std::env::var(&setup.app.session_dir_env).ok().as_deref(),
                None,
                &setup.cwd,
                &path,
            )?
            .root
        } else {
            path
        };
        println!("{key} = {}", path.display());
    }
    Ok(())
}

/// Refuses a theme name the agent directory does not list, for `theme` and the `chat.*Theme` keys.
/// The settings picker offers the same names (`choices` in chat/cmd_settings.rs). `frank config set`
/// takes any text, and a chat that starts on an unknown name fails, so the name is checked here.
pub fn check_theme_value(agent_dir: &Path, id: &str, value: &str) -> Result<()> {
    let is_themes = settings::lookup(id)
        .is_some_and(|meta| matches!(meta.ty, frank_config::meta::SettingTy::Themes));
    if !is_themes {
        return Ok(());
    }
    let names = frank_theme::chat_theme::theme_names(agent_dir);
    let auto_allowed = id == "theme";
    let auto = frank_theme::chat_theme::AUTO_THEME;
    if names.iter().any(|name| name == value) && (auto_allowed || value != auto) {
        return Ok(());
    }
    bail!(
        "unknown theme `{value}` for {id}: the agent directory lists {}",
        names.join(", ")
    )
}

/// Checks the settings files and every profile and prints each problem with its file. Fails when
/// there is one.
pub fn check() -> Result<()> {
    let report = frank_runtime::runtime::setup::config_check::run()?;
    for problem in &report.problems {
        println!("problem: {problem}");
    }
    if !report.problems.is_empty() {
        bail!("{} problem(s) found", report.problems.len());
    }
    println!(
        "ok: {} settings file(s), {} profile(s)",
        report.files.len(),
        report.profiles.len()
    );
    Ok(())
}

/// Writes the shipped defaults into the defaults directory, or lists the files it would write with
/// `--dry-run`. The seats, briefs and base profile are copied by `frank init`, not here.
pub async fn seed(trust_override: Option<bool>, dry_run: bool) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let roots = assets::roots(&setup.app, &setup.agent_dir, &setup.cwd);
    if dry_run {
        for path in assets::seed_plan(&setup.app, &roots, &setup.agent_dir) {
            println!("would write {}", path.display());
        }
        return Ok(());
    }
    for path in assets::seed_defaults(&setup.app, &roots, &setup.agent_dir)? {
        println!("wrote {}", path.display());
    }
    Ok(())
}

/// Resolves one value as the global or the project layer resolves it, and prints the result.
pub async fn resolve_value(trust_override: Option<bool>, value: &str, project: bool) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let layer = if project {
        Layer::Project
    } else {
        Layer::Global
    };
    let timeout = Duration::from_millis(setup.loaded.settings.shell_command_timeout_ms);
    let resolved = settings::resolve(value, layer, timeout)
        .map_err(|reason| anyhow::anyhow!("!command failed: {reason}"))?;
    println!("{resolved}");
    Ok(())
}

/// The layer files a manager watches, and its first generation.
fn manager_for(setup: &Setup) -> Result<SettingsManager> {
    let project = setup
        .cwd
        .join(&setup.app.project_config_dir)
        .join(settings::FILE);
    let manager = SettingsManager::install(setup.global_file.clone(), project, setup.trusted)?;
    let current = manager.current();
    println!("revision {}", current.revision());
    Ok(manager)
}

/// Prints the changed keys of one generation with the value each now resolves to.
fn print_snapshot(setup: &Setup, snapshot: &SettingsSnapshot) {
    for key in snapshot.changes() {
        let value = settings::value_of(&snapshot.loaded().settings, &setup.app, key)
            .unwrap_or_else(|_| "(no reader)".to_owned());
        println!("revision {} {key}={value}", snapshot.revision());
    }
}

/// Reads once, then keeps printing revisions for `seconds` after the first change.
pub async fn reload(trust_override: Option<bool>, seconds: u64) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let manager = manager_for(&setup)?;
    if seconds == 0 {
        return Ok(());
    }
    let mut watched = manager.modified();
    for _ in 0..seconds.saturating_mul(4) {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let modified = manager.modified();
        if modified.is_none() || modified == watched {
            continue;
        }
        watched = modified;
        let snapshot = manager.reload()?;
        print_snapshot(&setup, &snapshot);
        if snapshot.revision() > 1 {
            return Ok(());
        }
    }
    Ok(())
}

/// Watches the layer files and prints each revision that changed one of the domain's keys.
pub async fn watch(
    trust_override: Option<bool>,
    poll_ms: u64,
    seconds: Option<u64>,
    domain: Option<&str>,
) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let manager = Arc::new(manager_for(&setup)?);
    let poll = Duration::from_millis(poll_ms.max(1));
    let mut watched = manager.modified();
    let deadline = seconds.map(|secs| SystemTime::now() + Duration::from_secs(secs));
    match domain {
        None => {
            let mut all = manager.subscribe();
            loop {
                if expired(deadline) {
                    return Ok(());
                }
                if let Some(snapshot) = all.recv_timeout(poll) {
                    print_snapshot(&setup, &snapshot);
                }
                watched = poll_reload(&manager, &mut watched)?;
            }
        }
        Some("bash") => watch_domain::<BashDomain>(&setup, &manager, poll, deadline).await,
        Some("chat") => watch_domain::<ChatDomain>(&setup, &manager, poll, deadline).await,
        Some("panel") => watch_domain::<PanelDomain>(&setup, &manager, poll, deadline).await,
        Some(other) => bail!("unknown domain {other}; use bash, chat or panel"),
    }
}

async fn watch_domain<D: SettingsDomain>(
    setup: &Setup,
    manager: &Arc<SettingsManager>,
    poll: Duration,
    deadline: Option<SystemTime>,
) -> Result<()> {
    let mut domain: DomainSubscription<D> = manager.subscribe_domain::<D>();
    let mut watched = manager.modified();
    loop {
        if expired(deadline) {
            return Ok(());
        }
        if let Some(snapshot) = domain.recv_timeout(poll) {
            print_snapshot(setup, &snapshot);
        }
        watched = poll_reload(manager, &mut watched)?;
    }
}

fn expired(deadline: Option<SystemTime>) -> bool {
    deadline.is_some_and(|deadline| SystemTime::now() >= deadline)
}

/// Reloads when a layer file was touched, and returns the timestamp now in force.
fn poll_reload(
    manager: &SettingsManager,
    watched: &mut Option<SystemTime>,
) -> Result<Option<SystemTime>> {
    let modified = manager.modified();
    if modified.is_some() && modified != *watched {
        *watched = modified;
        manager.reload()?;
    }
    Ok(modified)
}

/// What the next request carries, measured from the assembly `frank prompt dump` prints and from
/// the counts the footer already shows. No field is estimated twice: the prompt blocks and the tool
/// definitions are counted by the same calls the dump and `frank role show --loaded` use, and the
/// history by the compaction estimate a run uses to decide when to compact.
pub struct ContextReport {
    pub blocks: Vec<ContextBlock>,
    pub prompt_block_bytes: usize,
    /// The number `frank prompt dump` prints as its `total N bytes`.
    pub prompt_bytes: usize,
    pub prompt_tokens: usize,
    pub tool_count: usize,
    pub tool_bytes: usize,
    pub tool_tokens: usize,
    pub history_messages: usize,
    pub history_tokens: u64,
    pub history_chars_per_token: u64,
    pub model: String,
    pub window_tokens: Option<u64>,
    pub used_tokens: Option<u64>,
}

/// One prompt block, with the source label the dump prints for it.
pub struct ContextBlock {
    pub name: &'static str,
    pub source: String,
    pub bytes: usize,
    pub tokens: usize,
}

/// The live session's numbers, which only the chat knows: its model, its declared window, and the
/// last reply's total tokens, the figure the footer's context segment shows.
pub struct ContextLive {
    pub model: String,
    pub window_tokens: Option<u64>,
    pub used_tokens: Option<u64>,
}

/// `/context`: the request the next turn would send, measured from the same `build_dump` call
/// `frank prompt dump` makes, plus the session's own history.
pub async fn context_report(
    trust_override: Option<bool>,
    history: &[Message],
    live: ContextLive,
) -> Result<ContextReport> {
    let (dump, _, limits) = build_dump(trust_override, None, &RunOverrides::default(), 0).await?;
    let (blocks, prompt_block_bytes, prompt_bytes) = prompt_cost(&dump)?;
    let rendered = dump.sections.render();
    Ok(ContextReport {
        blocks,
        prompt_block_bytes,
        prompt_bytes,
        prompt_tokens: count_tokens_exact(&rendered),
        tool_count: schema::per_tool(&dump.definitions).len(),
        tool_bytes: schema::wire_json(&dump.definitions).len(),
        tool_tokens: schema::tokens(&dump.definitions),
        history_messages: history.len(),
        history_tokens: compaction::sum_estimates(history, &limits),
        history_chars_per_token: limits.chars_per_token,
        model: live.model,
        window_tokens: live.window_tokens,
        used_tokens: live.used_tokens,
    })
}

/// Prints every prompt block with its source and byte size, then the total. The total is the
/// blocks' bytes plus the two-byte blank line `PromptSections::render` puts between blocks, and the
/// command fails if that differs from the rendered prompt's length. `agent` names a role, and the
/// blocks are then the ones a child launched from its seat receives.
pub async fn prompt_dump(
    trust_override: Option<bool>,
    agent: Option<&str>,
    overrides: &RunOverrides,
) -> Result<()> {
    let depth = lane_depth()?;
    let (dump, max_bytes, _) = build_dump(trust_override, agent, overrides, depth).await?;
    // The root's dump prints each block's text; `--agent` stays header-only so its report is short.
    print_blocks(&dump, max_bytes, agent.is_none())
}

/// Runs profile `name` as a candidate prompt: its own instruction text must carry its canary, and
/// only then does `activeProfile` move to it. The profile that was selected is recorded as
/// last-good first, and nothing is written when the canary does not pass.
pub fn prompt_promote(name: &str, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let current = setup.selected_profile();
    if !current.diagnostics.is_empty() {
        bail!(
            "not promoting: the current profile has diagnostics, so it cannot be kept as last-good"
        );
    }
    let profiles = setup.profiles();
    let Some(candidate) = profiles.all().find(|profile| profile.name == name) else {
        match profiles.error(name) {
            Some(error) => bail!("{error}"),
            None => bail!("no profile named `{name}`"),
        }
    };
    let Some(canary) = candidate
        .canary
        .as_deref()
        .filter(|canary| !canary.is_empty())
    else {
        bail!(
            "profile `{name}` has no canary: a candidate prompt is a profile with a canary, not a live edit"
        );
    };
    let folder = format!("profiles/{name}/");
    let prompt = profiles
        .select(name)
        .instructions
        .iter()
        .filter(|instruction| instruction.source.contains(&folder))
        .map(|instruction| instruction.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !prompt.contains(canary) {
        bail!("canary did not pass: `{canary}` is not in the candidate prompt of profile `{name}`");
    }
    frank_settings::safe::record(&setup.agent_dir, &current)?;
    let mut edit = settings::Edit::new();
    edit.set("activeProfile", name.to_owned());
    settings::save_scope(&setup.global_file, &edit)?;
    println!(
        "promoted {name}: canary passed, activeProfile was {}",
        setup.loaded.settings.active_profile
    );
    Ok(())
}

/// The system prompt a run in this directory sends, as `/dump` writes it, with nothing added.
pub async fn prompt_dump_text(trust_override: Option<bool>) -> Result<String> {
    let (dump, _, _) = build_dump(trust_override, None, &RunOverrides::default(), 0).await?;
    let mut text = dump.sections.render();
    text.push('\n');
    Ok(text)
}

/// Reads the lane depth from the environment. Absent gives 0; present is parsed as u16.
fn lane_depth() -> Result<u16> {
    match std::env::var(LANE_DEPTH_ENV) {
        Ok(val) => val
            .parse::<u16>()
            .with_context(|| format!("invalid {LANE_DEPTH_ENV}={val:?}")),
        Err(std::env::VarError::NotPresent) => Ok(0),
        Err(err) => bail!("cannot read {LANE_DEPTH_ENV}: {err}"),
    }
}

/// One dump's blocks and the `contextMaxBytes` budget that bounds them.
async fn build_dump(
    trust_override: Option<bool>,
    agent: Option<&str>,
    overrides: &RunOverrides,
    depth: u16,
) -> Result<(Dump, usize, CompactionLimits)> {
    let mut setup = Setup::load(trust_override)?;
    setup.override_run(overrides);
    let setup = Arc::new(setup);
    let texts = Arc::new(PromptTexts::load(&setup.agent_dir, setup.seed())?);
    let shared = Arc::new(Shared::load(setup.clone())?);
    let generation = shared.generation();
    // The dump describes the configured row whether or not it is usable: its route is built with no
    // disabled list, as before.
    let row = match runtime::default_model_opt(&setup.loaded, &setup.app, &generation.catalog)? {
        Some(row) => row,
        None => bail!(runtime::no_credential(&setup.agent_dir, None)?),
    };
    let thinking = setup.loaded.settings.default_thinking_level;
    let cooldown = setup
        .global_only
        .settings
        .get::<settings::providers::AccountsSettings>()
        .cooldown_policy();
    let route = accounts::route_for_row(
        &row,
        &generation.accounts,
        &setup.agent_dir,
        None,
        cooldown,
        &[],
    )?;
    let subagents = Subagents::new(
        shared.clone(),
        Rc::new(RefCell::new(route)),
        thinking,
        chat_theme::default_task_look()?,
    );
    let names = runtime::setup::offered_names(
        &generation,
        None,
        None,
        overrides,
        &subagents,
        !overrides.no_subagents,
        overrides.plan,
        false,
    )?;
    // The request's host carries the run's gate (chat.rs `surface`); the prompt host alone has none.
    let mut host = runtime::root_prompt_host(&setup, &row)?;
    (host.filter, host.read_scope) = runtime::setup::tool_gate(&setup, overrides)?;
    let project_config = setup.project_config();
    let inputs = Inputs {
        setup: setup.as_ref(),
        overrides,
        generation: generation.as_ref(),
        names: &names,
        depth,
        host: &host,
        subagents: &subagents,
        texts: Arc::clone(&texts),
        custom_prompt: runtime::setup::override_file(
            SYSTEM_FILE,
            project_config.as_deref(),
            &setup.agent_dir,
        )?,
        custom_path: runtime::setup::override_file_path(
            SYSTEM_FILE,
            project_config.as_deref(),
            &setup.agent_dir,
        ),
        template_path: runtime::template_path(setup.as_ref(), None),
        append_path: runtime::root_append_path(setup.as_ref()),
    };
    let dump = match agent {
        Some(name) => role_dump(&inputs, name)?,
        None => root_dump(&inputs)?,
    };
    Ok((
        dump,
        setup.loaded.settings.context_max_bytes,
        setup.app.compaction,
    ))
}

/// What `frank prompt` gathers once for both paths: the run's tool names, the host they take their
/// window from, and the two override files, so a role's dump reads the same setup the root's does.
struct Inputs<'a> {
    setup: &'a Setup,
    overrides: &'a RunOverrides,
    generation: &'a Generation,
    names: &'a [frank_types::ToolName],
    depth: u16,
    host: &'a ToolHost<frank_runtime::SessionServices>,
    subagents: &'a Rc<Subagents>,
    custom_prompt: Option<String>,
    custom_path: Option<PathBuf>,
    /// The root seat folder's `system.md` a run would render as its preamble, when neither
    /// `--system-prompt` nor `SYSTEM.md` applies.
    template_path: Option<PathBuf>,
    append_path: Option<PathBuf>,
    /// The prompt texts this dump's sections and context budget read, loaded once by `build_dump`.
    texts: Arc<PromptTexts>,
}

/// One dump's blocks, the file each block came from, and the context plan its byte budget made.
struct Dump {
    definitions: Vec<frank_tool_api::api::ToolDefinition>,
    sections: PromptSections,
    sources: HashMap<&'static str, String>,
    files: Vec<ContextFile>,
    plan: ContextPlan,
    texts: Arc<PromptTexts>,
}

impl Inputs<'_> {
    /// The source line of each block. `addendum` names the file the appended text came from, and
    /// `rules` the rule files behind `generic_rules` (always-apply) and `role_rules` (the rest).
    fn sources(
        &self,
        definitions: &[frank_tool_api::api::ToolDefinition],
        plan: &ContextPlan,
        listed: &[Skill],
        rules: &[RuleFile],
        addendum: Option<&Path>,
    ) -> HashMap<&'static str, String> {
        let active = frank_runtime::tool_table::prompt_tools(definitions);
        let mut sources = block_sources(
            &active.selected,
            self.setup
                .loaded
                .settings
                .get::<frank_settings::tools::ToolsSettings>()
                .work_mode,
        );
        let custom_used = self
            .custom_prompt
            .as_deref()
            .filter(|text| !text.is_empty())
            .and(self.custom_path.as_deref());
        sources.insert(
            "preamble",
            custom_used.map_or_else(
                || {
                    self.template_path.as_ref().map_or_else(
                        || "texts/preamble_root.md".to_owned(),
                        |path| path.display().to_string(),
                    )
                },
                |path| path.display().to_string(),
            ),
        );
        // The addendum carries the root seat folder's append.md and the active profile's
        // instruction files, so its source names both: a profile's own text must be visible in the dump.
        let mut addendum_sources: Vec<String> = addendum
            .map(|path| path.display().to_string())
            .into_iter()
            .collect();
        addendum_sources.extend(
            self.setup
                .selected_profile()
                .instructions
                .iter()
                .map(|instruction| instruction.source.clone()),
        );
        if !addendum_sources.is_empty() {
            sources.insert("addendum", addendum_sources.join(", "));
        }
        let mut context_sources = vec![
            "texts/project_context.md, texts/project_instruction.md".to_owned(),
        ];
        context_sources.extend(
            plan.files
                .iter()
                .map(|file| file.path.display().to_string()),
        );
        sources.insert("project_context", context_sources.join(", "));
        let entries: Vec<&Skill> = listed
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
            .collect();
        if !entries.is_empty() {
            let paths: Vec<String> = entries
                .iter()
                .map(|skill| skill.file_path.display().to_string())
                .collect();
            sources.insert(
                "skills",
                format!("texts/skills.md, {}", paths.join(", ")),
            );
        }
        let playbook_dirs = runtime::setup::playbook_dirs(self.setup);
        if !playbook_dirs.is_empty() {
            let dirs: Vec<String> = playbook_dirs
                .iter()
                .map(|dir| dir.display().to_string())
                .collect();
            sources.insert("playbooks", dirs.join(", "));
        }
        for (block, always) in [("generic_rules", true), ("role_rules", false)] {
            let paths: Vec<String> = rules
                .iter()
                .filter(|rule| rule.always_apply == always)
                .map(|rule| rule.source.display().to_string())
                .collect();
            if !paths.is_empty() {
                sources.insert(block, paths.join(", "));
            }
        }
        sources.insert(
            "plan",
            self.setup
                .loaded
                .settings
                .get::<PlanSettings>()
                .instruction
                .clone(),
        );
        sources.insert(
            "subagent_depth",
            "FRANK_LANE_DEPTH, task.maxRecursionDepth".to_owned(),
        );
        if let Some(label) = frank_runtime::loaded_root::handoff_note_label(self.setup) {
            sources.insert("handoff_note", label);
        }
        sources
    }
}

/// The root prompt's blocks: the setup's own context files, the skills the root seat's
/// `skills.toml` selects, and the rules files, whose always-apply rules form `generic_rules`.
fn root_dump(inputs: &Inputs<'_>) -> Result<Dump> {
    let setup = inputs.setup;
    let mut warnings = Vec::new();
    let rules = runtime::setup::load_rules(
        &setup.agent_dir,
        setup.project_config().as_deref(),
        &mut warnings,
    );
    let root_skills = runtime::root_skills(inputs.generation, &mut warnings);
    let (definitions, _) = setup.definitions(
        inputs.names,
        inputs.host,
        Some(Rc::clone(inputs.subagents)),
        inputs.depth,
        None,
        None,
        &frank_tools_lanes::tools::yield_tool::LastAssistantText::new(),
        None,
        Vec::new(),
        &[],
        "prompt-dump",
        None,
        Default::default(),
        Some(&inputs.generation.catalog),
        Some(Arc::from(root_skills.catalog.as_slice())),
        Arc::from(rules.as_slice()),
    )?;
    runtime::setup::print_warnings(&inputs.generation.resource_warnings);
    let doc_pages = setup.doc_pages(None, &mut warnings);
    runtime::setup::print_warnings(&warnings);
    let files = frank_runtime::context_sections::root_context_files(setup);
    let plan = plan_context(&files, setup.loaded.settings.context_max_bytes, |files, marker| {
        section_len(files, marker, &inputs.texts)
    });
    let mut sections = runtime::system_prompt(
        setup,
        &definitions,
        &root_skills.listed,
        &rules,
        None,
        inputs.overrides,
        doc_pages.as_deref(),
        None,
    )?;
    sections = frank_runtime::runtime::mode_sections(
        setup,
        &setup.loaded.settings,
        sections,
        inputs.overrides.plan,
        false,
        inputs.depth,
    )?;
    runtime::finish_root(setup, inputs.host, &definitions, &mut sections, &inputs.texts);
    let sources = inputs.sources(
        &definitions,
        &plan,
        &root_skills.listed,
        &rules,
        inputs.append_path.as_deref(),
    );
    Ok(Dump {
        definitions,
        sections,
        sources,
        files,
        plan,
        texts: Arc::clone(&inputs.texts),
    })
}

/// The blocks a child launched from role `name` receives: its own skills, context files and rules,
/// with `§ Role` appended, each block naming the file it came from. Any seat but the root's gets the
/// tool list a new lane of that seat gets: `tools.laneLazy` deferred and its extension tools added.
/// MCP tools are not listed, since a dump starts no server.
fn role_dump(inputs: &Inputs<'_>, name: &str) -> Result<Dump> {
    let setup = inputs.setup;
    let roots = setup.role_roots();
    let seats = Seats::load(&roots);
    let mut warnings = seats.diagnostics.clone();
    warnings.extend(inputs.generation.resource_warnings.iter().cloned());
    let seat = seats
        .seats
        .iter()
        .find(|seat| seat.name == name)
        .with_context(|| {
            format!(
                "no role named `{name}`; loaded: {}",
                seats
                    .seats
                    .iter()
                    .map(|seat| seat.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let role_skills: RoleSkills = skills::for_role(
        &inputs.generation.skills,
        seat.spec.skills_autoload.as_deref(),
        seat.skills_catalog.as_deref(),
        &mut warnings,
    );
    let all_rules = runtime::setup::load_rules(
        &setup.agent_dir,
        setup.project_config().as_deref(),
        &mut warnings,
    );
    let definition_rules = Arc::from(all_rules.as_slice());
    let role_rules = frank_runtime::prompt::seat_rules(
        all_rules,
        seat.rules.as_deref(),
        seat.persona_mode,
        seat.always_rules,
        &mut warnings,
    );
    let files = frank_runtime::context_sections::context_files_for_seat(setup, seat);
    // A role dump is the child this agent would launch, so its definitions are built at the child's
    // depth, as a live child's are (chat.rs lane_surface passes its own depth to `definitions`).
    let child_depth = inputs.depth + 1;
    let tool_names = runtime::setup::offered_names(
        inputs.generation,
        Some(seat),
        Some(child_depth),
        inputs.overrides,
        inputs.subagents,
        !inputs.overrides.no_subagents,
        inputs.overrides.plan,
        false,
    )?;
    let lane = seat.name != frank_tool_api::ROOT_ROLE;
    if lane {
        runtime::mark_new_lane(inputs.host);
    }
    // The seat's `output` schema, parsed as a live child's is (chat.rs lane_surface).
    let output = seat
        .output
        .as_ref()
        .map(|schema| {
            frank_tools_lanes::tools::yield_tool::OutputSchema::parse(schema)
                .map_err(|reason| anyhow::anyhow!("seat `{}`: output: {reason}", seat.name))
        })
        .transpose()?;
    let (mut definitions, _) = setup.definitions(
        &tool_names,
        inputs.host,
        Some(Rc::clone(inputs.subagents)),
        child_depth,
        None,
        output.as_ref(),
        &frank_tools_lanes::tools::yield_tool::LastAssistantText::new(),
        None,
        Vec::new(),
        &[],
        "prompt-dump",
        None,
        Default::default(),
        Some(&inputs.generation.catalog),
        Some(Arc::from(role_skills.catalog.as_slice())),
        definition_rules,
    )?;
    let doc_pages = setup.doc_pages(seat.spec.prompt_docs.as_deref(), &mut warnings);
    runtime::setup::print_warnings(&warnings);
    let role_body = if seat.spec.prompt_fragments.is_empty() {
        seat.body.clone()
    } else {
        seat.spec.prompt_fragments.join("\n\n")
    };
    let role_body = frank_loader::template::render_factory(
        &role_body,
        setup.loaded.settings.get::<settings::factory::FactorySettings>().enabled,
    );
    let extra = format!("§ Role\n{role_body}");
    let sections = runtime::build_prompt(
        setup,
        &definitions,
        &role_skills.listed,
        &files,
        &role_rules,
        Some(&extra),
        inputs.overrides,
        doc_pages.as_deref(),
        Some(seat),
        frank_tools_lanes::tools::task::seat_delegation(
            seat,
            setup
                .loaded
                .settings
                .get::<frank_settings::prompt::PromptSettings>()
                .default_level(),
        ) != frank_types::Delegation::Off,
        None,
    )?;
    // A launched child never plans (chat.rs new_lane builds its overrides without plan), so --plan does not apply.
    let mut sections = frank_runtime::runtime::mode_sections(
        setup,
        &setup.loaded.settings,
        sections,
        false,
        false,
        child_depth,
    )?;
    let plan = plan_context(&files, setup.loaded.settings.context_max_bytes, |files, marker| {
        section_len(files, marker, &inputs.texts)
    });
    let addendum = agent_md(seat, name);
    let mut sources = inputs.sources(
        &definitions,
        &plan,
        &role_skills.listed,
        &role_rules,
        Some(Path::new(&addendum)),
    );
    sources.insert(
        "preamble",
        runtime::template_path(setup, Some(seat)).map_or_else(
            || "texts/preamble.md".to_owned(),
            |path| path.display().to_string(),
        ),
    );
    if lane {
        // As build.rs does for a lane: the seat's grants behind the gate, none for a reader seat.
        let reader_roles = &setup.loaded.settings.get::<ToolsSettings>().reader_roles;
        let grants: &[String] = if task::is_reader(seat, reader_roles) {
            &[]
        } else {
            &seat.extension_tools
        };
        let mut direct = runtime::finish_grants(
            setup,
            inputs.host,
            &definitions,
            grants,
            &mut sections,
            &inputs.texts,
        );
        inputs.host.filter.retain_injected(&mut direct);
        definitions.extend(direct.into_iter().map(|tool| frank_tool_api::api::ToolDefinition {
            tool,
            prompt_snippet: None,
        }));
    }
    Ok(Dump {
        definitions,
        sections,
        sources,
        files,
        plan,
        texts: Arc::clone(&inputs.texts),
    })
}

/// The `agent.md` a role's `§ Role` block came from: the role folder's own file, else the shipped
/// copy the build embedded.
fn agent_md(seat: &Seat, name: &str) -> String {
    seat.dir.as_ref().map_or_else(
        || format!("assets/roles/{name}/agent.md"),
        |dir| dir.join("agent.md").display().to_string(),
    )
}

/// Prints `dump`'s blocks, each with its source and byte size, then the totals, the `contextMaxBytes`
/// check and the fingerprint. Both paths end here, so the root's report and a role's cannot drift.
fn print_blocks(dump: &Dump, max_bytes: usize, text: bool) -> Result<()> {
    let (blocks, block_bytes, total) = prompt_cost(dump)?;
    // `prompt_cost` keeps the non-empty sections in order, so the texts line up with `blocks`.
    let texts = dump.sections.0.iter().filter(|section| !section.text.is_empty());
    for (block, section) in blocks.iter().zip(texts) {
        println!("## {} ({}) {} bytes", block.name, block.source, block.bytes);
        if let (Some(marker), "project_context") = (&dump.plan.marker, block.name) {
            println!("marker: {marker}");
        }
        if text {
            println!("{}", section.text);
        }
    }
    let separators = 2 * blocks.len().saturating_sub(1);
    println!("total {total} bytes = {block_bytes} block bytes + {separators} separator bytes");
    let rows = schema::per_tool(&dump.definitions);
    let wire = schema::wire_json(&dump.definitions);
    println!("tools {} schemas, {} bytes, {} tokens", rows.len(), wire.len(), schema::tokens(&dump.definitions));
    let mut per_tool_bytes = 0usize;
    for (name, bytes, tokens) in &rows { println!("  tool {name}: {bytes} bytes, {tokens} tokens"); per_tool_bytes += bytes; }
    println!("  tool overhead: {} bytes", wire.len().saturating_sub(per_tool_bytes));
    let active = frank_runtime::tool_table::prompt_tools(&dump.definitions);
    for name in &active.selected {
        let mode = if active.devices.contains(name) {
            "device"
        } else {
            "schema"
        };
        let purpose = active.snippets.get(name).copied().unwrap_or("");
        println!("  {name} ({mode}): {purpose}");
    }
    let rendered = dump.sections.render();
    if let Some(over) = over_budget(&dump.files, &dump.plan, max_bytes, |files, marker| {
        section_len(files, marker, &dump.texts)
    }) {
        let outcome = if over.trimmed {
            "a run trims it to fit"
        } else {
            "a run leaves the block out of the prompt"
        };
        bail!(
            "prompt block {} is {} bytes, over its {}-byte budget (contextMaxBytes); {outcome}, so shorten the context files or raise contextMaxBytes",
            over.section,
            over.actual,
            over.budget
        );
    }
    let hex = frank_types::prompt_fingerprint(
        &rendered,
        dump.definitions
            .iter()
            .filter(|definition| definition.tool.offered())
            .map(|definition| definition.tool.definition()),
    );
    println!("fingerprint {hex}");
    Ok(())
}

/// The source line a dump prints for the block `name`: the files or folders it was built from, or
/// the block's own name when the assembler emitted a block no source entry covers, so a block the
/// sources map has not caught up with still prints its size instead of failing the whole dump.
fn source_of<'a>(dump: &'a Dump, name: &'static str) -> &'a str {
    dump.sources.get(name).map_or(name, String::as_str)
}

/// The blocks a dump prints, with their bytes and tokens, the block bytes alone, and the total the
/// dump prints: blocks plus the two-byte separator `PromptSections::render` puts between them. The
/// total is checked against the rendered prompt's own length, so `/context` reports the byte count
/// `frank prompt dump` prints rather than a second arithmetic of its own.
fn prompt_cost(dump: &Dump) -> Result<(Vec<ContextBlock>, usize, usize)> {
    let mut blocks = Vec::new();
    for section in dump
        .sections
        .0
        .iter()
        .filter(|section| !section.text.is_empty())
    {
        let source = source_of(dump, section.name);
        blocks.push(ContextBlock {
            name: section.name,
            source: source.to_owned(),
            bytes: section.text.len(),
            tokens: count_tokens_exact(&section.text),
        });
    }
    let block_bytes: usize = blocks.iter().map(|block| block.bytes).sum();
    let total = block_bytes + 2 * blocks.len().saturating_sub(1);
    let rendered_len = dump.sections.render().len();
    if total != rendered_len {
        bail!(
            "prompt blocks sum to {total} bytes, but the rendered prompt is {rendered_len} bytes"
        );
    }
    Ok((blocks, block_bytes, total))
}

/// The playbook a `--brief` names, and the sections the command line fills for it. A section left
/// out renders nothing, so a skeleton's own guidance stands alone.
#[derive(Clone, Copy, Debug, Default)]
pub struct NamedBrief<'a> {
    pub playbook: Option<&'a str>,
    pub target: Option<&'a str>,
    pub change: Option<&'a str>,
    pub acceptance: Option<&'a str>,
}

/// Prints the assignment one child of `role` would receive, filled for one launch. The orders come
/// from the role folder, so a parent can read what a child gets before it spends one. `named` fills
/// the brief from a playbook's skeleton instead of taking the whole brief in `goal`.
pub async fn prompt_brief(
    trust_override: Option<bool>,
    role: &str,
    goal: Option<&str>,
    named: &NamedBrief<'_>,
    delegable: Option<&str>,
    overrides: &RunOverrides,
) -> Result<()> {
    let mut setup = Setup::load(trust_override)?;
    setup.override_run(overrides);
    let seats = Seats::load(&setup.role_roots());
    runtime::setup::print_warnings(&seats.diagnostics);
    let Some(seat) = seats.seats.iter().find(|seat| seat.name == role) else {
        let mut names: Vec<&str> = seats.seats.iter().map(|seat| seat.name.as_str()).collect();
        names.sort_unstable();
        bail!(
            "unknown role: \"{role}\". Available roles: {}.",
            names.join(", ")
        );
    };
    let globals = setup.loaded.settings.template_globals();
    let seed = assets::seed_dir(&setup.loaded.settings)?;
    let task_settings = setup.loaded.settings.get::<TaskSettings>();
    let goal = crate::brief_playbook::brief_goal_text(named, goal, role, &task_settings, &setup, &seed, &globals)?;
    let delegable = delegable.filter(|scope| !scope.trim().is_empty());
    let width = task::width_launch(task::WidthLaunchInputs {
        catalog: frank_runtime::tool_table::catalog(),
        seat,
        defaults: &runtime::setup::resolve_tool_names(&setup.loaded.settings.default_tools)?,
        reader_roles: &setup.loaded.settings.get::<ToolsSettings>().reader_roles,
        depth: 0,
        max_depth: task_settings.max_recursion_depth,
        asked: Width::default(),
        counts: task_settings.width.into(),
        loaded: &seats,
        enabled: &setup.loaded.settings.enabled_agents,
        factory: setup.loaded.settings.get::<settings::factory::FactorySettings>().enabled,
    })
    .map(|launch| frank_loader::brief::width_line(&launch));
    let child_has_task = task::child_tool_names(
        frank_runtime::tool_table::catalog(),
        seat,
        &runtime::setup::resolve_tool_names(&setup.loaded.settings.default_tools)?,
        &setup.loaded.settings.get::<ToolsSettings>().reader_roles,
        1,
        task_settings.max_recursion_depth,
    )
    .contains(&task::NAME);
    let reader_roles = &setup.loaded.settings.get::<ToolsSettings>().reader_roles;
    let review_seat = &setup.loaded.settings.get::<LanesSettings>().review_seat;
    let level = setup.loaded.settings.get::<PromptSettings>().delegation;
    let mut panel_lines = Vec::new();
    if child_has_task {
        for panel_seat in &seats.seats {
            let review = panel_seat.name == *review_seat;
            let models = if review {
                task_settings.review_panel(&panel_seat.name)
            } else {
                task_settings.panel(&panel_seat.name)
            };
            let needed = if review { 1 } else { 2 };
            if models.len() >= needed
                && task::reviewers_line_applies(
                    seat,
                    &seats.seats,
                    &panel_seat.name,
                    task::seat_delegation(seat, level),
                    reader_roles,
                    &setup.loaded.settings.enabled_agents,
                    setup.loaded.settings.get::<settings::factory::FactorySettings>().enabled,
                )
            {
                panel_lines.push(frank_loader::brief::reviewers_line(&panel_seat.name, models, review));
            }
        }
    }
    let reviewers = (!panel_lines.is_empty()).then(|| panel_lines.join("\n"));
    let goal = match task::research_section_of(task::ResearchSectionInputs {
        catalog: frank_runtime::tool_table::catalog(),
        agent_dir: &setup.agent_dir,
        seed: setup.seed(),
        seat,
        defaults: &runtime::setup::resolve_tool_names(&setup.loaded.settings.default_tools)?,
        reader_roles,
        max_depth: task_settings.max_recursion_depth,
        task: task_settings,
        factory: globals.factory,
    })? {
        Some(section) => format!("{goal}\n{section}"),
        None => goal,
    };
    println!(
        "{}",
        lane_brief(
            seat.dir.as_deref(),
            &seat.name,
            &setup.agent_dir,
            &setup.loaded.settings.roles_dir,
            &seed,
            &BriefFill {
                goal: &goal,
                delegable,
                may_spawn: width.is_some(),
                width: width.as_deref(),
                reviewers: reviewers.as_deref(),
            },
            &globals,
        )?
    );
    Ok(())
}

/// The source of each built-in block, keyed by section name. The tools block is always
/// `tools.md`: `tools_none.md` is the text it fills in when no selected tool has a snippet. The
/// rules list follows `prompt::rules`: `bash_file_ops.md` when bash is the only file lister, then
/// `rules.md`. `preamble`, `addendum`, `project_context` and `skills` are added by
/// the caller, which knows the override and context paths.
fn block_sources(
    selected: &[&str],
    work_mode: frank_settings::tools::WorkMode,
) -> HashMap<&'static str, String> {
    let bash_only = selected.contains(&"bash")
        && !["grep", "find", "ls"]
            .iter()
            .any(|tool| selected.contains(tool));
    let mut rules = Vec::new();
    if bash_only {
        rules.push("texts/bash_file_ops.md");
    }
    rules.push("texts/rules.md");
    HashMap::from([
        ("tools", "texts/tools.md".to_owned()),
        (
            "work_mode",
            format!("texts/work_mode_{}.md", work_mode.name()),
        ),
        ("rules", rules.join(" + ")),
        ("delegation", "texts/delegation.md".to_owned()),
        ("docs", "texts/docs.md + docs index".to_owned()),
        ("cwd", "process working directory".to_owned()),
        (
            "reply_language",
            "texts/reply_language.md".to_owned(),
        ),
    ])
}
