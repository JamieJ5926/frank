//! The factory's front door. `gate` gates the checked-out branch; `land <branch>` moves the trunk to its gated head.
//! Exit status: 0 `READY` or `LANDED`, 3 `REFUSED`, 12 `UNCONFIRMED` (`land` pushed, but the trunk could not be read
//! back; do not push again), 64 usage error.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result};
use frank_build::git::Git;
use frank_build::land;
use frank_build::refusal;
use frank_build::settings::{DEFAULT_GIT_TIMEOUT_SECS, Settings, default_landings_file, expand_home};
use frank_build::gate;

// frank-factory is L1 and frank-rpc is L2, so it cannot name frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV; the name is
// spelled out here and must match that const's value. Presence (non-empty) marks a process inside lane tools.
const LANE_SOCKET_ENV: &str = "FRANK_LANE_DAEMON_SOCKET";
// The lane a process inside lane tools belongs to, which the daemon sets (`frank_proc`'s `LANE_OWNER_MARKER`, same value).
const LANE_OWNER_ENV: &str = "FRANK_LANE_OWNER";

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            println!("REFUSED {err:#}");
            ExitCode::from(3)
        }
    }
}

struct Cli {
    verb: Verb,
    trunk: Option<String>,
    remote: Option<String>,
    pass_env: Vec<String>,
    git_timeout_secs: u64,
    landings: Option<PathBuf>,
    cargo_runner: Option<String>,
}

enum Verb {
    Gate,
    Land(String),
}

fn parse_args(args: &[String]) -> std::result::Result<Cli, ()> {
    let mut trunk = None;
    let mut remote = None;
    let mut pass_env: Vec<String> = Vec::new();
    let mut git_timeout_secs = DEFAULT_GIT_TIMEOUT_SECS;
    let mut landings = None;
    let mut cargo_runner = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--trunk" => {
                let val = args.get(i + 1).ok_or(())?;
                trunk = Some(val.clone());
                i += 2;
            }
            "--remote" => {
                let val = args.get(i + 1).ok_or(())?;
                remote = Some(val.clone());
                i += 2;
            }
            "--pass-env" => {
                let val = args.get(i + 1).ok_or(())?;
                pass_env.push(val.clone());
                i += 2;
            }
            other if other.starts_with("--pass-env=") => {
                pass_env.push(other.trim_start_matches("--pass-env=").to_string());
                i += 1;
            }
            "--git-timeout" => {
                let val = args.get(i + 1).ok_or(())?;
                git_timeout_secs = val.parse().map_err(|_| ())?;
                i += 2;
            }
            "--landings" => {
                let val = args.get(i + 1).ok_or(())?;
                if val.is_empty() {
                    return Err(());
                }
                landings = Some(PathBuf::from(val));
                i += 2;
            }
            other if other.starts_with("--landings=") => {
                let val = other.trim_start_matches("--landings=");
                if val.is_empty() {
                    return Err(());
                }
                landings = Some(PathBuf::from(val));
                i += 1;
            }
            other if other.starts_with("--git-timeout=") => {
                git_timeout_secs = other.trim_start_matches("--git-timeout=").parse().map_err(|_| ())?;
                i += 1;
            }
            other if other.starts_with("--trunk=") => {
                trunk = Some(other.trim_start_matches("--trunk=").to_string());
                i += 1;
            }
            other if other.starts_with("--remote=") => {
                remote = Some(other.trim_start_matches("--remote=").to_string());
                i += 1;
            }
            "--cargo-runner" => {
                let val = args.get(i + 1).ok_or(())?;
                cargo_runner = Some(val.clone());
                i += 2;
            }
            other if other.starts_with("--cargo-runner=") => {
                cargo_runner = Some(other.trim_start_matches("--cargo-runner=").to_string());
                i += 1;
            }
            other if other.starts_with('-') => return Err(()),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let verb = match positional.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["gate"] => Verb::Gate,
        ["land", branch] => Verb::Land((*branch).to_string()),
        _ => return Err(()),
    };
    // Only `land` appends a row, so a landings file named with `gate` would be ignored.
    if landings.is_some() && !matches!(verb, Verb::Land(_)) {
        return Err(());
    }
    // The operator's git keeps HOME and PATH unless the command line names its own list.
    if pass_env.is_empty() {
        pass_env = vec!["HOME".to_string(), "PATH".to_string()];
    }
    Ok(Cli {
        verb,
        trunk,
        remote,
        pass_env,
        git_timeout_secs,
        landings,
        cargo_runner,
    })
}

