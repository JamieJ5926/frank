use std::path::PathBuf;
use std::process::ExitCode;

use frank_ai::catalog::{self, ModelRow as CatalogModel, USER_MODELS_FILE};
use frank_config::model_row::{self, ModelRow};
use frank_config::{model_verbs, seat_file};
use frank_daemon_control::host::{ConfigPeer, PeerAnswer, is_shared_key};
use frank_runtime::runtime::setup::Setup;
use frank_settings as settings;
use frank_settings::config_api::{ConfigFile, SetResult};
use serde::Deserialize;
use serde_json::{Value, json};

use super::config_force;
use super::config_seat::{check_seats, set_seat, with_why};
use super::config_validate::{added_rows, check_resulting_models, load_with_rows, validate_write};
use super::{exit_code, role_write};
use crate::args::{ConfigCmd, closest_key};
use frank_commands::config_show::{View, change_line};

/// The arguments of `frank config set`.
#[derive(Debug, clap::Args)]
pub struct ConfigSetArgs {
    /// One `key=value` pair. Repeat for several writes in one call, or give one `key value` pair.
    #[arg(allow_negative_numbers = true)]
    pairs: Vec<String>,
    /// Print the diff of the change without writing or backing up.
    #[arg(long)]
    dry_run: bool,
    /// Print the dry-run changes as one JSON document instead of the diff. Implies `--dry-run`: nothing is written.
    #[arg(long)]
    json: bool,
    /// Write to `settings.toml` or `<name>.toml` in `settings.d/`; relative names only.
    #[arg(long, value_name = "NAME")]
    file: Option<String>,
    /// Why the value changes. Written as a comment above the row, and for a settings key into the change log too; `frank config show --key KEY --why` prints a settings key's reason.
    #[arg(long, value_name = "TEXT")]
    why: Option<String>,
    /// Set the pairs on this `[machines.<NAME>]` peer, over one ssh call. A key `frank host update` takes to every peer is written here instead, and the output says so.
    #[arg(long, value_name = "NAME")]
    machine: Option<String>,
}

impl ConfigSetArgs {
    /// The words after `frank config set` that a peer runs for `pairs`: the flags of this call but `--machine`.
    fn peer_words(&self, pairs: Vec<String>) -> Vec<String> {
        let mut words = Vec::new();
        if self.dry_run {
            words.push("--dry-run".to_owned());
        }
        if self.json {
            words.push("--json".to_owned());
        }
        words.extend(self.file.iter().map(|file| format!("--file={file}")));
        words.extend(self.why.iter().map(|why| format!("--why={why}")));
        words.push("--".to_owned());
        words.extend(pairs);
        words
    }
}

/// Runs one `frank config` verb.
pub(crate) async fn run(cmd: &ConfigCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        ConfigCmd::Models { cmd } => super::models::run_models(cmd, trust_override),
        ConfigCmd::Show {
            overlay,
            json,
            key,
            why,
        } => exit_code(
            frank_commands::config_show::run(trust_override, overlay.as_deref(), *json, View::Show { key: key.as_deref(), why: *why })
                .await
                .map_err(|error| format!("{error:#}")),
        ),
        ConfigCmd::Schema { prefix, json } => exit_code(
            frank_commands::config_show::run(
                trust_override,
                None,
                *json,
                View::Schema { prefix: prefix.as_deref(), closest: closest_key },
            )
            .await
            .map_err(|error| format!("{error:#}")),
        ),
        ConfigCmd::Check => exit_code(frank_commands::config_show::check().map_err(|error| format!("{error:#}"))),
        ConfigCmd::Set(args) => exit_code(set_pairs(args, trust_override)),
        ConfigCmd::Changes { limit, key, json } => exit_code(changes(*limit, key.as_deref(), *json)),
    }
}

