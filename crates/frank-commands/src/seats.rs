//! `frank seats`: every loaded seat, then every seat load problem. It closes two defects: the
//! command did not exist, and seat load problems were dropped without a word. The donor is old
//! Frank's `frank role show`.

use crate::role_show::levels_field;
use anyhow::Result;
use std::sync::Arc;
use frank_ai::catalog::{self, ModelRow};
use frank_runtime::generation;
use frank_runtime::runtime;
use frank_runtime::runtime::setup::Setup;
use frank_settings::msg::MsgSettings;
use frank_settings::web::WebSearchSettings;
use frank_tools_lanes::tools::task::{seat_delegation, seat_devices, seat_tools};
use frank_loader::{Seat, Seats, Spawns, models};
use frank_types::{Delegation, ToolName};

/// Prints the `frank seats` report, then one stderr line per skipped seat. A load problem never
/// makes the command fail.
pub fn run(trust_override: Option<bool>) -> Result<()> {
    let (report, seats) = report(trust_override)?;
    print!("{report}");
    for skipped in &seats.skipped {
        eprintln!("seat {} skipped: {}", skipped.name, skipped.reason);
    }
    Ok(())
}

/// The `frank seats` report: one line per seat in name order, then one line per load problem, each
/// ending in a newline.
pub fn text(trust_override: Option<bool>) -> Result<String> {
    Ok(report(trust_override)?.0)
}

/// The report text, with the loaded seats it was built from, so `run` can name the skipped ones.
fn report(trust_override: Option<bool>) -> Result<(String, Seats)> {
    let setup = Arc::new(Setup::load(trust_override)?);
    let generation = generation::Generation::load(Arc::clone(&setup))?;
    let defaults = runtime::setup::resolve_tool_names(&setup.loaded.settings.default_tools)?;
    let closed = closed_gates(&setup);
    let seats = Seats::load_with(&setup.role_roots(), &generation::plugin_agent_dirs(&setup)?);
    let selected = setup.selected_profile();
    let model_roles = &setup.loaded.settings.model_roles;
    let default_delegation = setup
        .loaded
        .settings
        .get::<frank_settings::prompt::PromptSettings>()
        .default_level();
    let mut text = String::new();
    for seat in &seats.seats {
        let resolved = models::resolve(&models::Request {
            role: &seat.name,
            launch: None,
            launch_thinking: None,
            playbook: None,
            profile: Some(&selected.profile),
            role_models: &seat.models,
            role_thinking: seat.thinking_level,
            model_roles,
        });
        let model_row = resolved
            .models
            .first()
            .and_then(|id| catalog::find(id, &setup.agent_dir).ok());
        let profile_model = selected.profile.models.contains_key(&seat.name).then(|| {
            format!(
                "model {} (profile {})",
                resolved.models.join(", "),
                selected.name
            )
        });
        let devices = seat_devices(&generation, seat)?;
        text.push_str(&row(
            seat,
            &defaults,
            &closed,
            &devices,
            profile_model,
            default_delegation,
            model_row.as_ref(),
        ));
        text.push('\n');
    }
    for diagnostic in &seats.diagnostics {
        text.push_str(diagnostic);
        text.push('\n');
    }
    Ok((text, seats))
}

/// The tools the loaded settings close a gate on, so no child is offered them: `web_search` while
/// no search model row is set, and `hub` while `msg.enabled` is off.
fn closed_gates(setup: &Setup) -> Vec<ToolName> {
    let settings = &setup.loaded.settings;
    let mut closed = Vec::new();
    if !settings.get::<WebSearchSettings>().offered() {
        closed.push(frank_tools_web::web_search::NAME);
    }
    if !settings.get::<MsgSettings>().enabled {
        closed.push(frank_tools_lanes::tools::hub::NAME);
    }
    closed
}

