//! `frank roots`: lists, adds and removes the stored roots in the daemon directory's registry.
//! `config show` prints the same rows through `print_roots`.

use anyhow::Result;
use frank_config::roots;
use frank_rpc::daemon::DaemonPaths;
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use std::path::PathBuf;

/// The root file: `<daemon dir>/<daemon.rootsFile>`, with the daemon directory resolved as the
/// daemon is given it with `--dir`.
pub(crate) fn roots_path(setup: &Setup) -> Result<PathBuf> {
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let paths = DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)?;
    Ok(paths.dir().join(&daemon.roots_file))
}

/// Prints each stored root as `label`, `cwd`, `profile` and `sessionId`, tab separated. `roots`
/// and `config show` both print through it.
pub(crate) fn print_roots(registry: &roots::RootRegistry) {
    for spec in registry.specs() {
        println!(
            "{}\t{}\t{}\t{}",
            spec.label,
            spec.cwd.display(),
            spec.profile,
            spec.session_id.as_deref().unwrap_or("")
        );
    }
}

/// Lists, adds or removes a root in the daemon directory's `daemon.rootsFile`.
pub fn roots_command(trust_override: Option<bool>, command: &RootsCommand) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let path = roots_path(&setup)?;
    // Held from the load to the save: two concurrent commands would otherwise each save a copy without the other's row.
    let _lock = match command {
        RootsCommand::List => None,
        RootsCommand::Add { .. } | RootsCommand::Remove { .. } => Some(roots::lock_roots(&path)?),
    };
    let mut registry = roots::RootRegistry::load(&path)?;
    match command {
        RootsCommand::List => print_roots(&registry),
        RootsCommand::Add {
            label,
            cwd,
            profile,
            session_id,
        } => {
            registry.add(roots::RootSpec {
                label: label.clone(),
                cwd: cwd.clone(),
                profile: profile.clone(),
                session_id: session_id.clone(),
            })?;
            registry.save(&path)?;
            println!("added\t{label}");
        }
        RootsCommand::Remove { label } => {
            registry.remove(label)?;
            registry.save(&path)?;
            println!("removed\t{label}");
        }
    }
    Ok(())
}

/// A `frank roots` verb.
pub enum RootsCommand {
    List,
    Add {
        label: String,
        cwd: PathBuf,
        profile: String,
        session_id: Option<String>,
    },
    Remove {
        label: String,
    },
}
