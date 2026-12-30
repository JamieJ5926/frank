//! `frank init`: copies the shipped seats, briefs and base profile from the seed directory into the
//! agent directory, for each unit the agent directory lacks, then refreshes the shipped base files
//! and texts it has not changed since they were shipped. Nothing the user changed is overwritten.
//! With `--seed-from DIR` the seed is first refreshed from `DIR`. An installed seed that belongs
//! to another agent directory is left alone: the refresh goes to `<agent dir>/seed` instead, and
//! the copy reads from there. With `--installed-seed` as well, which only `tools/install.sh`
//! passes, the seed beside the running binary (the default of `init.seedDir`) is also refreshed
//! from `DIR`, whatever `init.seedDir` is set to.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use frank_config::app;
use frank_loader::hosts::{self, Placed};
use frank_loader::seed;
use frank_settings::{self as settings, assets};

use crate::update;

/// Copies the seed units the agent directory lacks, refreshes the shipped files the user has not
/// changed, and prints each one, each file the user changed, then the count.
pub async fn run(
    trust_override: Option<bool>,
    seed_from: Option<&Path>,
    installed_seed: bool,
    archive_path: fn(&Path, Option<&str>) -> Result<PathBuf>,
) -> Result<()> {
    let (app, agent_dir, loaded) = load(trust_override)?;
    let session_db = archive_path(
        &agent_dir,
        loaded
            .settings
            .get::<settings::session_search::SessionSearchSettings>()
            .archive_path
            .as_deref(),
    )?;
    let mut seed = assets::seed_dir(&loaded.settings)?;
    if let Some(from) = seed_from {
        let mut configured_refreshed = false;
        if installed_seed {
            let installed = assets::installed_seed_dir()?;
            refresh_from(&installed, from)?;
            println!(
                "frank init --installed-seed: refreshed the installed seed {}",
                installed.display()
            );
            configured_refreshed = app::landing_dir(&installed) == app::landing_dir(&seed);
        }
        if !configured_refreshed {
            if let Some(local) = refuse_installed_seed_refresh(
                &seed,
                from,
                &agent_dir,
                &loaded,
                &app.agent_dir_name,
            )? {
                println!(
                    "frank init --seed-from: installed seed {} is outside the target agent directory; using {} instead",
                    seed.display(),
                    local.display()
                );
                seed = local;
            }
            refresh_from(&seed, from)?;
        }
    }
    if !seed.is_dir() {
        bail!(
            "the seed folder {} is not there: run frank init --seed-from <checkout>/assets from a checkout, or run the checkout's installer",
            seed.display()
        );
    }
    if cfg!(target_os = "linux") && !loaded_settings_exists(&agent_dir) && !session_db.exists() {
        if settings::init::first_sandbox_mode(&agent_dir.join(settings::FILE))? {
            println!("sandbox.mode = bubblewrap: bubblewrap works on this host; written to the new settings.toml");
        } else {
            println!("sandbox.mode stays off: bubblewrap did not run here (bwrap missing or the probe failed)");
        }
    }
    let copied = frank_loader::seed::copy_missing(
        &seed,
        &agent_dir,
        &loaded.settings.roles_dir,
        &app.agents_dir_name,
    )
    .with_context(|| format!("copy {} into {}", seed.display(), agent_dir.display()))?;
    let shipped = frank_loader::seed::refresh_shipped(
        &seed,
        &agent_dir,
        &loaded.settings.roles_dir,
        &app.agents_dir_name,
    )
        .with_context(|| format!("refresh the shipped files in {}", agent_dir.display()))?;
    for label in &copied {
        println!("copied {label}");
    }
    for label in &shipped.labels {
        println!("{label}");
    }
    for (agent, seed_file) in &shipped.kept {
        let rel = agent.strip_prefix(&agent_dir).unwrap_or(agent);
        println!(
            "kept {}: changed since it was shipped; compare with: diff -u {} {}",
            rel.display(),
            agent.display(),
            seed_file.display()
        );
    }
    println!(
        "frank init: {} copied from {}, {} kept",
        copied.len(),
        seed.display(),
        shipped.kept.len()
    );
    Ok(())
}