fn real_main() -> Result<ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The gate times every phase of its own process from here, so this Instant is the start of the first row it writes.
    let started = std::time::Instant::now();
    let Ok(cli) = parse_args(&args) else {
        eprintln!(
            "usage: frank-factory gate [--trunk <branch>] [--remote <name>] [--pass-env <name>]... [--git-timeout <secs>] [--cargo-runner <words>] | frank-factory land <branch> [--trunk <branch>] [--remote <name>] [--pass-env <name>]... [--git-timeout <secs>] [--landings <file>] [--cargo-runner <words>]"
        );
        return Ok(ExitCode::from(64));
    };
    let outcome = run(&cli, started);
    // A land that did not land is recorded here, once, whatever step refused it. A refusal from land_verb records itself,
    // and a lane's REFUSED LANE is an exit code from run(), not an error, so it writes no row.
    if let (Verb::Land(branch), Err(err)) = (&cli.verb, &outcome) {
        let head = refused_head(&cli, branch);
        record_refusal(cli.landings.as_deref(), branch, &head, &format!("{err:#}"));
    }
    outcome
}

fn run(cli: &Cli, started: std::time::Instant) -> Result<ExitCode> {
    // A land from inside lane tools is refused before any git call: a lane stops at READY and sends root LANDABLE.
    // It is no landing attempt, so it returns its exit code rather than an error and real_main records no refusal row.
    if matches!(cli.verb, Verb::Land(_)) {
        if let Some(why) = refusal::lane_land_refusal(
            std::env::var_os(LANE_SOCKET_ENV).as_deref(),
            std::env::var_os(refusal::LAND_FROM_LANE_ENV).as_deref(),
        ) {
            println!("REFUSED {why}");
            return Ok(ExitCode::from(3));
        }
    }
    // The repository is the root of the checkout the command runs in, so a subdirectory finds the trunk's profiles/.
    let cwd = std::env::current_dir().context("current directory")?;
    let git = Git::find("git", &std::env::var_os("PATH").unwrap_or_default(), &cli.pass_env)?
        .with_timeout(cli.git_timeout_secs);
    let repo = PathBuf::from(git.text(&cwd, &["rev-parse", "--show-toplevel"]).context("repository root")?);
    let mut settings = Settings::resolve_with_git_timeout(
        &repo,
        cli.trunk.as_deref(),
        cli.remote.as_deref(),
        &cli.pass_env,
        cli.git_timeout_secs,
    )?;
    settings.cargo_runner = cli.cargo_runner.as_ref().map(|runner| expand_home(runner));
    match &cli.verb {
        Verb::Gate => gate_verb(&repo, &settings, started),
        Verb::Land(branch) => land_verb(&repo, &settings, branch, cli.landings.as_deref()),
    }
}

/// The head a refusal row names when no settings were read: the lane ref resolved from the current directory with the
/// git the command would run. `-` when git is not found or the ref does not resolve.
fn refused_head(cli: &Cli, branch: &str) -> String {
    let git = Git::find("git", &std::env::var_os("PATH").unwrap_or_default(), &cli.pass_env)
        .map(|git| git.with_timeout(cli.git_timeout_secs));
    match (git, std::env::current_dir()) {
        (Ok(git), Ok(cwd)) => land::refusal_head(&git, &cwd, branch),
        _ => "-".to_string(),
    }
}

