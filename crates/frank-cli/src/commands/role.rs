use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use frank_commands::role_table;
use frank_config::seat_file;
use frank_runtime::generation::Generation;
use frank_runtime::runtime::setup::Setup;
use frank_settings::Origin;

use super::exit_code;
use super::role_use_check::check_usable;
use super::role_use_list::role_use_list;
use super::role_write::{
    self, Check, Change, Opts, Outcome, Plan, Refusal, agent_file, created_file,
    front_matter_value, with_canary,
};
use crate::role_args::RoleCmd;

pub(crate) fn run(cmd: &RoleCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        RoleCmd::Show { name, loaded, json } => exit_code(frank_commands::role_show::run(
            name,
            *loaded,
            trust_override,
            *json,
        )),
        RoleCmd::Table => match role_table::run(trust_override) {
            Ok(true) => ExitCode::FAILURE,
            Ok(false) => ExitCode::SUCCESS,
            Err(error) => exit_code(Err(format!("{error:#}"))),
        },
        RoleCmd::Use { name, list, diff } => {
            exit_code(role_use(name.as_deref(), *list, *diff, trust_override))
        }
        RoleCmd::Set {
            role,
            model,
            thinking,
            layer,
            dry_run,
            json,
        } => role_write::finish(
            Opts {
                dry_run: *dry_run,
                json: *json,
            },
            set(
                role,
                model,
                thinking.as_deref(),
                layer.as_deref(),
                Opts {
                    dry_run: *dry_run,
                    json: *json,
                },
                trust_override,
            ),
        ),
        RoleCmd::Swap {
            role_a,
            role_b,
            dry_run,
            json,
        } => role_write::finish(
            Opts {
                dry_run: *dry_run,
                json: *json,
            },
            swap(role_a, role_b, *dry_run, trust_override),
        ),
        RoleCmd::New {
            name,
            from,
            model,
            tools,
            description,
            dry_run,
            json,
        } => role_write::finish(
            Opts {
                dry_run: *dry_run,
                json: *json,
            },
            new(
                name,
                from,
                model.as_deref(),
                tools.as_deref(),
                description.as_deref(),
                *dry_run,
                trust_override,
            ),
        ),
        RoleCmd::Clone {
            from,
            to,
            dry_run,
            json,
        } => role_write::finish(
            Opts {
                dry_run: *dry_run,
                json: *json,
            },
            new(to, from.as_str(), None, None, None, *dry_run, trust_override),
        ),
        RoleCmd::Rm {
            name,
            dry_run,
            json,
        } => role_write::finish(
            Opts {
                dry_run: *dry_run,
                json: *json,
            },
            rm(name, *dry_run, trust_override),
        ),
        RoleCmd::List { json } => match list(*json, trust_override) {
            Ok(()) => ExitCode::SUCCESS,
            Err(refusal) => role_write::report_refusal(&refusal),
        },
        RoleCmd::On { name } => exit_code(
            frank_commands::role_switch::on(name, trust_override).map(|line| println!("{line}")),
        ),
        RoleCmd::Off { name } => exit_code(
            frank_commands::role_switch::off(name, trust_override).map(|line| println!("{line}")),
        ),
    }
}

