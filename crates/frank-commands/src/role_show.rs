//! `frank role show <role>`: the role folder's resolved spec with each field's source, and, with
//! `--loaded`, what the seat loaded: one row per file, its byte count and its exact token count.
//!
//! The folder parsing is the loader's (`frank_loader::folder`); this module is the command surface.
//! The `--loaded` rows come from `frank_runtime::loaded::manifest`, the function the daemon's panel
//! feed and the chat's strip call too, so a number in the panel is a number printed here. Token
//! counts are cached by label, modified time and length, so a second `--loaded` run does not
//! re-encode an unchanged file. The root seat's rows are the prompt blocks `frank prompt dump`
//! prints.
//!
//! Source: old Frank's `frank role show` at earlier Frank b134a9536
//! (`frank_cli/src/role_show.rs`, both the plain and the `--loaded` branches).

use std::io::{self, Write};
use std::sync::Arc;

use anyhow::{Result, bail};
use frank_ai::catalog::{self, ModelRow};
use frank_runtime::generation;
use frank_runtime::loaded::{self, Host, unknown_role_problems};
use frank_runtime::runtime::setup::Setup;
use frank_loader::{RoleFolder, scan};
use frank_types::ThinkingLevel;
use frank_types::loader::LoadedManifest;
use std::path::Path;
pub use crate::role_skip::folded_skip_reason;

/// Prints the role report. An unknown role, or a role folder without `agent.md`, is an error: the
/// command exits non-zero and the diagnostics go to stderr.
pub fn run(name: &str, loaded: bool, trust_override: Option<bool>, json_mode: bool) -> Result<()> {
    let report = if json_mode {
        json(name, loaded, trust_override)?
    } else {
        text(name, loaded, trust_override, None)?
    };
    match io::stdout().lock().write_all(report.as_bytes()) {
        Ok(()) => Ok(()),
        // A reader that closed the pipe (`frank role show root | head`) is not a failure.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The folder that runs for role `name`. `scan` is ascending precedence, so the last folder of a
/// name is the one that runs.
fn picked<'a, E>(folders: &'a [Result<RoleFolder, E>], name: &str) -> Option<&'a RoleFolder> {
    folders
        .iter()
        .rev()
        .filter_map(|folder| folder.as_ref().ok())
        .find(|folder| folder.name == name)
}

/// The `maxToolCalls` cap the named seat sets. It reads the seats a spawn resolves against (the
/// role folders plus the plugin agent dirs, first match by name, as `Orch::resolve` takes it), so the
/// cap shown is the one `build.rs` enforces. `Ok(None)` when no seat has the name or sets no cap.
pub fn max_tool_calls(name: &str, trust_override: Option<bool>) -> Result<Option<u32>> {
    let setup = Setup::load(trust_override)?;
    let seats = frank_loader::Seats::load_with(
        &setup.role_roots(),
        &generation::plugin_agent_dirs(&setup)?,
    );
    Ok(seats.seats.iter().find(|seat| seat.name == name).and_then(|seat| seat.max_tool_calls))
}

/// The report for role `name`, ending in a newline; `roles_dir` overrides the live `rolesDir`.
pub fn text(name: &str, loaded: bool, trust_override: Option<bool>, roles_dir: Option<&str>) -> Result<String> {
    let setup = Arc::new(Setup::load(trust_override)?);
    let mut roots = setup.role_roots();
    if let Some(roles) = roles_dir { roots.roles = roles.to_owned(); }
    let selected = setup.selected_profile();
    let profile_model = selected
        .profile
        .models
        .get(name)
        .and_then(|rows| rows.first())
        .map(|row| {
            let expanded =
                frank_loader::models::expand_alias(row, &setup.loaded.settings.model_roles);
            let model_display = match (&expanded, row) {
                (Some(resolved), raw) if resolved != raw => format!("{resolved} ({raw})"),
                (Some(resolved), _) => resolved.clone(),
                (None, raw) => format!("{raw} (no modelRoles row)"),
            };
            let model_id = expanded.unwrap_or_else(|| row.clone());
            (
                model_display,
                format!("profile:{}", selected.name),
                model_id,
            )
        });
    let mut problems = Vec::new();
    let folders = scan(&roots, &mut problems);
    let role = picked(&folders, name);
    if role.is_none() && name != frank_tool_api::ROOT_ROLE {
        problems.extend(unknown_role_problems(&roots, name));
        bail!("{}", problems.join("\n"));
    }
    let mut text = if loaded {
        render_loaded(&loaded::manifest(&Host::new(setup.clone()), name))
    } else {
        match role {
            Some(folder) => render_spec(
                folder,
                profile_model,
                &setup.loaded.settings,
                &setup.agent_dir,
            ),
            None => {
                problems.push("no root role folder".to_owned());
                String::new()
            }
        }
    };
    text.push_str(&lines(&problems));
    Ok(text)
}

