//! Bench slice: build and landing.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use frank_settings::session_search::SessionSearchSettings;

use super::{Ctx, Part, Row, Unit, ms};

const WARMUP_BUDGET: Duration = Duration::from_secs(240);
const SAMPLE_BUDGET: Duration = Duration::from_secs(45);
const TOUCHED: &str = "crates/frank-cli/src/main.rs";

pub fn measure(ctx: &Ctx) -> Vec<Row> {
    let mut rows = Vec::new();
    match ctx.repo.as_deref() {
        Some(repo) => {
            rows.extend(cargo_rows(ctx, repo));
            rows.extend(gate_rows(repo, ctx.landings_dir.as_ref()));
        }
        None => {
            for name in ["cargo no-op", "cargo touch one file", "landing gate"] {
                rows.push(Row::skipped(
                    Part::BuildLanding,
                    name,
                    "not inside a checkout and no --repo given",
                ));
            }
        }
    }
    rows.extend(recorded_rows(&ctx.agent_dir));
    rows.push(Row::skipped(
        Part::BuildLanding,
        "frank land",
        "runs a real landing that pushes master; the gate steps are read from the last landing's logs instead",
    ));
    rows
}

struct CargoRun {
    elapsed: Duration,
    compiled: Vec<String>,
}

fn run_cargo(verb: &str, dir: &Path, target: &Path, budget: Duration) -> anyhow::Result<CargoRun> {
    let start = Instant::now();
    let mut child = Command::new("cargo")
        .args([verb, "-p", "frank-cli", "-p", "frank-daemon-bin", "-p", "frank-panel-bin", "--color", "never"])
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
        }
        text
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > budget {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            anyhow::bail!("cargo {verb} still running after {}s", budget.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let elapsed = start.elapsed();
    let text = reader.join().unwrap_or_default();
    anyhow::ensure!(status.success(), "cargo {verb} exited with {status}");
    let compiled = text
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Compiling "))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    Ok(CargoRun { elapsed, compiled })
}

fn cargo_rows(ctx: &Ctx, repo: &Path) -> Vec<Row> {
    let skip = |why: String| {
        vec![
            Row::skipped(Part::BuildLanding, "cargo no-op", why.clone()),
            Row::skipped(Part::BuildLanding, "cargo touch one file", why),
        ]
    };
    let source_target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| repo.join("target"), PathBuf::from);
    let source_debug = source_target.join("debug");
    if !source_debug.is_dir() {
        return skip(format!(
            "no warm target at {}; a cold workspace build costs minutes",
            source_debug.display()
        ));
    }
    let verb = if source_debug.join("frank").exists() {
        "build"
    } else {
        "check"
    };
    let warm = match run_cargo(verb, repo, &source_target, WARMUP_BUDGET) {
        Ok(run) => run,
        Err(error) => return skip(format!("warming the target: {error:#}")),
    };
    let label = format!("cargo {verb} -p frank-cli -p frank-daemon-bin -p frank-panel-bin");

    let mut rows = Vec::new();
    let mut noop = Vec::new();
    let mut noop_compiled = 0;
    for _ in 0..ctx.runs {
        match run_cargo(verb, repo, &source_target, WARMUP_BUDGET) {
            Ok(run) => {
                noop_compiled += run.compiled.len();
                noop.push(ms(run.elapsed));
            }
            Err(error) => {
                rows.push(Row::skipped(
                    Part::BuildLanding,
                    format!("{label} no-op"),
                    format!("{error:#}"),
                ));
                break;
            }
        }
    }
    if !noop.is_empty() {
        let limiter = if noop_compiled == 0 {
            format!(
                "cargo freshness scan of the workspace graph: 0 crates recompiled (warm-up compiled {})",
                warm.compiled.len()
            )
        } else {
            format!(
                "not a true no-op: {noop_compiled} crates recompiled across samples, so rustc bounds it"
            )
        };
        rows.push(Row::from_samples(
            Part::BuildLanding,
            format!("{label} no-op"),
            Unit::Ms,
            noop,
            limiter,
        ));
    }

    let file = repo.join(TOUCHED);
    let started = Instant::now();
    let mut touch = Vec::new();
    let mut crates: Vec<String> = Vec::new();
    for _ in 0..ctx.runs {
        if started.elapsed() > SAMPLE_BUDGET {
            break;
        }
        let touched = std::fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|handle| handle.set_modified(SystemTime::now()));
        if let Err(error) = touched {
            rows.push(Row::skipped(
                Part::BuildLanding,
                format!("{label} touch {TOUCHED}"),
                format!("touching {}: {error}", file.display()),
            ));
            return rows;
        }
        match run_cargo(verb, repo, &source_target, WARMUP_BUDGET) {
            Ok(run) => {
                crates = run.compiled;
                touch.push(ms(run.elapsed));
            }
            Err(error) => {
                rows.push(Row::skipped(
                    Part::BuildLanding,
                    format!("{label} touch {TOUCHED}"),
                    format!("{error:#}"),
                ));
                return rows;
            }
        }
    }
    let name = format!("{label} touch {TOUCHED}");
    if touch.is_empty() {
        rows.push(Row::skipped(
            Part::BuildLanding,
            name,
            "sample budget spent before one sample",
        ));
    } else {
        let limiter = if verb == "build" {
            format!(
                "rustc codegen and link of frank-cli (cargo rebuilt: {})",
                crates.join(", ")
            )
        } else {
            format!(
                "rustc type-check, no codegen or link (cargo rebuilt: {})",
                crates.join(", ")
            )
        };
        rows.push(Row::from_samples(
            Part::BuildLanding,
            name,
            Unit::Ms,
            touch,
            limiter,
        ));
    }
    rows
}

