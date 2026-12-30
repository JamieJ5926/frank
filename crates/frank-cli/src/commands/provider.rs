//! Source: earlier Frank cd5a1377ec8: crates/frank-cli/src/commands/provider.rs
//! `frank provider`: `on|off <id>` switches a shipped provider with `enabledProviders` (on) and
//! `disabledProviders` (off) in the global settings.toml, where every shipped provider is off by
//! default, and then does the same on each `[machines]` host; `add`, `list` and `rm` manage a provider's key, account
//! row and descriptor.
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, anyhow, bail};
use frank_ai::catalog;
use frank_archive::backup::sha256_file;
use frank_config::{model_row, seat_file};
use frank_daemon_control::host::{ConfigPeer, PeerFailure};
use frank_runtime::runtime::setup::Setup;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::refuse_lane_write;
use super::role_write::{self, Opts, Outcome, Refusal};
use crate::args::ProviderCmd;

pub(crate) fn run(cmd: &ProviderCmd) -> ExitCode {
    let result = match cmd {
        ProviderCmd::On { id, this_machine } => return on(id, *this_machine),
        ProviderCmd::Off {
            id,
            to,
            dry_run,
            this_machine,
        } => return off(id, to.as_deref(), *dry_run, *this_machine),
        ProviderCmd::Add {
            name,
            base_url,
            key_from_stdin,
            key_env,
            no_models,
        } => add(
            name,
            base_url.as_deref(),
            *key_from_stdin,
            key_env.as_deref(),
            *no_models,
        ),
        ProviderCmd::Models { name } => refuse_lane_write()
            .and_then(|()| Setup::load(None))
            .and_then(|setup| frank_commands::accounts::models(&setup, name)),
        ProviderCmd::List => {
            Setup::load(None).and_then(|setup| frank_commands::accounts::list(&setup))
        }
        ProviderCmd::Rm { name } => refuse_lane_write()
            .and_then(|()| Setup::load(None))
            .and_then(|setup| frank_commands::accounts::remove(&setup, name)),
    };
    report(result)
}