/// `frank config changes`: the recent settings changes from the agent directory's change record, newest
/// first. `--json` prints every field of each change as one array.
fn changes(limit: Option<usize>, key: Option<&str>, json: bool) -> Result<(), String> {
    let app = frank_config::app::load(|_| Ok(())).map_err(|error| format!("{error:#}"))?;
    let agent_dir = frank_config::app::process_agent_dir(&app).map_err(|error| format!("{error:#}"))?;
    let rows = settings::changes::read_changes(&agent_dir, limit.unwrap_or(20), key)
        .map_err(|error| format!("{error:#}"))?;
    if json {
        let array: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "time": row.time,
                    "id": row.id,
                    "kind": row.kind,
                    "key": row.key,
                    "old": row.old,
                    "new": row.new,
                    "file": row.file,
                    "before": row.before,
                    "after": row.after,
                    "why": row.why,
                    "metric": row.metric,
                    "evidence": row.evidence,
                    "history": row.history,
                    "who": row.who,
                })
            })
            .collect();
        println!("{}", Value::Array(array));
        return Ok(());
    }
    if rows.is_empty() {
        println!("no changes recorded");
    }
    for row in &rows {
        let why = if row.why.is_empty() { String::new() } else { format!("  why: {}", row.why) };
        println!("{}{why}", change_line(row));
    }
    Ok(())
}

/// Writes one `modelRoles` row, and the role's `thinkingLevelsByRole` row when `model` carries an `@level`.
/// `frank role set` shares the write contract in `role_write`.
pub(crate) fn set_model_role(
    role: &str,
    model: &str,
    trust_override: Option<bool>,
) -> Result<(), String> {
    let row = model_row::parse(&format!("modelRoles.{role}"), model)?;
    let ModelRow::Role { role, .. } = row else {
        return Err(format!("modelRoles.{role} is not a role row"));
    };
    let setup = role_write::load(trust_override).map_err(|error| error.to_string())?;
    let rows = role_write::model_rows(&role, model.trim());
    let edits = role_write::row_edits(&setup, &rows, None).map_err(|e| e.to_string())?;
    let outcome = role_write::run(
        role_write::Opts {
            dry_run: false,
            json: false,
        },
        role_write::Plan {
            edits,
            created_dir: None,
            warnings: Vec::new(),
        },
        &[],
        trust_override,
    )
    .map_err(|error| error.to_string())?;
    for change in &outcome.changes {
        println!("{} = {} in {}", change.key, change.new, change.file.display());
    }
    // The warning `frank role set` prints for a level that a layer above the files still decides.
    if let Some((table, role, _)) = rows.iter().find(|(table, _, _)| *table == "thinkingLevelsByRole") {
        let key = format!("{table}.{role}");
        match setup.loaded.origin(&key) {
            Some(settings::Origin::Profile(profile)) => println!(
                "warning: {key} is set by profile {profile}, which overrides the level this write sets"
            ),
            Some(settings::Origin::Overlay) => println!(
                "warning: {key} is set by the --config overlay of this run, which overrides the level this write sets"
            ),
            Some(settings::Origin::File(_)) | None => {}
        }
    }
    Ok(())
}

/// Every `key=value` pair one `frank config set` call writes, plus the values it writes them to and
/// whether the pair came through the `task.reviewers` alias: `key=value` tokens, or one `key value`
/// pair (the older two-argument form). A modelRoles value keeps its `id@level` spelling:
/// `config_api::set` writes the level to the role's `thinkingLevelsByRole` row.
fn parse_pairs(pairs: &[String]) -> Result<Vec<(String, String, bool)>, String> {
    if pairs.is_empty() {
        return Err("frank config set needs one `key=value` pair".to_owned());
    }
    // The older two-argument form: one key token with no `=`, then its value.
    if pairs.len() == 2 && !pairs[0].contains('=') {
        return Ok(vec![canonical_pair(pairs[0].clone(), pairs[1].clone())]);
    }
    pairs
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| canonical_pair(key, value))
                .ok_or_else(|| format!("`{pair}` is not a `key=value` pair"))
        })
        .collect()
}

