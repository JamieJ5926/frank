//! `frank orch`: hands every word after `orch` to the orchestrate bookkeeping verb, whose store and help texts are frank-orch's.
//! When no `--store` is given and `ORCH_STORE` is unset or empty, the store is the `orchestrate.store` setting.

use std::collections::HashSet;
use std::path::Path;
use std::process::ExitCode;

use frank_lane_commands::lane_cmd;
use frank_orch::pool::{self, InFlightFacts, LaneState as PoolLane, ReconcileLine};
use frank_runtime::runtime::setup::Setup;
use frank_settings::lanes::LanesSettings;
use frank_settings::orchestrate::OrchestrateSettings;
use frank_types::LaneState;

use super::exit_code;
use crate::orch_args::OrchArgs;

pub(crate) async fn run(orch: &OrchArgs, trust_override: Option<bool>) -> ExitCode {
    if orch.argv.first().is_some_and(|w| w == "unit") && orch.argv.get(1).is_some_and(|w| w == "reconcile") {
        return reconcile(&orch.argv[2..], trust_override).await;
    }
    let mut argv = orch.argv.clone();
    match configured_store(&argv, trust_override) {
        Ok(Some(store)) => {
            argv.insert(0, store);
            argv.insert(0, "--store".to_owned());
        }
        Ok(None) => {}
        Err(error) => return exit_code(Err::<(), _>(error)),
    }
    frank_orch::orch::run(&argv)
}

/// `frank orch unit reconcile [--dry-run | --apply]`: moves each in-flight unit whose lane settled or
/// is gone. Dry run is the default.
async fn reconcile(words: &[String], trust_override: Option<bool>) -> ExitCode {
    let apply = match words {
        [] => false,
        [word] if word == "--dry-run" => false,
        [word] if word == "--apply" => true,
        _ => {
            eprintln!("usage: frank orch unit reconcile [--dry-run | --apply]");
            return ExitCode::from(2);
        }
    };
    let store = match reconcile_store(trust_override) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let lanes = match lane_cmd::lane_states(trust_override).await {
        Ok(lanes) => lanes,
        Err(code) => return code,
    };
    let base = match landing_base(trust_override) {
        Ok(base) => base,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let rows = match in_flight_facts(Path::new(&store), &lanes, &base) {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("frank: {error}");
            return ExitCode::FAILURE;
        }
    };
    let lines = match pool::reconcile_in_flight(Path::new(&store), &rows, !apply) {
        Ok(lines) => lines,
        Err(error) => {
            eprintln!("frank: {error}");
            return ExitCode::FAILURE;
        }
    };
    for line in &lines {
        print_line(line);
    }
    let changed = lines.iter().filter(|line| line.to.is_some()).count();
    let applied = lines.iter().filter(|line| line.applied).count();
    println!(
        "rows={} changed={} left_alone={} applied={}",
        lines.len(),
        changed,
        lines.len() - changed,
        applied
    );
    ExitCode::SUCCESS
}

fn print_line(line: &ReconcileLine) {
    match line.to {
        Some(to) => println!("{} {} -> {} applied={}", line.unit, line.from, to, line.applied),
        None => println!("{} {} -> left alone applied={}", line.unit, line.from, line.applied),
    }
}

/// The facts of each in-flight unit: its recorded lane's state in the daemon. A unit with no recorded
/// lane, or whose lane the daemon does not list, is `Absent`. `head_on_main` is a subject match against
/// the non-merge commits on `origin/main`: a unit counts as landed when a commit subject names its id
/// before the first `:`. It is not a content check, so a commit that lands the same unit under another
/// subject is not seen. A failed `git log` is an error, so the reconcile writes nothing.
fn in_flight_facts(
    store: &Path,
    lanes: &[(String, LaneState)],
    base: &str,
) -> Result<Vec<(String, InFlightFacts)>, String> {
    let owners = pool::unit_owner_lanes(store)?;
    let landed = landed_unit_ids(base)?;
    Ok(pool::units(store)?
        .into_iter()
        .filter(|unit| unit.state == pool::IN_FLIGHT)
        .map(|unit| {
            let lane = owners
                .iter()
                .rev()
                .find(|(owned, _)| *owned == unit.id)
                .and_then(|(_, lane)| lanes.iter().find(|(id, _)| id == lane))
                .map(|(_, state)| *state);
            let lane = match lane {
                None => PoolLane::Absent,
                Some(state) if state.is_settled() => PoolLane::Settled,
                // A running lane, or a word this build does not know: never read as ended.
                Some(_) => PoolLane::Running,
            };
            let head_on_main = landed.contains(&unit.id);
            (unit.id, InFlightFacts { lane, head_on_main })
        })
        .collect())
}

/// The unit ids named by the subjects of the non-merge commits on `base`: the text before the first
/// `:`, when it has no space.
fn landed_unit_ids(base: &str) -> Result<HashSet<String>, String> {
    let output = std::process::Command::new("git")
        .args(["log", base, "--no-merges", "--format=%s"])
        .output()
        .map_err(|error| format!("git log {base}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git log {base}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|subject| subject.split(':').next())
        .filter(|id| !id.is_empty() && !id.contains(' '))
        .map(str::to_owned)
        .collect())
}

/// The git ref a unit's landing is read from: the `lanes.reviewBase` setting, which names the trunk.
fn landing_base(trust_override: Option<bool>) -> anyhow::Result<String> {
    let setup = Setup::load(trust_override)?;
    Ok(setup.loaded.settings.get::<LanesSettings>().review_base.clone())
}

/// The store the reconcile reads and writes: `ORCH_STORE`, else the `orchestrate.store` setting.
fn reconcile_store(trust_override: Option<bool>) -> anyhow::Result<String> {
    let env_store = std::env::var("ORCH_STORE").unwrap_or_default();
    if !env_store.trim().is_empty() {
        return Ok(env_store);
    }
    let setup = Setup::load(trust_override)?;
    let store = setup.loaded.settings.get::<OrchestrateSettings>().store.clone();
    anyhow::ensure!(!store.trim().is_empty(), "no orch store: set ORCH_STORE or orchestrate.store");
    Ok(store)
}

/// The `orchestrate.store` value, read only when frank-orch would otherwise refuse for want of a store.
fn configured_store(argv: &[String], trust_override: Option<bool>) -> anyhow::Result<Option<String>> {
    let env_store = std::env::var("ORCH_STORE").unwrap_or_default();
    if !env_store.trim().is_empty() || argv.iter().any(|t| t == "--store" || t.starts_with("--store=")) {
        return Ok(None);
    }
    let setup = Setup::load(trust_override)?;
    let store = setup.loaded.settings.get::<OrchestrateSettings>().store.clone();
    Ok((!store.trim().is_empty()).then_some(store))
}