/// Prints a verb's text, or its error to stderr, and returns the exit code.
fn report(result: Result<String>) -> ExitCode {
    match result {
        Ok(text) => {
            println!("{}", text.trim_end_matches('\n'));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Reads the key from stdin or from the named environment variable, then stores it. The key is never
/// printed, and the result line does not carry it.
fn add(
    name: &str,
    base_url: Option<&str>,
    from_stdin: bool,
    key_env: Option<&str>,
    no_models: bool,
) -> Result<String> {
    refuse_lane_write()?;
    let setup = Setup::load(None)?;
    // `--key-env` stores nothing: the account row reads the variable on each call, as `frank login --key-env` does.
    if let Some(var) = key_env {
        let key = frank_commands::accounts::read_key(false, Some(var))?;
        return frank_commands::accounts::add_env(&setup, name, None, base_url, var, &key, !no_models);
    }
    if from_stdin {
        frank_commands::accounts::check_pasted_key_store(&setup.agent_dir, name)?;
    }
    let key = frank_commands::accounts::read_key(from_stdin, None)?;
    frank_commands::accounts::add(
        &setup,
        name,
        base_url,
        &key,
        frank_commands::accounts::OnExisting::Refuse,
        !no_models,
    )
}

/// `frank provider on NAME`: switches NAME on here ([`apply_on`]), then on each `[machines]` host.
fn on(id: &str, this_machine: bool) -> ExitCode {
    match apply_on(id) {
        Ok((text, setup)) => {
            let code = report(Ok(text));
            if this_machine {
                return code;
            }
            on_machines(&setup, &["on", id], code, |_| {
                format!("run frank provider on {id} again when it is back")
            })
        }
        Err(error) => report(Err(error)),
    }
}

/// Runs `frank provider` with `words` on each `[machines]` host once this machine is done, and prints what each
/// answers after its name. `--this-machine` keeps a host from passing the command on. A host that is not reached gets
/// one line, which ends with what `later` says brings it up to date, and leaves `code` as it is. A host that
/// refuses makes it a failure, after every host was tried.
fn on_machines(
    setup: &Setup,
    words: &[&str],
    mut code: ExitCode,
    later: impl Fn(&str) -> String,
) -> ExitCode {
    let words: Vec<String> = words
        .iter()
        .copied()
        .chain(["--this-machine"])
        .map(str::to_owned)
        .collect();
    for peer in ConfigPeer::all(&setup.global_only.settings) {
        let name = peer.name();
        let answer = match peer.provider(&words) {
            Ok(answer) => answer,
            Err(PeerFailure::Refused(answer)) => {
                code = ExitCode::FAILURE;
                answer
            }
            Err(PeerFailure::Unreachable(reason)) => {
                eprintln!("frank: {name}: not reached ({reason}); {}", later(name));
                continue;
            }
        };
        answer.stdout.lines().for_each(|line| println!("{name}: {line}"));
        answer.stderr.lines().for_each(|line| eprintln!("{name}: {line}"));
    }
    code
}

/// Puts back what `provider off` moved, when its record is kept, then switches the provider on. Returns the lines to
/// print and the setup as it is after the switch.
fn apply_on(id: &str) -> Result<(String, Setup)> {
    refuse_lane_write()?;
    let setup = Setup::load(None)?;
    check_known(&setup, id, false)?;
    let (mut lines, restored) = restore(&setup.agent_dir, &setup.global_file, id)?;
    // A shipped remote provider that no login keeps on is off until `enabledProviders` lists it. Any other provider
    // is on once it leaves `disabledProviders`, so its switch writes no `enabledProviders` line.
    let remote = catalog::providers(&setup.agent_dir)?
        .iter()
        .any(|row| row.id == id && row.auth != catalog::AuthKind::None);
    let list_when_unset = remote && !setup.kept_providers.iter().any(|kept| kept == id);
    // The switch reads the layer file, so the preset expansion never lands in it.
    let providers = setup.kept_providers.clone();
    let changed = frank_settings::set_provider_switch(
        &setup.global_file,
        id,
        true,
        &providers,
        list_when_unset,
    )?;
    // The state is read back through the layers, so a profile that overrides the file is named. A restored settings
    // file is the state before `off`, so it counts as the switch.
    let after = Setup::load_quiet_in(std::env::current_dir()?, None)?;
    lines.push(switch_line(id, false, changed || restored, &after));
    Ok((lines.join("\n"), after))
}

/// Refuses an id no catalog row names. `on` may still clear a listed id that no row names any more, a stale entry.
fn check_known(setup: &Setup, id: &str, disabled: bool) -> Result<()> {
    let known: BTreeSet<String> = catalog::load_merged(&setup.agent_dir)?
        .into_iter()
        .map(|row| row.model.provider)
        .collect();
    let listed = setup
        .global_only
        .settings
        .disabled_providers
        .iter()
        .any(|provider| provider == id);
    if !known.contains(id) && (disabled || !listed) {
        let names: Vec<&str> = known.iter().map(String::as_str).collect();
        bail!(
            "unknown provider '{id}': no catalog row names it; known providers: {}",
            names.join(", ")
        );
    }
    Ok(())
}

/// `frank provider off NAME [--to PROVIDER_OR_MODEL] [--dry-run]`: moves every entry that names NAME, as
/// `model replace` does, then switches NAME off and records what it changed for `provider on`. A dry run writes
/// nothing. The live lanes on NAME move after the write. The same command then runs on each `[machines]` host.
fn off(id: &str, to: Option<&str>, dry_run: bool, this_machine: bool) -> ExitCode {
    let opts = Opts {
        dry_run,
        json: false,
    };
    let result = refuse_lane_write()
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))
        .and_then(|()| role_write::load_quiet(None))
        .and_then(|setup| {
            check_known(&setup, id, true).map_err(|error| Refusal::Input(format!("{error:#}")))?;
            let mut outcome = role_write::off(&setup, id, to, this_machine, opts, None)?;
            if dry_run {
                return Ok((outcome, None, setup));
            }
            // The switch writes the settings file whether or not a move did, so `on` needs its bytes from before.
            let switch_file = frank_settings::try_resolved_layer_path(&setup.global_file)
                .map_err(|error| Refusal::Invalid(error.to_string()))?;
            let moved = outcome.backups.iter().any(|(file, _)| *file == switch_file);
            let backup = if moved {
                None
            } else {
                model_row::backup(&switch_file).map_err(Refusal::Invalid)?
            };
            let providers = setup.kept_providers.clone();
            let changed = frank_settings::set_provider_switch(
                &setup.global_file,
                id,
                false,
                &providers,
                false,
            )
            .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
            if changed && !moved {
                match &backup {
                    Some(extra) if outcome.backup.is_some() => outcome
                        .warnings
                        .push(format!("also backed up to {}", extra.display())),
                    Some(first) => outcome.backup = Some(first.clone()),
                    None => {}
                }
                outcome.backups.push((switch_file, backup));
            } else if let Some(unused) = backup {
                fs::remove_file(unused).map_err(|error| Refusal::Invalid(error.to_string()))?;
            }
            record(&setup.agent_dir, id, &outcome)
                .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
            // The state is read back through the layers, so a profile that overrides the file is named.
            let cwd = std::env::current_dir().map_err(|error| Refusal::Invalid(error.to_string()))?;
            let after = Setup::load_quiet_in(cwd, None)
                .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
            let line = switch_line(id, true, changed, &after);
            Ok((outcome, Some(line), after))
        });
    match result {
        Ok((outcome, line, setup)) => {
            let code = role_write::finish(opts, Ok(outcome));
            if let Some(line) = line {
                println!("{line}");
            }
            if this_machine {
                return code;
            }
            let mut words = vec!["off", id];
            if let Some(to) = to {
                words.extend(["--to", to]);
            }
            if dry_run {
                words.push("--dry-run");
            }
            on_machines(&setup, &words, code, |name| {
                format!("it follows at the next frank host update {name}, or run this command again")
            })
        }
        Err(refusal) => role_write::finish(opts, Err(refusal)),
    }
}

/// What `provider off` changed for one provider, kept at `<agent_dir>/data/provider-off/<name>.json` for
/// `provider on` to put back.
#[derive(Serialize, Deserialize)]
struct Record {
    provider: String,
    files: Vec<FileRecord>,
}

#[derive(Serialize, Deserialize)]
struct FileRecord {
    file: String,
    /// `None` when `off` made the file.
    backup: Option<String>,
    after_sha256: String,
    keys: Vec<KeyRecord>,
}

#[derive(Serialize, Deserialize)]
struct KeyRecord {
    /// The segments of the key's path, so a quoted name that holds a `.` stays one key.
    path: Vec<String>,
    before: Value,
    after: Value,
}

fn record_path(agent_dir: &Path, id: &str) -> PathBuf {
    agent_dir
        .join("data")
        .join("provider-off")
        .join(format!("{id}.json"))
}

/// Writes what `provider off` changed into the record. A file the record already holds keeps its first backup
/// and each key's first `before`, so a second `off` loses neither. The hash of each file this `off` wrote is taken
/// after the switch, the state `on` checks against. A file edited since the last `off` keeps that `off`'s hash, so
/// `on` puts its keys back one by one and the edit stays.
fn record(agent_dir: &Path, id: &str, outcome: &Outcome) -> Result<()> {
    if outcome.backups.is_empty() {
        return Ok(());
    }
    let path = record_path(agent_dir, id);
    let mut kept = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Record>(&text)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Record {
            provider: id.to_owned(),
            files: Vec::new(),
        },
        Err(error) => return Err(error.into()),
    };
    for (file, backup) in &outcome.backups {
        let name = file.display().to_string();
        let after_sha256 = sha256_file(file)?;
        let index = match kept.files.iter().position(|entry| entry.file == name) {
            Some(index) => {
                let entry = &mut kept.files[index];
                if let Some(backup) = backup
                    && sha256_file(backup)? == entry.after_sha256
                {
                    entry.after_sha256 = after_sha256;
                }
                index
            }
            None => {
                kept.files.push(FileRecord {
                    file: name,
                    backup: backup.as_ref().map(|backup| backup.display().to_string()),
                    after_sha256,
                    keys: Vec::new(),
                });
                kept.files.len() - 1
            }
        };
        let keys = &mut kept.files[index].keys;
        for change in outcome.keys.iter().filter(|change| change.file == *file) {
            match keys.iter_mut().find(|key| key.path == change.path) {
                Some(key) => {
                    // A value set by hand since the last `off` is the one to put back.
                    if key.after != change.before {
                        key.before = change.before.clone();
                    }
                    key.after = change.after.clone();
                }
                None => keys.push(KeyRecord {
                    path: change.path.clone(),
                    before: change.before.clone(),
                    after: change.after.clone(),
                }),
            }
        }
    }
    frank_fs::durable_write::create_private_dir(&agent_dir.join("data"))?;
    if let Some(parent) = path.parent() {
        frank_fs::durable_write::create_private_dir(parent)?;
    }
    fs::write(&path, serde_json::to_string_pretty(&kept)?)?;
    Ok(())
}