/// `frank role set`: the role's `modelRoles` row, and its `thinkingLevelsByRole` row when the model
/// carries an `@level` or `--thinking` names one.
fn set(
    role: &str,
    model: &str,
    thinking: Option<&str>,
    layer: Option<&str>,
    opts: Opts,
    trust_override: Option<bool>,
) -> Result<Outcome, Refusal> {
    let setup = role_write::load(trust_override)?;
    // `id@level` names the level as well as the model; an explicit `--thinking` wins over it.
    let (row, at_level) = role_write::catalog_row_at_level(&setup, model)?;
    let (bare_id, _) = frank_settings::task_reviewers::split_model_level(model);
    let before = role_write::role_problems(role, trust_override)?;
    let level = thinking.map(str::to_owned).or_else(|| at_level.map(|level| level.name().to_owned()));
    if let Some(level) = level.as_deref() {
        role_write::check_thinking(&row, level)?;
    }
    let named = level
        .as_deref()
        .map_or_else(|| bare_id.to_owned(), |level| format!("{bare_id}@{level}"));
    let rows = role_write::model_rows(role, &named);
    role_write::refuse_overridden_rows(&setup, &[(role.to_owned(), bare_id.to_owned())])?;
    let mut warnings = Vec::new();
    if level.is_some() {
        let key = format!("thinkingLevelsByRole.{role}");
        match setup.loaded.origin(&key) {
            Some(Origin::Profile(profile)) => warnings.push(format!(
                "{key} is set by profile {profile}, which overrides the level this write sets"
            )),
            Some(Origin::Overlay) => warnings.push(format!(
                "{key} is set by the --config overlay of this run, which overrides the level this write sets"
            )),
            Some(Origin::File(_)) | None => {}
        }
    }
    let project_file = setup
        .cwd
        .join(&setup.app.project_config_dir)
        .join(frank_settings::FILE);
    let layer_file = match layer {
        Some("project") => Some(frank_settings::try_resolved_layer_path(&project_file).map_err(|e| Refusal::Invalid(format!("{e:#}")))?),
        Some(_) => {
            for (table, _, _) in &rows {
                let key = format!("{table}.{role}");
                if setup.loaded.source(&key).is_some_and(|p| frank_settings::is_layer_of(p, &project_file)) {
                    warnings.push(format!(
                        "{} sets {key}, which overrides the global row this write changes",
                        project_file.display()
                    ));
                }
            }
            Some(frank_settings::try_resolved_layer_path(&setup.global_file).map_err(|e| Refusal::Invalid(format!("{e:#}")))?)
        }
        None => None,
    };
    let edits = role_write::row_edits(&setup, &rows, layer_file.as_deref())?;
    role_write::run(
        opts,
        Plan {
            edits,
            created_dir: None,
            warnings,
        },
        &[(role.to_owned(), before)],
        trust_override,
    )
}

/// `frank role swap`: exchanges the `modelRoles` rows of two roles.
fn swap(a: &str, b: &str, dry_run: bool, trust_override: Option<bool>) -> Result<Outcome, Refusal> {
    let setup = role_write::load(trust_override)?;
    let model_of = |role: &str| {
        setup
            .loaded
            .settings
            .model_roles
            .get(role)
            .cloned()
            .ok_or_else(|| Refusal::Invalid(format!("modelRoles.{role} is not set")))
    };
    let (model_a, model_b) = (model_of(a)?, model_of(b)?);
    let rows = [(a.to_owned(), model_b), (b.to_owned(), model_a)];
    role_write::refuse_overridden_rows(&setup, &rows)?;
    let checks: [Check; 2] = [
        (a.to_owned(), role_write::role_problems(a, trust_override)?),
        (b.to_owned(), role_write::role_problems(b, trust_override)?),
    ];
    role_write::run(
        Opts {
            dry_run,
            json: false,
        },
        Plan {
            edits: role_write::row_edits(&setup, &rows.map(|(role, model)| ("modelRoles", role, model)), None)?,
            created_dir: None,
            warnings: Vec::new(),
        },
        &checks,
        trust_override,
    )
}