/// Whether the global settings file exists in `agent_dir`: `frank init` seeds a new install only when
/// it does not, so an existing install's settings file is never touched.
fn loaded_settings_exists(agent_dir: &Path) -> bool {
    agent_dir.join(settings::FILE).exists()
}

/// Refreshes the seed directory `seed` from `from`, naming both when it fails.
fn refresh_from(seed: &Path, from: &Path) -> Result<()> {
    frank_loader::seed::refresh(seed, from)
        .with_context(|| format!("refresh {} from {}", seed.display(), from.display()))
}

/// Loads the app and the settings this command reads, and the agent directory they name. Only the
/// settings this command reads: the seed, the roles folder and the agents folder. A full setup load
/// checks every [modelSets] row against a role folder this command is about to copy, so an agent
/// directory that has such a row and no seats could never be seeded.
fn load(trust_override: Option<bool>) -> Result<(app::AppDoc, PathBuf, settings::Loaded)> {
    let app = app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let agent_dir = app::process_agent_dir(&app)?;
    let project = std::env::current_dir()?
        .join(&app.project_config_dir)
        .join(settings::FILE);
    let loaded = settings::load(
        &agent_dir.join(settings::FILE),
        &project,
        trust_override.unwrap_or(false),
    )?;
    for warning in &loaded.warnings {
        eprintln!("frank: {warning}");
    }
    Ok((app, agent_dir, loaded))
}

/// `frank init --host NAME`: copies the shipped drive-frank skill into the skills folder that host
/// `NAME` names, or lists the hosts when `name` is empty. `project` writes into the current
/// directory's project skills folder instead of the user's. `dry_run` prints each path and writes
/// nothing.
pub fn host(name: &str, project: bool, dry_run: bool) -> Result<()> {
    let (_app, _agent_dir, loaded) = load(None)?;
    let seed = assets::seed_dir(&loaded.settings)?;
    let table_path = seed
        .join(seed::ADAPTERS_DIR)
        .join(hosts::HOSTS_FILE)
        .display()
        .to_string();
    let table = hosts::host_table(&seed)?;
    if name.is_empty() {
        for (host, row) in &table.hosts {
            println!(
                "{host}  {}  {}{}",
                row.skills,
                row.project.as_deref().unwrap_or("-"),
                if row.unverified { "  (unverified)" } else { "" }
            );
        }
        return Ok(());
    }
    let Some(row) = table.hosts.get(name) else {
        let names: Vec<&str> = table.hosts.keys().map(String::as_str).collect();
        bail!(
            "no host named {name} in {table_path}; the hosts are: {}",
            names.join(", ")
        );
    };
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let home = home.to_string_lossy().into_owned();
    let config = match std::env::var(&table.config_env) {
        Ok(value) if !value.is_empty() => value,
        _ => table.config_default.replace("{home}", &home),
    };
    let dest = if project {
        let rel = row
            .project
            .as_deref()
            .with_context(|| format!("{name} has no project skills path in {table_path}"))?;
        std::env::current_dir()?.join(rel)
    } else {
        PathBuf::from(expand(&row.skills, &home, &config))
    };
    if row.unverified {
        println!(
            "note: {name}'s skills path {} is marked unverified in {table_path}; check that {name} reads it",
            dest.display()
        );
    }
    for placed in hosts::install_skills(&seed, &table.install, &dest, dry_run)? {
        match placed {
            Placed::Wrote(path) if dry_run => println!("would write {}", path.display()),
            Placed::Wrote(path) => println!("wrote {}", path.display()),
            Placed::Same(path) => println!("unchanged {}", path.display()),
            Placed::Left(path) => {
                println!("left {}: differs from the shipped file", path.display());
            }
        }
    }
    Ok(())
}

/// `frank init --volume NAME`: on a Mac, sets up the work volume `NAME` (see `work_volume`). On any
/// other system nothing is needed, so nothing is changed.
pub fn volume(name: &str, trust_override: Option<bool>) -> Result<()> {
    if name.is_empty() {
        bail!("frank init --volume: the volume name is empty; give a name: frank init --volume NAME");
    }
    #[cfg(target_os = "macos")]
    {
        let (_app, agent_dir, loaded) = load(trust_override)?;
        crate::work_volume::set_up(name, &agent_dir, &loaded)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = trust_override;
        println!("frank init --volume: not needed on this system; nothing was changed.");
        Ok(())
    }
}

