//! Bench slice: Frank against omp and pi, measured the same way.
//!
//! Each rival runs from the PATH it is installed on; nothing is built or configured for it. A row a
//! rival cannot take is recorded as skipped with the reason, never dropped. Frank's one-shot runs on
//! its scripted provider, omp's on a loopback stub with `--auto-approve`, and pi has no provider, so
//! its turn rows are skipped.

use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};

use super::attach::LoopbackStub;
use super::{Ctx, Part, Row, Unit, forget_group, ms, spawn_group, time_group};

/// The rivals slice takes its own fixed counts, not `--runs`: the comparison needs 10 samples for a
/// stable spread no matter how the rest of the bench was invoked. docs/usage.md states this.
const SAMPLES: usize = 10;
const RSS_SAMPLES: usize = 3;
/// The scripted provider's reply counter is per process and one turn makes one request, so every
/// process needs one reply; 4 leaves a retry margin.
const SCRIPTED_REPLIES: usize = 4;
const MIB: f64 = 1_048_576.0;
const TIME: &str = "/usr/bin/time";
const RSS_LABEL: &str = "maximum resident set size";
const WHY_CHARS: usize = 120;
const FRANK: &str = "frank";
const OMP: &str = "omp";
const PI: &str = "pi";
const ROW_KINDS: [&str; 6] = [
    "version",
    "one-shot",
    "first-token",
    "rss",
    "rss turn",
    "binary",
];
const PROMPT: &str = "Reply with the word ready.";
const ONE_SHOT: [&str; 6] = [
    "--no-approve",
    "--no-session",
    "--model",
    "scripted/scripted-1",
    "-p",
    PROMPT,
];
const OMP_PROVIDER: &str = "bench-stub";
const OMP_MODEL: &str = "bench-stub/stub-1";
const OMP_HOME: &str = "omp-home";
/// omp has no `--no-approve`: its run path refuses the flag. `--auto-approve` is the flag it documents
/// for running tools without approval prompts.
const OMP_ONE_SHOT: [&str; 6] = [
    "--auto-approve",
    "--no-session",
    "--model",
    OMP_MODEL,
    "-p",
    PROMPT,
];
const FIRST_TOKEN: [&str; 8] = [
    "--mode",
    "json",
    "--print",
    PROMPT,
    "--no-approve",
    "--no-session",
    "--model",
    "scripted/scripted-1",
];
const REPLY: &str = r#"{"content":[{"type":"text","text":"ready"}],"api":"scripted","provider":"scripted","model":"scripted-1","usage":{"input":1,"output":1,"totalTokens":2},"stopReason":"stop","timestamp":1}"#;
const NO_MOCK: &str = "a one-shot makes a real model call and the bench ships no stub server for ";
const NO_TURN_RSS: &str = "no one-shot without a model call";

struct Rival {
    name: &'static str,
    path: Option<PathBuf>,
}

pub(crate) fn measure(ctx: &Ctx) -> Vec<Row> {
    rivals(ctx)
        .iter()
        .flat_map(|rival| measure_rival(ctx, rival))
        .collect()
}

fn rivals(ctx: &Ctx) -> [Rival; 3] {
    [
        Rival {
            name: FRANK,
            path: Some(ctx.binary.clone()),
        },
        Rival {
            name: OMP,
            path: on_path(OMP),
        },
        Rival {
            name: PI,
            path: on_path(PI),
        },
    ]
}