/// Rewrites the CLI-only alias `task.reviewers` to `task.panels.reviewer` before any validation, so
/// only the canonical key reaches validation, preview or write. Its value loses one pair of
/// surrounding `[` `]` and its whitespace, so `[]` is an empty list. The flag marks the alias, the one
/// route that may write an empty reviewer panel. Any other pair passes through unchanged.
fn canonical_pair(key: String, value: String) -> (String, String, bool) {
    if key != "task.reviewers" {
        return (key, value, false);
    }
    let inner = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(value.as_str());
    ("task.panels.reviewer".to_owned(), inner.trim().to_owned(), true)
}

/// Writes every pair, or none: each value is type-checked (and a model checked against the
/// catalog) before any file is backed up or written, so one bad pair leaves no partial state and
/// no `.bak`. `--dry-run` prints the diff and writes nothing; a real write backs each layer file
/// up once, however many pairs name it. With `--machine`, every key that belongs to one machine is
/// set on the peer, after the checks here pass and before the first write here, so a refusal on
/// either side leaves both as they were. A write here that fails after that says the peer is changed.
fn set_pairs(args: &ConfigSetArgs, trust_override: Option<bool>) -> Result<(), String> {
    let dry_run = args.dry_run || args.json;
    let file = &args.file;
    let why = args.why.as_deref().map(str::trim).filter(|why| !why.is_empty());
    let mut writes = parse_pairs(&args.pairs)?;
    // A file a load refuses for a model id must still load here, so this command can repair it.
    frank_settings::task_reviewers::defer_model_checks();
    let setup = Setup::load(trust_override).map_err(|error| format!("{error:#}"))?;
    frank_config::app::refuse_lane_live_write(
        frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
        &setup.app,
    )
    .map_err(|error| format!("{error:#}"))?;
    let peer = args
        .machine
        .as_deref()
        .map(|name| ConfigPeer::find(&setup.global_only.settings, name))
        .transpose()?;
    let mut peer_pairs: Vec<String> = Vec::new();
    let mut peer_keys: Vec<String> = Vec::new();
    if peer.is_some() {
        // The words of each write as typed: one, or two in the older `key value` form.
        let mut typed = args.pairs.chunks(args.pairs.len() / writes.len());
        writes.retain(|(key, _, _)| {
            let words = typed.next().unwrap_or_default();
            let shared = is_shared_key(key);
            if !shared {
                peer_pairs.extend_from_slice(words);
                peer_keys.push(key.clone());
            }
            shared
        });
    }
    if let Some(name) = file {
        for (key, _, _) in &writes {
            if is_cli_special_key(key) {
                return Err(format!(
                    "--file {name} cannot write `{key}`: task.panels, seat and models/catalog keys write to their fixed files"
                ));
            }
        }
    }
    // The validation pass: nothing below writes until every pair has passed it.
    let pairs_ref: Vec<(&str, &str)> = writes
        .iter()
        .map(|(key, value, _)| (key.as_str(), value.as_str()))
        .collect();
    for (&(key, value), (_, _, reviewers_alias)) in pairs_ref.iter().zip(&writes) {
        frank_settings::config_api::refuse_overridden(&setup.loaded, key)?;
        // An empty `task.reviewers` alias is an empty reviewer panel, which validate_write refuses on every other route.
        if !(*reviewers_alias && value.is_empty()) {
            validate_write(&setup, &pairs_ref, key, value)?;
        }
    }
    check_fx_presets(&setup, &pairs_ref)?;
    let roles_dir = pairs_ref.iter().rev().find(|(key, _)| *key == "rolesDir").map(|(_, value)| *value);
    let mut pending_roots = setup.role_roots();
    if let Some(roles) = roles_dir {
        pending_roots.roles = roles.to_owned();
    }
    frank_settings::model_sets::check(&setup.loaded.settings, &setup.agent_dir, &pending_roots)
        .map_err(|error| format!("{error:#}"))?;
    let mut seats: Vec<(&str, &str, &str)> = Vec::new();
    for &(key, value) in &pairs_ref {
        if key.starts_with("seat.") {
            let (seat, field) = seat_key(key)?;
            seats.push((seat, field, value));
        }
    }
    check_seats(&setup, &seats, roles_dir, trust_override)?;

    let api_pairs: Vec<(String, String)> = writes
        .iter()
        .filter(|(key, _, _)| !is_cli_special_key(key))
        .map(|(key, value, _)| (key.clone(), value.clone()))
        .collect();
    let who = frank_settings::who_here("terminal");
    // config_api validates and plans every registry/row pair here, dry-run, before any special write.
    let catalog_rows = added_rows(&pairs_ref);
    let planned = run_config_api(&setup, &api_pairs, file, true, &who, catalog_rows.clone(), why)?;
    check_resulting_models(&setup, &pairs_ref, planned.as_ref())?;

    let mut peer_changed: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    if let (Some(name), Some(peer)) = (&args.machine, &peer) {
        if !peer_pairs.is_empty() {
            let answer = peer.set(&args.peer_words(peer_pairs))?;
            if args.json {
                (peer_changed, notes) = peer_document(name, &answer)?;
            } else {
                answer.stdout.lines().for_each(|line| println!("{name}: {line}"));
            }
            answer.stderr.lines().for_each(|line| eprintln!("{name}: {line}"));
        }
        let done = if dry_run { "would change here" } else { "changed here" };
        // A special key is written in the agent directory; a settings row may go to the project's file instead.
        let special = writes.iter().filter(|(key, _, _)| is_cli_special_key(key)).map(|(key, _, _)| (key, None));
        let rows = planned.iter().flat_map(|result| &result.changes).map(|change| (&change.key, Some(&change.file)));
        let project = setup.loaded.project_origin();
        notes.extend(special.chain(rows).map(|(key, file)| {
            match file.filter(|file| project == Some(&settings::Origin::File(PathBuf::from(file.as_str())))) {
                Some(file) => format!(
                    "{key} is shared: {done} in the project file {file}, which does not travel with frank host update {name}"
                ),
                None => format!("{key} is shared: {done}; frank host update {name} takes it there"),
            }
        }));
    }

    if dry_run {
        return print_dry_run(&setup, args.json, &writes, planned.as_ref(), why, (peer_changed, notes), trust_override);
    }

    // The peer is written by now, so an error below also says which of its keys changed.
    let after_peer = |error: String| match &args.machine {
        Some(name) if !peer_keys.is_empty() => {
            format!("{name} was already changed ({}), but the write here failed: {error}", peer_keys.join(", "))
        }
        _ => error,
    };
    let mut backed_up: Vec<PathBuf> = Vec::new();
    // Catalog rows land first: a registry or panel pair of this call may name a model one adds.
    for (key, value, _) in &writes {
        if key == "models" || key == "catalog" {
            set_row_special(&setup, key, value, why, &mut backed_up, roles_dir, trust_override, false)
                .map_err(after_peer)?;
        }
    }
    if !api_pairs.is_empty() {
        let result = run_config_api(&setup, &api_pairs, file, false, &who, catalog_rows, why)
            .and_then(|result| result.ok_or_else(|| "config set returned no result".to_owned()))
            .map_err(after_peer)?;
        print_api_changes(&result, &config_force::notes(&setup, &result, trust_override));
        for warning in &result.warnings {
            println!("{warning}");
        }
        seed_backed_up(&result, &mut backed_up);
    }
    for (key, value, reviewers_alias) in &writes {
        if panel_seat(key).is_some() || key.starts_with("seat.") {
            set_row_special(&setup, key, value, why, &mut backed_up, roles_dir, trust_override, *reviewers_alias)
                .map_err(after_peer)?;
        }
    }
    for note in &notes {
        println!("{note}");
    }
    Ok(())
}