/// Replaces the `{home}` and `{config}` placeholders in a host path template.
fn expand(template: &str, home: &str, config: &str) -> String {
    template.replace("{home}", home).replace("{config}", config)
}

/// Chooses the seed an `--seed-from` refresh writes into, for an installed seed that belongs to
/// another agent directory (an earlier issue): a run from an installed binary against a scratch agent
/// directory would otherwise rewrite the installed seed every other machine seeds from. Returns
/// `None` when the refresh goes to the installed seed, as before: a seed equal to the source (the
/// loader's refresh is then a no-op), a seed inside the target agent directory, a target that is
/// the live agent directory by identity (for EVERY matched root, the resolved target equals the
/// bin directory's parent or grandparent joined with the agent directory name -- never the
/// presence of companions or a marker), a sibling-tree frank-home agent directory of the same
/// install home (see below: its parent folder name starts with `.frank`), and any seed with no
/// installed evidence at the root that matched it. The process `HOME` never allows the refresh.
/// Any other installed seed returns `Some(<agent dir>/seed)`: the caller prints both paths and
/// refreshes that folder instead, so the installed seed is left as it was. Each root's bin
/// directory is resolved through `landing_dir` before its parent is taken, so a symlinked bin
/// directory (A/bin -> B/bin) infers the home it lands in (B).
fn refuse_installed_seed_refresh(
    seed: &Path,
    from: &Path,
    agent_dir: &Path,
    loaded: &settings::Loaded,
    agent_dir_name: &str,
) -> Result<Option<PathBuf>> {
    let resolved_agent = app::landing_dir(agent_dir);
    let resolved_seed = app::landing_dir(seed);
    // Refreshing the seed from itself changes nothing (the loader returns early on it), so the
    // redirect must not fire before that no-op.
    if resolved_seed == app::landing_dir(from) {
        return Ok(None);
    }
    // A seed under the target agent directory is that directory's own seed: allowed.
    if resolved_seed.starts_with(&resolved_agent) {
        return Ok(None);
    }
    // There is no process-HOME allow: a target that is the home-default dir under a fake `HOME`
    // would otherwise pass lexically and rewrite an installed seed beside a binary elsewhere.
    // The live-owner identity and sibling-tree checks below are the only live allows.
    for (root, root_bin) in installed_seed_roots(loaded, agent_dir, &resolved_seed) {
        if !resolved_seed.starts_with(&app::landing_dir(&root)) {
            continue;
        }
        // The live owner of this install may refresh its installed seed. The candidates are
        // `root_bin`'s parent and grandparent joined with the agent directory name: the
        // grandparent covers a bin dir in `<prefix>/bin` or `~/.local/bin`
        // (`<prefix>/<agentDirName>`, `~/.frank/agent`), the parent covers a bin dir directly
        // under home in `~/bin` (`~/<agentDirName>`). This identity check runs for EVERY
        // matched root: `root_bin` is `exe_dir` for exe roots and `dirs.bin_dir` for settings
        // roots, so a settings root carries the same live allow and needs no companions.
        // Resolve the bin directory first, then take its parent: a lexically-taken parent
        // would name the link's home, so a symlinked A/bin -> B/bin must infer home B.
        let resolved_root_bin = app::landing_dir(&root_bin);
        let parent = resolved_root_bin.parent();
        let grandparent = parent.and_then(|parent| parent.parent());
        if [parent, grandparent]
            .into_iter()
            .flatten()
            .any(|base| resolved_agent == app::landing_dir(&base.join(agent_dir_name)))
        {
            return Ok(None);
        }
        // Sibling-tree allow: a peer whose agent directory is a tree under the install home
        // rather than `$HOME/<agentDirName>` -- build-host runs its exe in `/home/user/bin`
        // and its agent directory at `/home/user/.frank-v3/agent`, which the identity check
        // above misses. Allow when the bin directory's resolved parent is the resolved agent's parent
        // or grandparent: `bin_parent` under home `H` covers `H/<agentDirName>` and the
        // `H/<x>/agent` sibling tree (`H/.frank-v3/agent`). This allow additionally requires a
        // frank-home agent directory: the resolved agent's parent folder name must start with
        // `.frank` (`.frank-v3` passes; `scratch` is redirected for `H/scratch/agent`, and a bare
        // `H/agent` whose parent is `H` is redirected too), so breadth under the bin parent alone
        // never suffices. This allow is not used when the target's settings declare
        // `update.binDir` or `gate.home` (either moves the bin directory `install_dirs`
        // resolves): a settings-declared bin directory that differs from the matched
        // `root_bin` names a settings install tree, so its mismatch is redirected. A scratch
        // target shares no such parent with the bin directory (the repro's `scratch/agent`
        // versus `home/bin` under the same temp root), so it is redirected.
        let settings_bin_differs = (loaded.origin("update.binDir").is_some()
            || loaded.origin("gate.home").is_some())
            && update::install_dirs(&loaded.settings, agent_dir)
                .is_ok_and(|dirs| app::landing_dir(&dirs.bin_dir) != resolved_root_bin);
        let frank_home_agent = resolved_agent.parent().is_some_and(|agent_parent| {
            agent_parent
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".frank"))
        });
        if !settings_bin_differs
            && frank_home_agent
            && parent.is_some_and(|bin_parent| {
                let bin_parent = app::landing_dir(bin_parent);
                let agent_parent = resolved_agent.parent();
                agent_parent.is_some_and(|agent_parent| {
                    bin_parent == app::landing_dir(agent_parent)
                        || agent_parent.parent().is_some_and(|agent_grandparent| {
                            bin_parent == app::landing_dir(agent_grandparent)
                        })
                })
            })
        {
            return Ok(None);
        }
        return Ok(Some(agent_dir.join("seed")));
    }
    Ok(None)
}