/// Puts back what `provider off` changed for `id`, when its record is kept. A file still at the hash `off` left
/// gets its backup copied back, or goes when `off` made it. Any other file gets each key that still holds `off`'s
/// value set back to its `before`; a key edited since is printed as left. The record is then removed. The flag says
/// whether the global settings file was put back whole.
fn restore(agent_dir: &Path, global: &Path, id: &str) -> Result<(Vec<String>, bool)> {
    let path = record_path(agent_dir, id);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), false));
        }
        Err(error) => return Err(error.into()),
    };
    let record: Record = serde_json::from_str(&text)?;
    let mut lines = Vec::new();
    let mut restored = false;
    for entry in &record.files {
        let file = PathBuf::from(&entry.file);
        if !file.is_file() {
            lines.push(format!("left {}: removed since", file.display()));
            continue;
        }
        if sha256_file(&file)? == entry.after_sha256 {
            match &entry.backup {
                Some(backup) => {
                    fs::copy(backup, &file)?;
                }
                None => fs::remove_file(&file)?,
            }
            restored |= frank_settings::is_layer_of(&file, global);
            lines.push(format!("restored {}", file.display()));
            continue;
        }
        let mut edited = fs::read_to_string(&file)?;
        for key in &entry.keys {
            if current_value(&edited, &file, &key.path)?.as_ref() == Some(&key.after) {
                edited = write_value(&edited, &file, &key.path, &key.before)?;
                lines.push(format!(
                    "restored {} {}",
                    file.display(),
                    key.path.join(".")
                ));
            } else {
                lines.push(format!(
                    "left {} {}: edited since",
                    file.display(),
                    key.path.join(".")
                ));
            }
        }
        seat_file::write_seat(&file, &edited).map_err(|error| anyhow!(error))?;
    }
    fs::remove_file(&path)?;
    Ok((lines, restored))
}