/// The report for role `name` as JSON.
pub fn json(name: &str, loaded: bool, trust_override: Option<bool>) -> Result<String> {
    json_of(Arc::new(Setup::load(trust_override)?), name, loaded)
}

/// `json` from a quiet load: no message hub and no warnings. A caller whose run must not create
/// `$agent/msg` reads its role baselines through here.
pub fn json_quiet(name: &str, loaded: bool, trust_override: Option<bool>) -> Result<String> {
    let cwd = std::env::current_dir()?;
    json_of(Arc::new(Setup::load_quiet_in(cwd, trust_override)?), name, loaded)
}

/// The JSON report for role `name` from a setup the caller has loaded.
fn json_of(setup: Arc<Setup>, name: &str, loaded: bool) -> Result<String> {
    let selected = setup.selected_profile();
    let profile_model = selected
        .profile
        .models
        .get(name)
        .and_then(|rows| rows.first())
        .map(|row| {
            let expanded =
                frank_loader::models::expand_alias(row, &setup.loaded.settings.model_roles);
            let model_display = match (&expanded, row) {
                (Some(resolved), raw) if resolved != raw => format!("{resolved} ({raw})"),
                (Some(resolved), _) => resolved.clone(),
                (None, raw) => format!("{raw} (no modelRoles row)"),
            };
            let model_id = expanded.unwrap_or_else(|| row.clone());
            (
                model_display,
                format!("profile:{}", selected.name),
                model_id,
            )
        });
    let mut problems = Vec::new();
    let folders = scan(&setup.role_roots(), &mut problems);
    let role = picked(&folders, name);
    if role.is_none() && name != frank_tool_api::ROOT_ROLE {
        problems.extend(unknown_role_problems(&setup.role_roots(), name));
        bail!("{}", problems.join("\n"));
    }
    if loaded {
        let manifest = loaded::manifest(&Host::new(setup.clone()), name);
        // The scan's problems ride along, the way the text path prints them after the table.
        let mut value = serde_json::to_value(&manifest)?;
        if let Some(object) = value.as_object_mut()
            && !problems.is_empty()
        {
            object.insert("problems".to_owned(), serde_json::to_value(&problems)?);
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }
    let role_folder = match role {
        Some(folder) => folder,
        None => {
            problems.push("no root role folder".to_owned());
            let out = serde_json::json!({
                "role": name,
                "fields": {},
                "fragments": [],
                "problems": problems,
            });
            return Ok(format!("{}\n", serde_json::to_string(&out)?));
        }
    };
    let resolved = resolve_spec(
        role_folder,
        profile_model,
        &setup.loaded.settings,
        &setup.agent_dir,
    );
    let mut fields = serde_json::Map::new();
    for (key, value, source) in &resolved.rows {
        let row = serde_json::json!({ "value": value, "source": source });
        // A repeated key (`fallback_chain`) holds its rows as an array, in row order.
        match fields.get_mut(*key) {
            None => {
                fields.insert((*key).to_owned(), row);
            }
            Some(serde_json::Value::Array(rows)) => rows.push(row),
            Some(first) => *first = serde_json::Value::Array(vec![first.take(), row]),
        }
    }
    for (index, fragment) in resolved.fragments.iter().enumerate() {
        fields.insert(
            format!("fragment[{index}]"),
            serde_json::json!({
                "value": fragment.path,
                "source": fragment.source,
            }),
        );
    }
    let fragments: Vec<serde_json::Value> = resolved
        .fragments
        .iter()
        .map(|f| {
            serde_json::json!({
                "field": f.field,
                "path": f.path,
                "source": f.source,
            })
        })
        .collect();
    let out = serde_json::json!({
        "role": name,
        "fields": fields,
        "fragments": fragments,
        "problems": problems,
    });
    Ok(format!("{}\n", serde_json::to_string(&out)?))
}

/// One resolved fragment entry.
struct ResolvedFragment {
    field: String,
    path: String,
    source: String,
}

/// The resolved rows and prompt fragments for a role spec.
struct ResolvedSpec {
    rows: Vec<(&'static str, String, String)>,
    fragments: Vec<ResolvedFragment>,
}

/// The `fallback_chain` lines: agent.md models after the first, then role.toml entries, all resolved through `modelRoles`.
fn fallback_chain_rows(folder: &RoleFolder, model_roles: &std::collections::BTreeMap<String, String>) -> Vec<(&'static str, String, String)> {
    let agent_source = folder.sources.field("model").unwrap_or("-");
    let agent: &[String] = if agent_source == "role.toml" { &[] } else { folder.agent.models.get(1..).unwrap_or_default() };
    let shown = |raw: &String| match frank_loader::models::expand_alias(raw, model_roles) { Some(id) if id != *raw => format!("{id} ({raw})"), Some(id) => id, None => format!("{raw} (no modelRoles row)") };
    let mut rows: Vec<_> = agent.iter().map(|raw| ("fallback_chain", shown(raw), agent_source.to_owned())).collect();
    let toml_source = folder.sources.field("fallback_chain").unwrap_or("-");
    rows.extend(folder.spec.fallback_chain.iter().flatten().map(|raw| ("fallback_chain", shown(raw), toml_source.to_owned())));
    if rows.is_empty() { rows.push(("fallback_chain", "-".to_owned(), "-".to_owned())); }
    rows
}

/// Resolves the role folder's spec fields and fragments.
fn resolve_spec(
    folder: &RoleFolder,
    profile_model: Option<(String, String, String)>,
    settings: &frank_settings::Settings,
    agent_dir: &Path,
) -> ResolvedSpec {
    let spec = &folder.spec;
    let model_roles = &settings.model_roles;
    let source = |field: &str| folder.sources.field(field).unwrap_or("-");
    let (model_value, model_source, model_id) = profile_model.unwrap_or_else(|| {
        let raw_model = spec.model.clone().unwrap_or_else(|| "-".to_owned());
        let expanded = if raw_model != "-" {
            frank_loader::models::expand_alias(&raw_model, model_roles)
        } else {
            None
        };
        if let Some(resolved) = expanded {
            let model_display = if resolved != raw_model {
                format!("{resolved} ({raw_model})")
            } else {
                resolved.clone()
            };
            (model_display, source("model").to_owned(), resolved)
        } else if raw_model == "-" {
            if let Some(row_value) = model_roles.get(&folder.name).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                let model_id = if row_value.starts_with('@') {
                    frank_loader::models::expand_alias(row_value, model_roles).unwrap_or_else(|| row_value.to_owned())
                } else {
                    row_value.to_owned()
                };
                (row_value.to_owned(), "settings".to_owned(), model_id)
            } else {
                (raw_model.clone(), source("model").to_owned(), raw_model)
            }
        } else {
            (raw_model.clone(), source("model").to_owned(), raw_model)
        }
    });
    let model_row = catalog::find(&model_id, agent_dir).ok();
    let fragments = declared_fragments(folder);
    let fragment_source = if fragments.is_empty() {
        "-"
    } else {
        source("prompt_fragments")
    };
    // The seat runs at the `settings` reasoning level if set and valid, else the `role.toml`
    // reasoning, else the `agent.md` header's level, as `Seat::build` resolves it.
    let (asked_name, asked, reasoning_source) = match settings
        .thinking_levels_by_role
        .get(&folder.name)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .and_then(ThinkingLevel::from_name)
    {
        Some(level) => (level.name().to_owned(), Some(level), "settings"),
        None => match (&spec.reasoning, folder.agent.thinking_level) {
            (Some(effort), _) => (
                effort.as_str().to_owned(),
                ThinkingLevel::from_name(effort.as_str()),
                source("reasoning"),
            ),
            (None, Some(level)) => (level.name().to_owned(), Some(level), "agent.md"),
            (None, None) => ("-".to_owned(), None, "-"),
        },
    };
    // A level the model does not offer is clamped the way the runtime clamps it, and the field says so.
    let reasoning = match (asked, &model_row) {
        (Some(asked), Some(row)) => {
            let offers = frank_ai::catalog::supported_levels(row);
            if offers.contains(&asked) {
                asked_name
            } else {
                let used = frank_ai::catalog::clamp_level(asked, &offers);
                ThinkingLevel::clamp_notice(&asked_name, used, &offers)
            }
        }
        _ => asked_name,
    };
    let (levels, levels_source) = match &model_row {
        Some(row) => (levels_field(row), "catalog"),
        None => ("-".to_owned(), "-"),
    };
    // A write scope on an unmapped root gives the seat no write tool: the list drops `write`, and the scope row says why.
    let unmapped = frank_loader::tool_scope::unmapped_write_root(
        &settings.get::<frank_settings::tools::ToolsSettings>().write_scope_roots,
        &folder.agent.tool_scopes,
    );
    let tools_allow = spec.tools_allow.as_ref().map(|tools| {
        tools
            .iter()
            .filter(|tool| !(unmapped.is_some() && *tool == "write"))
            .cloned()
            .collect::<Vec<_>>()
    });
    let scope = match &unmapped {
        Some(root) => format!(
            "{} ({})",
            show_scopes(&folder.agent.tool_scopes),
            frank_loader::tool_scope::unmapped_write_notice(&folder.name, root)
        ),
        None => show_scopes(&folder.agent.tool_scopes),
    };
    // The `?` of an optional entry is not part of the skill's name.
    let skills_autoload: Option<Vec<String>> = spec.skills_autoload.as_ref().map(|entries| {
        entries
            .iter()
            .map(|entry| frank_loader::skills::entry_name(entry).to_owned())
            .collect()
    });
    let mut rows = vec![
        ("model", model_value, model_source),
        ("reasoning", reasoning, reasoning_source.to_owned()),
        ("levels", levels, levels_source.to_owned()),
    ];
    rows.extend(fallback_chain_rows(folder, model_roles));
    rows.extend([
        (
            "tools_allow",
            show_list(tools_allow.as_ref()),
            source("tools_allow").to_owned(),
        ),
        (
            "tools_scope",
            scope,
            source("tools_allow").to_owned(),
        ),
        (
            "tools_deny",
            show_list(spec.tools_deny.as_ref()),
            source("tools_deny").to_owned(),
        ),
        ("hooks", show_hooks(spec), source("hooks").to_owned()),
        (
            "prompt_fragments",
            show_fragments(fragments),
            fragment_source.to_owned(),
        ),
        (
            "skills_autoload",
            show_list(skills_autoload.as_ref()),
            source("skills_autoload").to_owned(),
        ),
        (
            "playbook",
            spec.playbook.clone().unwrap_or_else(|| "-".to_owned()),
            source("playbook").to_owned(),
        ),
        (
            "width_floor",
            show_number(spec.width_floor),
            source("width_floor").to_owned(),
        ),
        (
            "sandbox_mode",
            lowercase(spec.sandbox_mode.as_ref()),
            source("sandbox_mode").to_owned(),
        ),
        (
            "permission_mode",
            lowercase(spec.permission_mode.as_ref()),
            source("permission_mode").to_owned(),
        ),
        (
            "max_tool_calls",
            show_number(spec.max_tool_calls),
            source("max_tool_calls").to_owned(),
        ),
        (
            "theme",
            spec.theme.clone().unwrap_or_else(|| "-".to_owned()),
            source("theme").to_owned(),
        ),
        ("tier", lowercase(spec.tier.as_ref()), source("tier").to_owned()),
        ("kernel", lowercase(spec.kernel.as_ref()), source("kernel").to_owned()),
        (
            "canary",
            folder
                .agent
                .canary
                .clone()
                .unwrap_or_else(|| "-".to_owned()),
            if folder.agent.canary.is_some() {
                "agent.md".to_owned()
            } else {
                "-".to_owned()
            },
        ),
    ]);
    let resolved_fragments = fragments
        .iter()
        .enumerate()
        .map(|(index, path)| ResolvedFragment {
            field: format!("fragment[{index}]"),
            path: path.clone(),
            source: fragment_source.to_owned(),
        })
        .collect();
    ResolvedSpec {
        rows,
        fragments: resolved_fragments,
    }
}

/// One diagnostic per line, each newline-terminated.
fn lines(problems: &[String]) -> String {
    problems
        .iter()
        .map(|problem| format!("{problem}\n"))
        .collect()
}

/// The 18 `name=value source=<file>` lines, then one `fragment[i]=<path> source=<file>` line per
/// prompt fragment, each newline-terminated. `<file>` is the role folder file that set the field;
/// `-` means no file set it, which keeps a built-in value apart from a set one. `profile_model` is
/// the model row the active profile names for the role, with its `profile:<name>` source and the
/// `provider/id` it resolves to, which wins over the role folder's own `model` the way a launch
/// resolves it. When neither the profile nor the role folder names a model (`raw_model == "-"`),
/// the model row falls back to `settings.model_roles.get(folder.name)` with source `"settings"`.
fn render_spec(
    folder: &RoleFolder,
    profile_model: Option<(String, String, String)>,
    settings: &frank_settings::Settings,
    agent_dir: &Path,
) -> String {
    let resolved = resolve_spec(folder, profile_model, settings, agent_dir);
    let mut out = String::new();
    for (field, value, file) in &resolved.rows {
        out.push_str(&format!("{field}={value} source={file}\n"));
    }
    for fragment in &resolved.fragments {
        out.push_str(&format!(
            "{}={} source={}\n",
            fragment.field, fragment.path, fragment.source
        ));
    }
    out
}

/// The levels a model row offers, as `low, high, max (thinkingLevelMap)` for a row with a map,
/// `off, minimal, low, medium, high (no thinkingLevelMap: default ladder)` for a reasoning row
/// without one, and `off (not reasoning)` otherwise. Shared with `frank seats`.
pub(crate) fn levels_field(row: &ModelRow) -> String {
    if !row.model.reasoning {
        return "off (not reasoning)".to_owned();
    }
    let names: Vec<&str> = frank_ai::catalog::supported_levels(row)
        .iter()
        .map(|level| level.name())
        .collect();
    let marker = if row.model.thinking_level_map.is_some() {
        "thinkingLevelMap"
    } else {
        "no thinkingLevelMap: default ladder"
    };
    format!("{} ({marker})", names.join(", "))
}

/// The refs `role.toml` declares, in order. `AgentFile::spec` puts the seat body first in
/// `prompt_fragments` and `merge` appends the TOML refs after it, so the refs are everything after
/// element 0. The body is the seat's own text, not a fragment.
fn declared_fragments(folder: &RoleFolder) -> &[String] {
    folder.spec.prompt_fragments.get(1..).unwrap_or_default()
}

/// A list as `a,b`, or `-` when it is absent or empty.
/// The path scopes a seat's tool list gave, as `tool(glob,glob)` entries; `-` when none.
fn show_scopes(scopes: &std::collections::BTreeMap<String, Vec<String>>) -> String {
    if scopes.is_empty() {
        return "-".to_owned();
    }
    scopes
        .iter()
        .map(|(tool, globs)| format!("{tool}({})", globs.join(",")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn show_list(items: Option<&Vec<String>>) -> String {
    match items {
        Some(items) if !items.is_empty() => items.join(","),
        _ => "-".to_owned(),
    }
}

/// The fragment list as `a,b`, or `-` when the role names none.
fn show_fragments(fragments: &[String]) -> String {
    if fragments.is_empty() {
        "-".to_owned()
    } else {
        fragments.join(",")
    }
}

/// A count in digits, or `-` when the role sets none.
fn show_number<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

/// Hooks as `event=command` pairs, or `-` when the role names none.
fn show_hooks(spec: &frank_loader::RoleSpec) -> String {
    match spec.hooks.as_ref() {
        Some(hooks) if !hooks.is_empty() => hooks
            .iter()
            .map(|hook| format!("{}={}", hook.event, hook.command))
            .collect::<Vec<_>>()
            .join(","),
        _ => "-".to_owned(),
    }
}

/// A debug-printed optional value in lowercase, or `-` when absent.
fn lowercase<T: std::fmt::Debug>(value: Option<&T>) -> String {
    value.map_or_else(
        || "-".to_owned(),
        |value| format!("{value:?}").to_lowercase(),
    )
}

/// The manifest as the `--loaded` table: the kernel line, the column header, one row per part, the
/// totals row, then every diagnostic.
fn render_loaded(manifest: &LoadedManifest) -> String {
    let show =
        |count: Option<usize>| count.map_or_else(|| "-".to_owned(), |count| count.to_string());
    let mut out = format!("kernel={}\n", manifest.kernel);
    out.push_str(&format!(
        "{:<30} {:<50} {:>10} {:>10} {:<10}\n",
        "part", "source", "bytes", "tokens", "mode"
    ));
    for part in &manifest.parts {
        out.push_str(&format!(
            "{:<30} {:<50} {:>10} {:>10} {:<10}\n",
            part.name,
            source_column(&part.source),
            part.bytes,
            show(part.tokens),
            part.mode.as_str()
        ));
    }
    out.push_str(&format!(
        "{:<30} {:<50} {:>10} {:>10}\n",
        "total",
        "",
        manifest.totals.bytes,
        show(manifest.totals.tokens)
    ));
    out.push_str(&lines(&manifest.diagnostics));
    out
}

/// The source column: a source longer than 50 characters keeps its last 47 behind `...`, so the file
/// name that tells the parts apart stays visible.
pub fn source_column(source: &str) -> String {
    let count = source.chars().count();
    if count <= 50 {
        return source.to_owned();
    }
    let tail: String = source.chars().skip(count - 47).collect();
    format!("...{tail}")
}