/// The changes and warnings of the peer's `--json` document: each change names its machine, and each
/// warning starts with it.
fn peer_document(name: &str, answer: &PeerAnswer) -> Result<(Vec<Value>, Vec<String>), String> {
    // The peer's login shell may print lines of its own before the document.
    let document = answer
        .stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<serde_json::Map<String, Value>>(line).ok())
        .ok_or_else(|| format!("{name} printed no JSON document:\n{}{}", answer.stdout, answer.stderr))?;
    let list = |field: &str| document.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut changed = list("changed");
    for change in changed.iter_mut().filter_map(Value::as_object_mut) {
        change.insert("machine".to_owned(), json!(name));
    }
    let warnings = list("warnings")
        .iter()
        .filter_map(Value::as_str)
        .map(|warning| format!("{name}: {warning}"))
        .collect();
    Ok((changed, warnings))
}

fn run_config_api(
    setup: &Setup,
    pairs: &[(String, String)],
    file: &Option<String>,
    dry_run: bool,
    who: &str,
    catalog_rows: Vec<toml::Table>,
    why: Option<&str>,
) -> Result<Option<SetResult>, String> {
    if pairs.is_empty() {
        return Ok(None);
    }
    let opts = frank_settings::config_api::SetOpts {
        dry_run,
        file: file.clone(),
        who: who.to_owned(),
        catalog_rows,
        why: why.map(str::to_owned),
    };
    frank_settings::config_api::set(&setup.agent_dir, &setup.global_file, &setup.loaded, pairs, &opts)
        .map(Some)
}