/// The installed locations a seed refresh must not rewrite for a scratch target, each with the
/// bin directory that derived the root (`exe_dir` for the exe roots, `dirs.bin_dir` for the
/// settings roots), so the live-owner identity check can run for every matched root: this
/// binary's directory and its `../share/frank` tree when the binary is installed there, plus
/// the `update.binDir` tree from settings. Installed evidence gates ONLY the binary-relative
/// roots, so a bare copy (a build-tree binary, a bench copy) is not read as an install unless
/// one of these holds: the `.frank-installed` marker, or `frank-daemon` (`BINARIES[1]`) or
/// `frank-panel` (`BINARIES[2]`) beside the exe (any one counts, so a panel-less install (an
/// `install.sh --seed-only` run staged before the full install) still counts);
/// or `seed`, the resolved installed seed the refresh would rewrite, is an existing folder under
/// the `../share/frank` tree. The settings roots carry no evidence gate: `update.binDir` from
/// settings names the install tree by configuration. A `current_exe` failure skips the exe
/// roots; a settings failure skips the settings roots.
fn installed_seed_roots(
    loaded: &settings::Loaded,
    agent_dir: &Path,
    seed: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let installed_evidence = exe_dir.join(".frank-installed").exists()
            || exe_dir.join(update::BINARIES[1]).exists()
            || exe_dir.join(update::BINARIES[2]).exists()
            || (seed.is_dir()
                && seed.starts_with(app::landing_dir(&exe_dir.join("..").join("share/frank"))));
        if installed_evidence {
            roots.push((exe_dir.to_path_buf(), exe_dir.to_path_buf()));
            roots.push((
                exe_dir.join("..").join("share/frank"),
                exe_dir.to_path_buf(),
            ));
        }
    }
    if let Ok(dirs) = update::install_dirs(&loaded.settings, agent_dir) {
        roots.push((dirs.bin_dir.clone(), dirs.bin_dir.clone()));
        roots.push((
            dirs.bin_dir.join("..").join("share/frank"),
            dirs.bin_dir.clone(),
        ));
    }
    roots
}