/// `frank role new` and `frank role clone`: a role folder copied from `from`'s folder, with `--model`
/// setting its `modelRoles` row.
fn new(
    name: &str,
    from: &str,
    model: Option<&str>,
    tools: Option<&[String]>,
    description: Option<&str>,
    dry_run: bool,
    trust_override: Option<bool>,
) -> Result<Outcome, Refusal> {
    check_name(name)?;
    let setup = role_write::load(trust_override)?;
    let folder = setup.agent_dir.join("roles").join(name);
    if folder.exists() {
        return Err(Refusal::Invalid(format!(
            "role {name} already exists at {}",
            folder.display()
        )));
    }
    let source = setup.agent_dir.join("roles").join(from);
    let source_agent = source.join("agent.md");
    let agent = std::fs::read_to_string(&source_agent).map_err(|error| {
        Refusal::Invalid(format!("{}: {error}", source_agent.display()))
    })?;
    let mut agent = seat_file::set_scalar(&agent, "name", name).map_err(Refusal::Invalid)?;
    if let Some(description) = description {
        let quoted = format!(
            "\"{}\"",
            description.replace('\\', "\\\\").replace('"', "\\\"")
        );
        agent = seat_file::set_scalar(&agent, "description", &quoted).map_err(Refusal::Invalid)?;
    }
    if let Some(tools) = tools {
        agent = seat_file::set_scalar(&agent, "tools", &tools.join(", "))
            .map_err(Refusal::Invalid)?;
    }
    let agent = with_canary(&agent, &format!("SEAT-{}", name.to_ascii_uppercase()));
    let mut edits = vec![created_file(folder.join("agent.md"), agent)];
    let mut warnings = Vec::new();
    for other in [
        "brief.md",
        "role.toml",
        "skills.toml",
        "tools.toml",
        "extensions.toml",
    ] {
        let path = source.join(other);
        if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| Refusal::Invalid(format!("{}: {error}", path.display())))?;
            // --tools sets agent.md's tools, and the loader unions that list with any allow
            // copied from tools.toml (frank-loader merge.rs), widening the new role past the
            // requested list; drop allow and keep deny, which only narrows.
            if tools.is_some() && other == "tools.toml" {
                // --tools must not be widened by a copied allow: if the rewrite cannot be
                // produced, refuse before any write instead of copying the file verbatim.
                let refuse = |reason: &str| {
                    Refusal::Invalid(format!(
                        "{} could not be rewritten to drop allow: {reason}",
                        path.display()
                    ))
                };
                let mut value: toml::Value = text
                    .parse::<toml::Value>()
                    .map_err(|error| refuse(&error.to_string()))?;
                let Some(table) = value.as_table_mut() else {
                    return Err(refuse("not a TOML table"));
                };
                table.remove("allow");
                if table.is_empty() {
                    continue;
                }
                let rewritten_text =
                    toml::to_string(&value).map_err(|error| refuse(&error.to_string()))?;
                edits.push(created_file(folder.join(other), rewritten_text));
            } else {
                if tools.is_some() && other == "role.toml" {
                    let parsed: Result<toml::Table, _> = toml::from_str(&text);
                    if let Ok(table) = parsed
                        && table.contains_key("extends")
                    {
                        warnings.push(format!(
                            "{} names extends: the base seat's tools union with --tools, so the new role's tools may exceed --tools",
                            path.display()
                        ));
                    }
                }
                edits.push(created_file(folder.join(other), text));
            }
        }
    }
    if let Some(model) = model {
        role_write::catalog_row(&setup, model)?;
        let rows = [(name.to_owned(), model.to_owned())];
        role_write::refuse_overridden_rows(&setup, &rows)?;
        edits.extend(role_write::row_edits(&setup, &rows.map(|(role, model)| ("modelRoles", role, model)), None)?);
    }
    // A source the loader skips once `extends` folds is refused before any write, since a copy
    // would not load either. The scan reports every folder's problems under any role name, so
    // the baseline is the source's: a warning that already exists before the write is not the
    // write's to fail on. A dry run checks nothing, so it skips both and still prints when the
    // source cannot load.
    let before = if dry_run {
        Vec::new()
    } else {
        role_write::refuse_unloadable(from, trust_override)?;
        role_write::role_problems(from, trust_override)?
    };
    let checks: [Check; 1] = [(name.to_owned(), before)];
    role_write::run(
        Opts {
            dry_run,
            json: false,
        },
        Plan {
            edits,
            created_dir: Some(folder),
            warnings,
        },
        &checks,
        trust_override,
    )
}