fn json_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Prints each saved line, with its `notes` entry on the same line when another layer still wins.
fn print_api_changes(result: &SetResult, notes: &[Option<String>]) {
    for (change, note) in result.changes.iter().zip(notes) {
        let new = json_text(&change.new);
        let note = note.as_deref().map(|note| format!("; {note}")).unwrap_or_default();
        println!("{} = {new} in {}{note}", change.key, std::path::Path::new(&change.file).display());
    }
}

fn seed_backed_up(result: &SetResult, backed_up: &mut Vec<PathBuf>) {
    for file in &result.files {
        let path = PathBuf::from(&file.path);
        if !backed_up.contains(&path) {
            backed_up.push(path.clone());
        }
        if let Ok(resolved) = settings::try_resolved_layer_path(&path)
            && !backed_up.contains(&resolved)
        {
            backed_up.push(resolved);
        }
    }
}

/// Prints what the call would change here, after the changes and notes a `--machine` peer added.
fn print_dry_run(
    setup: &Setup,
    json: bool,
    writes: &[(String, String, bool)],
    planned: Option<&SetResult>,
    why: Option<&str>,
    (mut changed, mut warnings): (Vec<Value>, Vec<String>),
    trust_override: Option<bool>,
) -> Result<(), String> {
    let empty_files: &[ConfigFile] = &[];
    let files: &[ConfigFile] = planned.map(|result| result.files.as_slice()).unwrap_or(empty_files);
    let mut previews = Vec::new();
    for (key, value, _) in writes {
        if is_cli_special_key(key) {
            previews.push(preview_pair(setup, key, value, why)?);
        }
    }
    warnings.extend(previews.iter().flat_map(|preview| preview.notes.iter().cloned()));
    if let Some(result) = planned {
        warnings.extend(result.warnings.iter().cloned());
        for (change, note) in result.changes.iter().zip(config_force::notes(setup, result, trust_override)) {
            if let Some(note) = note {
                warnings.push(format!("{} = {}; {note}", change.key, json_text(&change.new)));
            }
        }
    }

    if !json {
        for file in files {
            print!("{}", model_verbs::diff(std::path::Path::new(&file.path), &file.before, &file.after));
        }
        for preview in &previews {
            print_preview_text(preview);
        }
        for note in &warnings {
            println!("{note}");
        }
        return Ok(());
    }

    if let Some(result) = planned {
        for change in &result.changes {
            for file in &result.files {
                if file.path == change.file && file.before != file.after {
                    changed.push(json!({
                        "file": file.path,
                        "key": change.key,
                        "diff": model_verbs::diff(std::path::Path::new(&file.path), &file.before, &file.after),
                        "value": null,
                    }));
                }
            }
        }
    }
    if let Some(special) = preview_json(&previews).get("changed").and_then(Value::as_array) {
        changed.extend(special.iter().cloned());
    }
    println!("{}", json!({"ok": true, "changed": changed, "backup": null, "warnings": warnings}));
    Ok(())
}