/// Whether `file` is a seat file, whose models are a frontmatter list, rather than a TOML file.
fn is_seat_file(file: &Path) -> bool {
    file.extension().is_some_and(|ext| ext == "md")
}

/// The value the key at the path `key` holds in `text` as JSON, `None` when the key is not set. The only key a seat
/// file's record names is `model`.
fn current_value(text: &str, file: &Path, key: &[String]) -> Result<Option<Value>> {
    if is_seat_file(file) {
        let models = seat_file::read_models(text).map_err(|error| anyhow!(error))?;
        return Ok(Some(json!(models)));
    }
    let mut node = toml::Value::Table(toml::from_str(text)?);
    for segment in key {
        let Some(child) = node.get(segment) else {
            return Ok(None);
        };
        node = child.clone();
    }
    Ok(Some(serde_json::to_value(node)?))
}

/// `text` with the key at the path `key` set to `before`, the value the record kept.
fn write_value(text: &str, file: &Path, key: &[String], before: &Value) -> Result<String> {
    if is_seat_file(file) {
        let models: Vec<String> = serde_json::from_value(before.clone())?;
        return seat_file::set_list(text, "model", &models).map_err(|error| anyhow!(error));
    }
    let value = toml::Value::try_from(before)?;
    let segments: Vec<&str> = key.iter().map(String::as_str).collect();
    frank_settings::set_text_value(text, &segments, &value).map_err(|error| anyhow!(error))
}

/// The line `frank provider on|off` prints. `after` is the setup loaded once the switch wrote the
/// file, so the state it names is the one a run gets: a profile that sets `enabledProviders` or
/// `disabledProviders` overrides the file, and the line names that profile instead of `already`.
fn switch_line(id: &str, disabled: bool, changed: bool, after: &Setup) -> String {
    let state = if disabled { "off" } else { "on" };
    let effective_on = !after
        .global_only
        .settings
        .disabled_providers
        .iter()
        .any(|provider| provider == id);
    if effective_on == disabled {
        let current = if effective_on { "on" } else { "off" };
        let cause = match profile_source(&after.global_only, id) {
            Some((name, key)) => format!("profile {name} sets {key}"),
            None => "a settings layer sets it".to_owned(),
        };
        return format!(
            "provider {id}: {state} in the global file, but {cause}, so it stays {current}"
        );
    }
    if changed {
        format!("provider {id}: {state}")
    } else {
        format!("provider {id}: already {state}")
    }
}

/// The profile key that decides `provider` in the loaded layers, with the profile's name: the
/// `disabledProviders` entry when the list holds the id and a profile set that list, else the
/// `enabledProviders` key when a profile set it, else the `disabledProviders` key when a profile set
/// it. `None` when no profile sets either key.
fn profile_source(
    loaded: &frank_settings::Loaded,
    provider: &str,
) -> Option<(String, &'static str)> {
    let from_profile = |key: &'static str| match loaded.origin(key)? {
        frank_settings::Origin::Profile(name) => Some((name.clone(), key)),
        frank_settings::Origin::File(_) | frank_settings::Origin::Overlay => None,
    };
    let disabled_holds = loaded
        .settings
        .disabled_providers
        .iter()
        .any(|id| id == provider);
    if disabled_holds && let Some(source) = from_profile("disabledProviders") {
        return Some(source);
    }
    from_profile("enabledProviders").or_else(|| from_profile("disabledProviders"))
}