/// The first PATH entry holding `name` as a file. Nothing is spawned to find it.
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn measure_rival(ctx: &Ctx, rival: &Rival) -> Vec<Row> {
    let name = rival.name;
    let Some(bin) = rival.path.as_deref() else {
        return skip_all(name, &format!("not installed: no {name} on PATH"));
    };
    let mib = match size_mib(bin) {
        Ok(mib) => mib,
        Err(e) => return skip_all(name, &format!("{e:#}")),
    };
    // Frank runs its one-shot on its scripted provider, omp on the loopback stub, and the other
    // rivals have no provider. `_stub` lives to the end of the function, so the stub outlives the probe.
    let (_stub, turn) = match name {
        FRANK => (None, turn_probe(ctx, name, bin)),
        OMP => match omp_stub(ctx) {
            Ok(stub) => (Some(stub), turn_probe(ctx, name, bin)),
            Err(error) => (None, Err(error)),
        },
        _ => (None, Err(anyhow!(no_turn(name)))),
    };
    let row = |kind: &str| format!("{name} {kind}");

    let version_limiter = if name == FRANK {
        format!("process exec and dyld of a {mib:.0} MiB binary")
    } else {
        "process exec and runtime start".to_owned()
    };
    let version = measured(
        row("version"),
        Unit::Ms,
        sample(SAMPLES, || timed(quiet(&mut command(bin, &["--version"])))),
        &version_limiter,
    );
    let rss = measured(
        row("rss"),
        Unit::Mib,
        sample(RSS_SAMPLES, || {
            peak_rss_mib(&mut wrapped(bin, &["--version"]), "the version run")
        }),
        "peak resident set of a --version run",
    );
    let (one_shot, first_token, rss_turn) = match &turn {
        Ok(()) => {
            let frank_only = format!(
                "not measured for {name}: the bench times the json event stream and the rss of a turn for frank only"
            );
            let (first_token, rss_turn) = if name == FRANK {
                (
                    measured(
                        row("first-token"),
                        Unit::Ms,
                        sample(SAMPLES, || first_token_ms(ctx, bin)),
                        "spawn to the first text event of a scripted json turn",
                    ),
                    measured(
                        row("rss turn"),
                        Unit::Mib,
                        sample(RSS_SAMPLES, || {
                            peak_rss_mib(
                                scripted(&mut wrapped(bin, &ONE_SHOT), ctx),
                                "the scripted one-shot turn",
                            )
                        }),
                        "peak resident set of a scripted one-shot turn",
                    ),
                )
            } else {
                (
                    Row::skipped(Part::Rivals, row("first-token"), frank_only.clone()),
                    Row::skipped(Part::Rivals, row("rss turn"), frank_only),
                )
            };
            (
                measured(
                    row("one-shot"),
                    Unit::Ms,
                    sample(SAMPLES, || timed(quiet(&mut turn_command(ctx, name, bin)))),
                    if name == FRANK {
                        "complete one-shot turn on the scripted provider, no network"
                    } else {
                        "complete one-shot turn on a loopback stub, no network"
                    },
                ),
                first_token,
                rss_turn,
            )
        }
        Err(why) => {
            let why = format!("{why:#}");
            let rss_why = if name == FRANK {
                why.clone()
            } else {
                NO_TURN_RSS.to_owned()
            };
            (
                Row::skipped(Part::Rivals, row("one-shot"), why.clone()),
                Row::skipped(Part::Rivals, row("first-token"), why),
                Row::skipped(Part::Rivals, row("rss turn"), rss_why),
            )
        }
    };
    let binary_limiter = if name == PI {
        "file size of the entry script (node shebang), not the runtime it runs on"
    } else {
        "file size of the binary"
    };
    let binary = Row::from_samples(
        Part::Rivals,
        row("binary"),
        Unit::Mib,
        vec![mib],
        binary_limiter,
    );
    vec![version, one_shot, first_token, rss, rss_turn, binary]
}

fn no_turn(name: &str) -> String {
    format!("{NO_MOCK}{name}")
}

/// Every row of a rival that cannot be measured at all, with one reason.
fn skip_all(name: &str, why: &str) -> Vec<Row> {
    ROW_KINDS
        .iter()
        .map(|kind| Row::skipped(Part::Rivals, format!("{name} {kind}"), why))
        .collect()
}

fn measured(name: String, unit: Unit, samples: anyhow::Result<Vec<f64>>, limiter: &str) -> Row {
    match samples {
        Ok(samples) => Row::from_samples(Part::Rivals, name, unit, samples, limiter),
        Err(e) => Row::skipped(Part::Rivals, name, format!("{e:#}")),
    }
}

/// One untimed run, then `runs` timed ones. The untimed run keeps the first sample from reading the
/// binary off disk.
fn sample(runs: usize, mut run: impl FnMut() -> anyhow::Result<f64>) -> anyhow::Result<Vec<f64>> {
    run()?;
    (0..runs).map(|_| run()).collect()
}

fn timed(command: &mut Command) -> anyhow::Result<f64> {
    time_group(command).map(ms)
}