/// Runs the fx preset rule, `settings::fx::check_refs`, on each `fx.<surface>.preset` pair of the
/// batch before any write. The table it checks holds only the pair's surface and preset, and the
/// preset's row as the live settings resolve it; a name they do not resolve is left to the load.
fn check_fx_presets(setup: &Setup, pairs: &[(&str, &str)]) -> Result<(), String> {
    let presets = setup.loaded.settings.get::<settings::fx::FxPresetsSettings>();
    for &(key, value) in pairs {
        let Some(surface) = key.strip_prefix("fx.").and_then(|rest| rest.strip_suffix(".preset")) else {
            continue;
        };
        let mut rows = toml::Table::new();
        if let Some((effect, duration_ms, easing)) = presets.get(value) {
            let mut row = toml::Table::new();
            row.insert("effect".to_owned(), toml::Value::String(effect.to_owned()));
            row.insert(
                "durationMs".to_owned(),
                toml::Value::Integer(i64::try_from(duration_ms).map_err(|error| error.to_string())?),
            );
            row.insert("easing".to_owned(), toml::Value::String(easing.to_owned()));
            rows.insert(value.to_owned(), toml::Value::Table(row));
        }
        let mut surface_table = toml::Table::new();
        surface_table.insert("preset".to_owned(), toml::Value::String(value.to_owned()));
        let mut fx = toml::Table::new();
        fx.insert(surface.to_owned(), toml::Value::Table(surface_table));
        let mut merged = toml::Table::new();
        merged.insert("fx".to_owned(), toml::Value::Table(fx));
        merged.insert("fxPresets".to_owned(), toml::Value::Table(rows));
        settings::fx::check_refs(&merged, false).map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}

/// The edit that writes the comma list `value` to a `task.panels.<seat>` key, with its reason.
pub(super) fn panel_edit(key: &str, value: &str, why: Option<&str>) -> settings::Edit {
    let mut edit = settings::Edit::new();
    edit.set_owned(
        key.to_owned(),
        toml::Value::Array(comma_list(value).into_iter().map(toml::Value::String).collect()),
    );
    if let Some(why) = why {
        edit.set_why(why);
    }
    edit
}

/// The seat a `task.panels.<seat>` key names; `None` for any other key.
pub(super) fn panel_seat(key: &str) -> Option<&str> {
    key.strip_prefix("task.panels.").filter(|seat| !seat.is_empty() && !seat.contains('.'))
}

/// The seat and field a `seat.<name>.<field>` key names; an error for a key that names no seat field.
pub(super) fn seat_key(key: &str) -> Result<(&str, &str), String> {
    key.strip_prefix("seat.")
        .and_then(|rest| rest.rsplit_once('.'))
        .filter(|(seat, _)| !seat.is_empty())
        .ok_or_else(|| {
            format!("`{key}` names one seat field: seat.<name>.thinking or seat.<name>.chain")
        })
}

/// A key written by this file's own special writers (`set_panel`, `set_seat`, catalog append)
/// rather than `frank_settings::config_api::set`.
fn is_cli_special_key(key: &str) -> bool {
    panel_seat(key).is_some() || key.starts_with("seat.") || key == "models" || key == "catalog"
}

/// One change a `--dry-run` shows. `file` is the layer file it would write, or `None` for a pair
/// with no file to diff, which prints only its line. `notes` are the warnings a text preview prints
/// after its diff.
struct Preview {
    key: String,
    file: Option<PathBuf>,
    old: String,
    new: String,
    notes: Vec<String>,
}

/// The change one CLI-only special pair would make, with nothing written.
fn preview_pair(setup: &Setup, key: &str, value: &str, why: Option<&str>) -> Result<Preview, String> {
    if let Some(rest) = key.strip_prefix("seat.") {
        let (seat, field) = rest.rsplit_once('.').ok_or_else(|| format!("`{key}` is not a seat key"))?;
        let path = setup.agent_dir.join("roles").join(seat).join("agent.md");
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let next = match field {
            "thinking" => with_why(seat_file::set_scalar(&text, "thinkingLevel", value)?, "thinkingLevel", why)?,
            "chain" => with_why(seat_file::set_list(&text, "model", &comma_list(value))?, "model", why)?,
            _ => text.clone(),
        };
        return Ok(Preview { key: key.to_owned(), file: Some(path), old: text, new: next, notes: Vec::new() });
    }
    if panel_seat(key).is_some() {
        let file = layer_file(setup, key)?;
        let old = std::fs::read_to_string(&file).unwrap_or_default();
        let (new, _) = previewed(&file, &old, &panel_edit(key, value, why))?;
        return Ok(Preview { key: key.to_owned(), file: Some(file), old, new, notes: Vec::new() });
    }
    Ok(Preview { key: key.to_owned(), file: None, old: String::new(), new: value.to_owned(), notes: Vec::new() })
}

/// Prints one preview as the text `--dry-run` shows: its unified diff, or its line, then its notes.
fn print_preview_text(preview: &Preview) {
    match &preview.file {
        Some(file) => print!("{}", model_verbs::diff(file, &preview.old, &preview.new)),
        None => println!("{} = {}", preview.key, preview.new),
    }
    for note in &preview.notes {
        println!("{note}");
    }
}

/// The `--json` dry-run document: one record per change `--dry-run` prints. A change to a file
/// carries the unified diff its text preview prints, as `diff`; a pair with no file carries its
/// value, as `value`, with `file` and `diff` null. A file whose text the pair leaves as it is is no
/// change, as `--dry-run` prints no diff for it.
fn preview_json(previews: &[Preview]) -> Value {
    let changed: Vec<Value> = previews
        .iter()
        .filter(|preview| preview.file.is_none() || preview.old != preview.new)
        .map(|preview| {
            json!({
                "file": preview.file.as_ref().map(|file| file.display().to_string()),
                "key": preview.key,
                "diff": preview.file.as_ref().map(|file| model_verbs::diff(file, &preview.old, &preview.new)),
                "value": preview.file.is_none().then_some(preview.new.as_str()),
            })
        })
        .collect();
    let warnings: Vec<&String> = previews.iter().flat_map(|preview| &preview.notes).collect();
    json!({"ok": true, "changed": changed, "backup": null, "warnings": warnings})
}

/// The text `edit` would write into `file`, made in memory, and whether it differs from `old`.
pub(crate) fn previewed(
    file: &PathBuf,
    old: &str,
    edit: &settings::Edit,
) -> Result<(String, bool), String> {
    let current = if file.exists() {
        Some(std::fs::read_to_string(file).map_err(|error| error.to_string())?)
    } else {
        None
    };
    let text = settings::edited_text(file, current.as_deref(), edit)
        .map_err(|error| format!("{error:#}"))?;
    let differs = text != old;
    Ok((text, differs))
}

/// One CLI-only special write (panel, seat or catalog), run outside `config_api::set`.
#[allow(clippy::too_many_arguments)]
fn set_row_special(
    setup: &Setup,
    key: &str,
    value: &str,
    why: Option<&str>,
    backed_up: &mut Vec<PathBuf>,
    roles_dir: Option<&str>,
    trust_override: Option<bool>,
    reviewers_alias: bool,
) -> Result<(), String> {
    // `backed_up` carries every file this call already backed up (including files config_api
    // wrote), so a shared layer file or models.toml is backed up once per call.
    if let Some(seat) = panel_seat(key) {
        return set_panel(setup, seat, value, why, backed_up, reviewers_alias);
    }
    if key.starts_with("seat.") {
        let (seat, field) = seat_key(key)?;
        return set_seat(setup, seat, field, value, why, roles_dir, trust_override);
    }
    match model_row::parse(key, value)? {
        ModelRow::Catalog { row } => {
            let parsed = CatalogModel::deserialize(toml::Value::Table(row.clone()))
                .map_err(|error| format!("catalog row will not load: {error}"))?;
            if parsed.gateway.is_none()
                && parsed.accounts.is_empty()
                && parsed.credential_command.is_empty()
            {
                return Err(format!(
                    "model '{}/{}' has neither credentialCommand nor accounts",
                    parsed.model.provider, parsed.model.id
                ));
            }
            let path = setup.agent_dir.join(USER_MODELS_FILE);
            load_with_rows(&setup.agent_dir, std::slice::from_ref(&row))?
                .map_err(|error| format!("catalog row will not load: {error}"))?;
            if !backed_up.contains(&path) { model_row::backup(&path)?; backed_up.push(path.clone()); }
            model_row::append_catalog(&path, &row, why.map(settings::why::comment).as_deref())?;
            println!("models.{} appended to {}", parsed.model.id, path.display());
            Ok(())
        }
        _ => Err(format!("`{key}` is not a panel, seat or catalog key")),
    }
}

/// Splits a comma list, trimming each entry and dropping empty ones.
pub(super) fn comma_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Writes `task.panels.<seat>`: a list of catalog model ids, each of which must resolve. An empty list
/// is refused, except on the `task.reviewers` alias route (`reviewers_alias`), which writes an empty panel.
/// `backed_up` carries the files this call already backed up, so the shared layer file is
/// backed up once however many pairs name it.
fn set_panel(
    setup: &Setup,
    seat: &str,
    value: &str,
    why: Option<&str>,
    backed_up: &mut Vec<PathBuf>,
    reviewers_alias: bool,
) -> Result<(), String> {
    let key = format!("task.panels.{seat}");
    let ids = comma_list(value);
    if ids.is_empty() && !reviewers_alias {
        return Err(format!("{key} needs one or more model ids, comma separated"));
    }
    let rows = catalog::load_merged(&setup.agent_dir).map_err(|error| format!("{error:#}"))?;
    let mut bare_ids: Vec<&str> = Vec::new();
    for entry in &ids {
        if let Some(error) = frank_settings::task_reviewers::reviewer_level_error(entry) {
            return Err(format!("{key}: {error}")); }
        let (id, _) = frank_settings::task_reviewers::split_reviewer(entry);
        if bare_ids.contains(&id) { return Err(format!("{key}: duplicate reviewer id \"{id}\"; one entry per model")); }
        bare_ids.push(id);
        catalog::find_in_rows(&rows, id).map_err(|error| format!("{key}: {error:#}"))?;
    }
    let file = layer_file(setup, &key)?;
    let backup = if backed_up.contains(&file) {
        None
    } else {
        let backup = model_row::backup(&file)?;
        backed_up.push(file.clone());
        backup
    };
    let edit = panel_edit(&key, value, why);
    settings::save_scope_by(&file, &edit, &frank_settings::who_here("terminal")).map_err(|error| format!("{error:#}"))?;
    println!("{key} = {} in {}", ids.join(","), file.display());
    if let Some(backup) = backup {
        println!("backup: {}", backup.display());
    }
    Ok(())
}

/// The layer file that already sets `key`, or the global settings file.
pub(crate) fn layer_file(setup: &Setup, key: &str) -> Result<PathBuf, String> {
    let global = settings::try_resolved_layer_path(&setup.global_file).map_err(|e| format!("{e:#}"))?;
    match setup.loaded.source(key).filter(|p| !settings::is_layer_of(p, &setup.global_file)) { Some(p) => settings::try_resolved_layer_path(p).map_err(|e| format!("{e:#}")), None => Ok(global) }
}