/// Appends the row of a `land` attempt that did not land, to the file beside the landings ledger the attempt would have
/// written: `--landings`, else the default. A failed write prints one line on stderr; the attempt keeps its exit code.
fn record_refusal(landings: Option<&Path>, branch: &str, head: &str, reason: &str) {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let actor = env(LANE_OWNER_ENV).or_else(|| env("USER")).unwrap_or_else(|| "-".to_string());
    let row = land::RefusalRow {
        unit: branch,
        head,
        actor: &actor,
        reason,
    };
    let landings = match landings {
        Some(path) => Ok(path.to_path_buf()),
        None => default_landings_file(),
    };
    match landings {
        Ok(path) => {
            if let Err(err) = land::record_refusal(&path, &row) {
                eprintln!("land: {} not written: {err:#}", land::refusals_path(&path).display());
            }
        }
        Err(err) => eprintln!("land: refusal row not written: {err:#}"),
    }
}

fn gate_verb(repo: &Path, settings: &Settings, started: std::time::Instant) -> Result<ExitCode> {
    match gate::run(repo, settings, started) {
        Ok(green) => {
            println!("READY {}", green.head());
            Ok(ExitCode::SUCCESS)
        }
        Err(refusal) => {
            println!("REFUSED {refusal}");
            Ok(ExitCode::from(3))
        }
    }
}

fn land_verb(repo: &Path, settings: &Settings, branch: &str, landings: Option<&Path>) -> Result<ExitCode> {
    let started = Instant::now();
    // No live step here: `land.liveCommand` is read by `frank land` only, and frank-factory depends on frank-build alone.
    match land::land_lane(repo, settings, branch, &[], 0) {
        Ok(landed) => {
            println!("LANDED {} {}", landed.target, landed.head);
            // The land already moved the trunk, so a failed append warns and the exit stays 0. The unit cell drops the
            // `origin/` and `fix/` prefixes, as tools/land-branch.sh's `unit=${branch#origin/}; unit=${unit#fix/}` does.
            let unit = branch.strip_prefix("origin/").unwrap_or(branch);
            let unit = unit.strip_prefix("fix/").unwrap_or(unit);
            // Measured before the lane lookup, so the duration cell does not grow with it.
            let secs = started.elapsed().as_secs();
            let record = match landings {
                Some(path) => Ok(path.to_path_buf()),
                None => default_landings_file(),
            }
            .and_then(|path| {
                // tools/root-land.sh names the Frank unit head it squashed; a landing run by hand has none and keeps the landed head.
                let gated = std::env::var("FRANK_LAND_GATED_SHA").ok().filter(|sha| !sha.is_empty());
                let lane = land::landed_lanes(repo, settings, &landed, gated.as_deref());
                // tools/land-batch.sh and tools/land-branch.sh measure the review and name it here, the row's review cell;
                // a landing run by hand measures none, which the cell writes as `unreported`.
                let review = std::env::var("LAND_REVIEW").ok();
                let tier = std::env::var("LAND_REVIEW_TIER").ok();
                land::record_landing(
                    &path,
                    &land::LandingRow {
                        unit,
                        head: &landed.head,
                        gated: gated.as_deref(),
                        lane: &lane,
                        secs,
                        tier: tier.as_deref(),
                        review: review.as_deref(),
                    },
                )
            });
            if let Err(err) = record {
                println!("land: landings row not written ({err:#}); {branch} {} is in {} without its record", landed.head, landed.target);
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(refusal) => {
            let head = land::refusal_head(&settings.git, repo, branch);
            record_refusal(landings, branch, &head, &refusal.to_string());
            match refusal {
                // The message itself starts `UNCONFIRMED `.
                refusal::Refusal::Failed(why) if why.starts_with(land::UNCONFIRMED) => {
                    println!("{why}");
                    Ok(ExitCode::from(12))
                }
                refusal => {
                    println!("REFUSED {refusal}");
                    Ok(ExitCode::from(3))
                }
            }
        }
    }
}