/// `frank role rm`: moves the role folder under `_backups`; nothing is deleted.
fn rm(name: &str, dry_run: bool, trust_override: Option<bool>) -> Result<Outcome, Refusal> {
    check_name(name)?;
    let setup = role_write::load(trust_override)?;
    let folder = setup.agent_dir.join("roles").join(name);
    if !folder.is_dir() {
        return Err(Refusal::Invalid(format!(
            "no role folder for {name} at {}",
            folder.display()
        )));
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let trash = setup
        .agent_dir
        .join("_backups")
        .join(format!("roles-deleted-{secs}"));
    let dest = trash.join(name);
    if !dry_run {
        frank_config::app::refuse_lane_live_write(
            frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
            &setup.app,
        )
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
        std::fs::create_dir_all(&trash)
            .map_err(|error| Refusal::Invalid(format!("{}: {error}", trash.display())))?;
        std::fs::rename(&folder, &dest).map_err(|error| {
            Refusal::Invalid(format!("moving {} to {}: {error}", folder.display(), dest.display()))
        })?;
    }
    let mut warnings = Vec::new();
    if setup.loaded.settings.model_roles.contains_key(name) {
        warnings.push(format!(
            "modelRoles.{name} still names the role; remove or swap that row"
        ));
    }
    Ok(Outcome {
        changes: vec![Change {
            file: folder.clone(),
            key: format!("roles/{name}"),
            old: folder.display().to_string(),
            new: dest.display().to_string(),
        }],
        backup: None,
        warnings,
        diff: String::new(),
        rows: Vec::new(),
        backups: Vec::new(),
        keys: Vec::new(),
        lane_moves: Vec::new(),
    })
}

/// `frank role list`: one row per role with the model a new agent of it starts on and the level it asks
/// for, as `frank role table` resolves them, and where each came from. A name that is no seat shows its
/// own `modelRoles` row, and the `thinkingLevel` of its own agent.md.
fn list(json: bool, trust_override: Option<bool>) -> Result<(), Refusal> {
    let setup = Arc::new(role_write::load(trust_override)?);
    let generation = Generation::load(Arc::clone(&setup))
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let models = role_table::seat_models(&generation);
    let folders = role_table::seat_folders(&setup, &mut Vec::new());
    let mut names: std::collections::BTreeSet<String> =
        setup.loaded.settings.model_roles.keys().cloned().collect();
    if let Ok(entries) = std::fs::read_dir(setup.agent_dir.join("roles")) {
        for entry in entries.flatten() {
            if entry.path().join("agent.md").is_file()
                && let Some(name) = entry.file_name().to_str()
            {
                names.insert(name.to_owned());
            }
        }
    }
    names.extend(folders.keys().cloned());
    let states = frank_commands::role_switch::offered_states(&setup)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let mut rows = Vec::new();
    for name in &names {
        let (model, model_source) = match models.get(name) {
            Some(Ok(seat)) => (
                Some(seat.row.model.key().to_string()),
                Some(seat.from.file_or_word()),
            ),
            // The seat cannot start; `frank role table` prints the reason.
            Some(Err(_)) => (None, None),
            // No seat has this name: the row is an alias other rows name, shown as it is set.
            None => (
                setup.loaded.settings.model_roles.get(name).cloned(),
                setup
                    .loaded
                    .source(&format!("modelRoles.{name}"))
                    .map(|path| path.display().to_string()),
            ),
        };
        // `source` is the text column and the JSON `thinkingSource`: the file the level came from
        // when it is an agent.md, the source word otherwise, and `None` when there is no level.
        let (thinking, source) = match folders.get(name) {
            Some(folder) => {
                let (level, from) = role_table::seat_asked(folder, &setup.loaded);
                let place = match folder.sources.path("agent.md") {
                    Some(file) if from == "agent.md" => file.display().to_string(),
                    _ => from,
                };
                let source = level.as_ref().map(|_| place);
                (level.map(|level| level.name().to_owned()), source)
            }
            None => {
                let agent = agent_file(&setup, name);
                let level = std::fs::read_to_string(&agent)
                    .ok()
                    .and_then(|text| front_matter_value(&text, "thinkingLevel"));
                let source = level.as_ref().map(|_| agent.display().to_string());
                (level, source)
            }
        };
        // A name that is not a loaded agent type has no state: `None`, shown as `-`.
        let offered = states.get(name).copied();
        rows.push((name.clone(), model, model_source, thinking, source, offered));
    }
    let state = |offered: &Option<bool>| offered.map(|on| if on { "on" } else { "off" });
    if json {
        let values: Vec<serde_json::Value> = rows
            .iter()
            .map(|(role, model, model_source, thinking, source, offered)| {
                serde_json::json!({
                    "role": role,
                    "model": model,
                    "thinking": thinking,
                    "modelSource": model_source,
                    "thinkingSource": source,
                    "state": state(offered),
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(values));
        return Ok(());
    }
    for (role, model, model_source, thinking, source, offered) in &rows {
        println!(
            "{role}\t{}\t{}\t{}\t{}\t{}",
            model.as_deref().unwrap_or("-"),
            thinking.as_deref().unwrap_or("-"),
            model_source.as_deref().unwrap_or("-"),
            source.as_deref().unwrap_or("-"),
            state(offered).unwrap_or("-")
        );
    }
    Ok(())
}

/// A role name may use only letters, digits, `-` and `_`: it is a folder name and a canary suffix.
fn check_name(name: &str) -> Result<(), Refusal> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Refusal::Input(format!(
            "role name `{name}` may use only letters, digits, `-` and `_`"
        )));
    }
    Ok(())
}

struct RoleChange {
    role: String,
    old: String,
    new: String,
}

fn role_use(
    name: Option<&str>,
    list: bool,
    diff: bool,
    trust_override: Option<bool>,
) -> Result<(), String> {
    if list {
        return role_use_list(trust_override);
    }
    let Some(name) = name else {
        return Err("frank role use needs a set name, or --list".to_owned());
    };
    let setup = Setup::load(trust_override).map_err(|error| format!("{error:#}"))?;
    if !diff {
        frank_config::app::refuse_lane_live_write(
            frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
            &setup.app,
        )
        .map_err(|error| format!("{error:#}"))?;
    }
    let Some(set) = setup.loaded.settings.model_sets.get(name) else {
        let mut set_names: Vec<&str> = setup
            .loaded
            .settings
            .model_sets
            .keys()
            .map(String::as_str)
            .collect();
        set_names.sort_unstable();
        let names = if set_names.is_empty() {
            "none".to_owned()
        } else {
            set_names.join(", ")
        };
        return Err(format!(
            "modelSets.{name} is not set; defined sets: {names}"
        ));
    };
    check_usable(&setup, name, set)?;
    let changes = changed_rows(set, &setup.loaded.settings.model_roles);
    if changes.is_empty() {
        println!("nothing to change");
        return Ok(());
    }
    refuse_profile_rows(&setup, &changes)?;
    if !diff {
        write_rows(&setup, &changes)?;
    }
    for change in &changes {
        println!("{}: {} -> {}", change.role, change.old, change.new);
    }
    Ok(())
}

/// A row an active profile or the `--config` overlay sets wins over the layer files `role use`
/// writes, so the write would change nothing: refuse before any write.
fn refuse_profile_rows(setup: &Setup, changes: &[RoleChange]) -> Result<(), String> {
    for change in changes {
        let key = format!("modelRoles.{}", change.role);
        match setup.loaded.origin(&key) {
            Some(Origin::Profile(profile)) => {
                return Err(format!(
                    "{key} is set by profile {profile}; frank role use writes layer files, so edit that profile instead"
                ));
            }
            Some(Origin::Overlay) => {
                return Err(format!(
                    "{key} is set by the --config overlay of this run; frank role use cannot change it"
                ));
            }
            Some(Origin::File(_)) | None => {}
        }
    }
    Ok(())
}

fn changed_rows(set: &BTreeMap<String, String>, live: &BTreeMap<String, String>) -> Vec<RoleChange> {
    let mut changes = Vec::new();
    for (role, model) in set {
        if live.get(role) != Some(model) {
            changes.push(RoleChange {
                role: role.clone(),
                old: live
                    .get(role)
                    .cloned()
                    .unwrap_or_else(|| "(unset)".to_owned()),
                new: model.clone(),
            });
        }
    }
    changes
}

fn write_rows(setup: &Setup, changes: &[RoleChange]) -> Result<(), String> {
    let mut edits: BTreeMap<PathBuf, frank_settings::Edit> = BTreeMap::new();
    for change in changes {
        let key = format!("modelRoles.{}", change.role);
        let file = super::config::layer_file(setup, &key)?;
        edits
            .entry(file)
            .or_default()
            .set_owned(key, change.new.clone());
    }
    let who = frank_settings::who_here("terminal");
    for (file, edit) in edits {
        frank_config::model_row::backup(&file)?;
        frank_settings::save_scope_by(&file, &edit, &who).map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}