/// Reads `gate-steps.tsv` from the directory of the landing record (`gate.landingsFile`, beside it
/// in the agent data dir), which `tools/land-branch.sh --gate` appends one row per step to: run id,
/// branch, head, step, seconds, result, when. `LAND_GATE_STEPS` overrides the steps file itself.
/// Rows are grouped by run id, and the rows report the newest run that finished a build, clippy and
/// test, so a gate still in flight does not report half a run.
fn gate_rows(repo: &Path, landings_dir: Option<&PathBuf>) -> Vec<Row> {
    let steps_file = std::env::var_os("LAND_GATE_STEPS")
        .map(PathBuf::from)
        .or_else(|| landings_dir.map(|dir| dir.join("gate-steps.tsv")));
    let gate_skip = |why: String| {
        ["gate build", "gate clippy", "gate test"]
            .map(|name| {
                Row::skipped(
                    Part::BuildLanding,
                    format!("last landing {name}"),
                    why.clone(),
                )
            })
            .to_vec()
    };
    let lander = match frank_settings::task::landing_scripts() {
        Ok(scripts) => scripts.lander,
        Err(error) => return gate_skip(format!("task.landScript unreadable: {error:#}")),
    };
    if lander.is_empty() {
        return gate_skip("task.landScript is not set".to_owned());
    }
    let script = repo.join(&lander);
    if !script.exists() {
        return gate_skip(format!("{} does not exist", script.display()));
    }
    let Some(steps_file) = steps_file else {
        return gate_skip(
            "the landing record's directory is unknown and LAND_GATE_STEPS is not set".to_owned(),
        );
    };
    let text = match std::fs::read_to_string(&steps_file) {
        Ok(text) => text,
        Err(error) => {
            return gate_skip(format!(
                "{} is unreadable ({error}); a gate appends its step seconds there",
                steps_file.display()
            ));
        }
    };
    let mut runs: Vec<GateRun> = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 7 {
            continue;
        }
        let (id, branch, head, name, seconds, result, when) = (
            fields[0], fields[1], fields[2], fields[3], fields[4], fields[5], fields[6],
        );
        let Ok(seconds) = seconds.parse::<f64>() else {
            continue;
        };
        let index = match runs.iter().position(|entry| entry.id == id) {
            Some(index) => index,
            None => {
                runs.push(GateRun {
                    id: id.to_owned(),
                    branch: branch.to_owned(),
                    head: head.to_owned(),
                    steps: Vec::new(),
                });
                runs.len() - 1
            }
        };
        if result == "PASS" {
            runs[index]
                .steps
                .push((name.to_owned(), seconds, when.to_owned()));
        }
    }
    let complete = |run: &GateRun| {
        ["build", "clippy", "test"]
            .iter()
            .all(|name| run.steps.iter().any(|(step, _, _)| step.as_str() == *name))
    };
    let Some(run) = runs.iter().rev().find(|run| complete(run)) else {
        return gate_skip(format!(
            "{} records no gate that finished a build, clippy and test",
            steps_file.display()
        ));
    };
    ["build", "clippy", "test"]
        .iter()
        .filter_map(|name| {
            let (step, seconds, when) =
                run.steps.iter().find(|(step, _, _)| step.as_str() == *name)?;
            Some(Row::from_samples(
                Part::BuildLanding,
                format!("last landing gate {step}"),
                Unit::Ms,
                vec![*seconds * 1000.0],
                format!(
                    "{step} as the landing gate (task.landScript --gate) timed it for {} at head {} on {}, one run; recorded in {}",
                    run.branch,
                    run.head,
                    when,
                    steps_file.display()
                ),
            ))
        })
        .collect()
}