fn quiet(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

fn command(bin: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(bin);
    command.args(args);
    command
}

/// `bin args` under `/usr/bin/time -l`, which reports the peak resident set on stderr.
fn wrapped(bin: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(TIME);
    command.arg("-l").arg(bin).args(args);
    command
}

/// The variables omp's one-shot keeps from the bench's environment. omp finds its config dir through
/// variables the shell that runs the bench may export (a bench run inside an omp shell has one), so
/// omp gets this list and nothing else from the environment.
const OMP_ENV: [&str; 3] = ["PATH", "TMPDIR", "LANG"];

/// One one-shot turn of a rival: omp's in a cleared environment with its own HOME, Frank's on its
/// scripted provider.
fn turn_command(ctx: &Ctx, name: &str, bin: &Path) -> Command {
    if name == OMP {
        let mut cmd = command(bin, &OMP_ONE_SHOT);
        cmd.env_clear()
            .current_dir(&ctx.scratch)
            .env("HOME", ctx.scratch.join(OMP_HOME));
        for key in OMP_ENV {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    } else {
        let mut cmd = command(bin, &ONE_SHOT);
        scripted(&mut cmd, ctx);
        cmd
    }
}

/// The one-shot turn makes no network call because the stub answers it, and omp reads its models
/// from HOME.
fn omp_stub(ctx: &Ctx) -> anyhow::Result<LoopbackStub> {
    let stub = LoopbackStub::start(1, Duration::ZERO)?;
    let agent = ctx.scratch.join(OMP_HOME).join(".omp").join("agent");
    fs::create_dir_all(&agent)?;
    frank_fs::durable_write::durable_write(
        &agent.join("models.yml"),
        format!(
            "providers:\n  {OMP_PROVIDER}:\n    api: openai-completions\n    baseUrl: http://127.0.0.1:{}/v1\n    apiKey: bench-key\n    models:\n      - id: stub-1\n",
            stub.port
        )
        .as_bytes(),
    )?;
    Ok(stub)
}

/// Points Frank at the scripted provider and the scratch dir, so a one-shot turn makes no model call.
fn scripted<'a>(command: &'a mut Command, ctx: &Ctx) -> &'a mut Command {
    command
        .current_dir(&ctx.scratch)
        .env("FRANK_CODING_AGENT_DIR", &ctx.scratch)
        .env("FRANK_SCRIPTED_REPLIES", scripted_replies())
        .env(
            "FRANK_SCRIPTED_LOG",
            ctx.scratch.join("rivals-scripted.log"),
        )
}

fn scripted_replies() -> String {
    format!("[{}]", [REPLY; SCRIPTED_REPLIES].join(","))
}

/// One untimed one-shot turn. It fails when the binary has no scripted provider; the error's opening
/// characters are the reason the turn rows carry, because the cause comes first and a model list follows.
fn turn_probe(ctx: &Ctx, name: &str, bin: &Path) -> anyhow::Result<()> {
    let mut command = turn_command(ctx, name, bin);
    let child = spawn_group(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let pid = child.id();
    let waited = child.wait_with_output();
    forget_group(pid);
    let out = waited?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let words = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
    let head: String = words.chars().take(WHY_CHARS).collect();
    if head.is_empty() {
        bail!("exited with {}", out.status);
    }
    bail!("{head}")
}

/// Spawn to the first text event of a scripted json turn. `--mode json` writes one event per line,
/// and the lines before a text event (`agent_start`, `turn_start`, the user message, the request
/// envelope, the empty assistant `message_start`) carry no token. The rest of stdout is drained and
/// the child reaped before returning, so no run leaves a zombie.
fn first_token_ms(ctx: &Ctx, bin: &Path) -> anyhow::Result<f64> {
    let mut spawn = command(bin, &FIRST_TOKEN);
    spawn
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    scripted(&mut spawn, ctx);
    let start = Instant::now();
    let mut child = spawn_group(&mut spawn)?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("stdout is not piped"))?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let token_at: anyhow::Result<std::time::Duration> = loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break Err(anyhow!("the json stream ended before a text event")),
            Ok(_) if token_line(&line) => break Ok(start.elapsed()),
            Ok(_) => continue,
            Err(err) => break Err(err.into()),
        }
    };
    let drained = io::copy(&mut reader, &mut io::sink());
    let waited = child.wait();
    forget_group(pid);
    let status = waited?;
    let since_spawn = token_at?;
    drained?;
    ensure!(
        status.success(),
        "the scripted json turn exited with {status}"
    );
    Ok(ms(since_spawn))
}

/// True when the json line is a `message_update` carrying a text event, the first token.
fn token_line(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .filter(|event| event["type"] == "message_update")
        .and_then(|event| event["event"]["type"].as_str().map(str::to_owned))
        .is_some_and(|kind| kind.starts_with("text"))
}

/// Peak resident set of a `/usr/bin/time -l` command, in MiB. `what` names the run in errors, so
/// no error text carries the command's environment.
fn peak_rss_mib(command: &mut Command, what: &str) -> anyhow::Result<f64> {
    ensure!(Path::new(TIME).is_file(), "{TIME} is missing");
    let mut child = spawn_group(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )?;
    let pid = child.id();
    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("stderr is not piped"))?
        .read_to_end(&mut stderr)?;
    let waited = child.wait();
    forget_group(pid);
    let status = waited?;
    ensure!(status.success(), "{what} under {TIME} exited with {status}");
    let text = String::from_utf8_lossy(&stderr);
    // macOS prints the byte count before the label: `  1114112  maximum resident set size`.
    let bytes: f64 = text
        .lines()
        .find(|line| line.contains(RSS_LABEL))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|number| number.parse().ok())
        .with_context(|| format!("no `{RSS_LABEL}` line in {TIME} output"))?;
    Ok(bytes / MIB)
}

fn size_mib(bin: &Path) -> anyhow::Result<f64> {
    Ok(fs::metadata(bin)?.len() as f64 / MIB)
}
