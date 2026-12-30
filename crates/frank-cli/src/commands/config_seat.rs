use std::collections::BTreeMap;
use std::path::PathBuf;

use frank_ai::catalog::{self, ModelRow as CatalogModel};
use frank_ai::catalog::supported_levels;
use frank_commands::role_show;
use frank_config::seat_file;
use frank_runtime::runtime::setup::Setup;
use frank_types::ThinkingLevel;

use super::config::comma_list;

/// Reads a seat's agent.md. A seat with no such file is named as unknown, with the command that lists the seats.
pub(super) fn read_seat(seat: &str, path: &std::path::Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("unknown seat `{seat}`: no agent.md at {}; `frank seats` lists the seats", path.display())
        } else {
            format!("cannot read {}: {error}", path.display())
        }
    })
}

/// The catalog row an agent.md `model` entry names: a `@role` alias through `modelRoles`, else a catalog id.
pub(super) fn resolve_entry(
    entry: &str,
    rows: &[CatalogModel],
    model_roles: &BTreeMap<String, String>,
) -> Result<CatalogModel, String> {
    let id = match entry.strip_prefix('@') {
        Some(alias) => model_roles.get(alias).ok_or_else(|| {
            let configured: Vec<&str> = model_roles.keys().map(String::as_str).collect();
            format!(
                "@{alias} is not a modelRoles row; configured roles: {}",
                configured.join(", ")
            )
        })?,
        None => entry,
    };
    catalog::find_in_rows(rows, id).map_err(|error| format!("{error:#}"))
}

/// The `agent.md` text that seat key `field` set to `value` leaves in `text`, and the frontmatter
/// field it writes. A refusal names the seat key.
fn seat_text(
    setup: &Setup,
    seat: &str,
    field: &str,
    value: &str,
    text: &str,
    rows: &[CatalogModel],
) -> Result<(String, &'static str), String> {
    let model_roles = &setup.loaded.settings.model_roles;
    match field {
        "thinking" => {
            let first = seat_file::read_models(text)?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    format!("seat {seat} names no model, so it has no thinking levels")
                })?;
            let row = resolve_entry(&first, rows, model_roles)?;
            let allowed = supported_levels(&row);
            let names: Vec<&str> = allowed.iter().map(|level| level.name()).collect();
            let fits =
                ThinkingLevel::from_name(value).is_some_and(|level| allowed.contains(&level));
            if value != "inherit" && !fits {
                return Err(format!(
                    "seat.{seat}.thinking: {value} is not a level {first} allows; allowed: inherit, {}",
                    names.join(", ")
                ));
            }
            Ok((seat_file::set_scalar(text, "thinkingLevel", value)?, "thinkingLevel"))
        }
        "chain" => {
            let entries = comma_list(value);
            if entries.is_empty() {
                return Err(format!(
                    "seat.{seat}.chain needs one or more entries, comma separated"
                ));
            }
            for entry in &entries {
                resolve_entry(entry, rows, model_roles)
                    .map_err(|error| format!("seat.{seat}.chain: {error}"))?;
            }
            Ok((seat_file::set_list(text, "model", &entries)?, "model"))
        }
        _ => Err(format!(
            "unknown seat key `seat.{seat}.{field}`; use seat.<name>.thinking or seat.<name>.chain"
        )),
    }
}

/// `text` with the reason `why`, when one is given, on a comment line above the frontmatter key `key`.
pub(super) fn with_why(text: String, key: &str, why: Option<&str>) -> Result<String, String> {
    match why {
        Some(why) => seat_file::set_why(&text, key, &frank_settings::why::comment(why)),
        None => Ok(text),
    }
}

/// The `agent.md` of `seat` in the roles folder a batch leaves in place: `roles_dir` is the batch's
/// `rolesDir`, and `None` reads the live one. The loader reads a seat at `<agent dir>/<roles>/<seat>/agent.md`.
pub(super) fn seat_path(setup: &Setup, roles_dir: Option<&str>, seat: &str) -> PathBuf {
    let roles = roles_dir.unwrap_or(setup.loaded.settings.roles_dir.as_str());
    setup.agent_dir.join(roles).join(seat).join("agent.md")
}

/// Checks the seat keys of a batch, in order, before any file is written. Each key is checked against
/// its seat file as the keys before it leave it, and the seat must be in the roles folder the batch
/// leaves in place: `roles_dir` is the batch's `rolesDir`, and `None` reads the live one. Writes nothing.
pub(super) fn check_seats(
    setup: &Setup,
    seats: &[(&str, &str, &str)],
    roles_dir: Option<&str>,
    trust_override: Option<bool>,
) -> Result<(), String> {
    let rows = catalog::load_merged(&setup.agent_dir).map_err(|error| format!("{error:#}"))?;
    let mut texts: BTreeMap<&str, String> = BTreeMap::new();
    for &(seat, field, value) in seats {
        if !texts.contains_key(seat) {
            let path = seat_path(setup, roles_dir, seat);
            let text = read_seat(seat, &path)?;
            texts.insert(seat, text);
        }
        let (next, _) = seat_text(setup, seat, field, value, &texts[seat], &rows)?;
        texts.insert(seat, next);
        role_show::text(seat, false, trust_override, roles_dir)
            .map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}

/// Writes `seat.<seat>.thinking` (the `thinkingLevel` of the seat's agent.md) or `seat.<seat>.chain`
/// (its `model` list) into the seat's agent.md in the roles folder the batch leaves in place, under the
/// reason `why` when one is given.
pub(super) fn set_seat(
    setup: &Setup,
    seat: &str,
    field: &str,
    value: &str,
    why: Option<&str>,
    roles_dir: Option<&str>,
    trust_override: Option<bool>,
) -> Result<(), String> {
    let path = seat_path(setup, roles_dir, seat);
    let text = read_seat(seat, &path)?;
    let before = role_show::text(seat, false, trust_override, roles_dir).map_err(|error| format!("{error:#}"))?;
    let rows = catalog::load_merged(&setup.agent_dir).map_err(|error| format!("{error:#}"))?;
    let (next, written) = seat_text(setup, seat, field, value, &text, &rows)?;
    let next = with_why(next, written, why)?;
    let backup = seat_file::write_with_backup(&path, &next)?;
    println!("{written} of seat {seat} written to {}", path.display());
    if let Some(backup) = backup {
        println!("backup: {}", backup.display());
    }
    let after = role_show::text(seat, false, trust_override, roles_dir).map_err(|error| format!("{error:#}"))?;
    for line in after.lines().filter(|line| !before.lines().any(|old| old == *line)) {
        println!("{line}");
    }
    if field == "thinking"
        && let Some(level) = setup
            .loaded
            .settings
            .thinking_levels_by_role
            .get(seat)
            .filter(|level| !level.trim().is_empty())
    {
        println!(
            "note: settings thinkingLevelsByRole.{seat} = {level} shadows this agent.md thinkingLevel; frank role show reports that value"
        );
    }
    Ok(())
}