/// One `--gate` run's step rows, keyed by the run id land-branch.sh writes.
struct GateRun {
    id: String,
    branch: String,
    head: String,
    steps: Vec<(String, f64, String)>,
}

/// The session archive `sessionSearch.archivePath` names, read from the agent's settings file: the
/// bench has the agent dir, not a loaded `Setup`.
fn archive_path(agent_dir: &Path) -> anyhow::Result<PathBuf> {
    let global = frank_settings::load(
        &agent_dir.join(frank_settings::FILE),
        Path::new(""),
        false,
    )?;
    let search = global.settings.get::<SessionSearchSettings>();
    frank_archive::session_archive::archive_path(agent_dir, search.archive_path.as_deref())
}

fn recorded_rows(agent_dir: &Path) -> Vec<Row> {
    let build = "recorded build seconds";
    let db = match archive_path(agent_dir) {
        Ok(db) => db,
        Err(error) => {
            return vec![
                Row::skipped(Part::BuildLanding, build, format!("{error:#}")),
                Row::skipped(
                    Part::BuildLanding,
                    "recorded landing seconds",
                    "no session archive path",
                ),
            ];
        }
    };
    if !db.exists() {
        return vec![
            Row::skipped(
                Part::BuildLanding,
                build,
                format!("{} does not exist", db.display()),
            ),
            Row::skipped(
                Part::BuildLanding,
                "recorded landing seconds",
                "no session archive",
            ),
        ];
    }
    let output = Command::new("sqlite3")
        .args(["-readonly", "-noheader"])
        .arg(&db)
        .arg("SELECT seconds FROM build WHERE seconds IS NOT NULL")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let build_row = match output {
        Ok(out) if out.status.success() => {
            let seconds: Vec<f64> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| line.trim().parse::<f64>().ok())
                .map(|value| value * 1000.0)
                .collect();
            if seconds.is_empty() {
                Row::skipped(
                    Part::BuildLanding,
                    build,
                    "the archive's `build` table has no rows (no builds.tsv imported)",
                )
            } else {
                Row::from_samples(
                    Part::BuildLanding,
                    build,
                    Unit::Ms,
                    seconds,
                    "recorded history of unit builds in the archive's `build` table, not a fresh run",
                )
            }
        }
        _ => Row::skipped(
            Part::BuildLanding,
            build,
            "sqlite3 could not read the session archive",
        ),
    };
    vec![
        build_row,
        Row::skipped(
            Part::BuildLanding,
            "recorded landing seconds",
            "the archive's `landing` table stores tag, sha, ts and units, no duration",
        ),
    ]
}