/// The seat's own tool names, as the seat file wrote them, without the ones it denies and without
/// the `closed` ones. A name the child mounts as a device is marked `(device)`, as the prompt's tool
/// list marks it.
fn seat_list(
    names: &[String],
    closed: &[ToolName],
    denied: &[String],
    devices: &[ToolName],
) -> String {
    names
        .iter()
        .filter(|name| !denied.iter().any(|deny| deny.eq_ignore_ascii_case(name)))
        .filter_map(|name| {
            let tool = seat_tools(frank_runtime::tool_table::catalog(), std::slice::from_ref(name)).0.first().copied();
            match tool {
                Some(tool) if closed.contains(&tool) => None,
                Some(tool) if devices.contains(&tool) => Some(format!("{name} (device)")),
                _ => Some(name.clone()),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn tool_list(names: &[ToolName], closed: &[ToolName], devices: &[ToolName]) -> String {
    names
        .iter()
        .filter(|name| !closed.contains(name))
        .map(|name| {
            if devices.contains(name) {
                format!("{} (device)", name.as_str())
            } else {
                name.as_str().to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `{name} ({source}) {description} | tools {tools}`, then each optional field as ` | field` when
/// present. `profile_model` is the `model ... (profile NAME)` field of a seat the active profile
/// names a row for, which replaces the seat's own `model` field. `devices` are the tools the
/// seat's child mounts as `fr://` devices, which `tools` marks `(device)`. `model_row` is the row the
/// seat's model resolves to, whose `levels` field is printed after `thinking`.
fn row(
    seat: &Seat,
    defaults: &[ToolName],
    closed: &[ToolName],
    devices: &[ToolName],
    profile_model: Option<String>,
    default_delegation: Delegation,
    model_row: Option<&ModelRow>,
) -> String {
    let denied = seat.spec.tools_deny.as_deref().unwrap_or_default();
    let mut dropped: Vec<String> = Vec::new();
    let tools = match &seat.tools {
        None => {
            let denied_tools = seat_tools(frank_runtime::tool_table::catalog(), denied).0;
            let kept: Vec<ToolName> = defaults
                .iter()
                .copied()
                .filter(|name| !denied_tools.contains(name))
                .collect();
            format!("default ({})", tool_list(&kept, closed, devices))
        }
        Some(names) => {
            let list = seat_list(names, closed, denied, devices);
            let (_, missing) = seat_tools(frank_runtime::tool_table::catalog(), names);
            dropped = missing
                .into_iter()
                .filter(|name| !denied.iter().any(|deny| deny.eq_ignore_ascii_case(name)))
                .collect();
            if list.is_empty() {
                "none".to_owned()
            } else {
                list
            }
        }
    };
    let mut fields = vec![format!("tools {tools}")];
    if !dropped.is_empty() {
        fields.push(format!("not available {}", dropped.join(", ")));
    }
    if let Some(profile_model) = profile_model {
        fields.push(profile_model);
    } else if !seat.models.is_empty() {
        fields.push(format!("model {}", seat.models.join(", ")));
    }
    if let Some(level) = seat.thinking_level {
        fields.push(format!("thinking {}", level.name()));
    }
    if let Some(model_row) = model_row {
        fields.push(format!("levels={}", levels_field(model_row)));
    }
    match &seat.spawns {
        None => {}
        Some(Spawns::All) => fields.push("spawns *".to_owned()),
        Some(Spawns::Only(names)) => fields.push(format!("spawns {}", names.len())),
    }
    fields.push(format!(
        "delegation {}",
        seat_delegation(seat, default_delegation).name()
    ));
    if !seat.autoload_skills.is_empty() {
        fields.push(format!("autoload skills {}", seat.autoload_skills.len()));
    }
    if let Some(names) = &seat.mcp {
        fields.push(format!("mcp {}", names.len()));
    }
    if matches!(seat.persona_mode, frank_loader::PersonaMode::Replace) {
        fields.push("persona replace".to_owned());
    }
    if !seat.extension_tools.is_empty() {
        fields.push(format!("extensionTools {}", seat.extension_tools.len()));
    }
    if !seat.mcp_exclude.is_empty() {
        fields.push(format!("mcpExclude {}", seat.mcp_exclude.join(", ")));
    }
    if !seat.extension_hooks {
        fields.push("no extension hooks".to_owned());
    }
    if !seat.extension_host_tools {
        fields.push("no extension host tools".to_owned());
    }
    if seat.output.is_some() {
        fields.push("output schema".to_owned());
    }
    if let Some(calls) = seat.max_tool_calls {
        fields.push(format!("max tool calls {calls}"));
    }
    if let Some(secs) = seat.wall_secs {
        fields.push(format!("wall {secs}s"));
    }
    if let Some(requests) = seat.requests {
        fields.push(format!("requests {requests}"));
    }
    if let Some(kernel) = seat.kernel {
        fields.push(format!("kernel {}", kernel.as_str()));
    }
    format!(
        "{} ({}) {} | {}",
        seat.name,
        seat.source.as_str(),
        seat.description,
        fields.join(" | ")
    )
}
