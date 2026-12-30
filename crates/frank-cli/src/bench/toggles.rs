//! Bench slice: what each perf toggle buys, at the surfaces this binary can reach from a child
//! process (`config show` and `prompt dump`).
//!
//! The inventory covered here is exactly the rows below: the ten perf keys of
//! `tests/bench/profiles/perf/profile.toml` (`ALL_OFF`, measured together) plus the other keys,
//! flags and no-toggle surfaces named in `WHY`. Rows beyond the 10 profile keys and the measured
//! surfaces are named-not-dropped — each is listed as skipped, never silently absent. No
//! completeness is claimed beyond the rows present: a key with no row here is not covered.
//!
//! Only three rows are measured here: the ten perf keys off together against `config show` and
//! against `prompt dump`, and `prompt.skills=false` against `prompt dump`. Turning one switch off
//! alone does not change what either command prints, so the other twenty rows are named and
//! skipped — never dropped, so the table never hides a gap — and each names its load surface and
//! where the per-toggle cost is measured instead: the registry doc in `crates/frank-settings`, or a
//! `tests/bench/rss-ablate.py` variant. `not measured: ...` is `Row::skipped`'s wording.

use std::fs;

use anyhow::Context as _;

use super::startup::{Home, prepare};
use super::{Ctx, Part, Row, Unit};

/// The ten keys `tests/bench/profiles/perf/profile.toml` sets false, as `[table] key` paths parsed
/// into the scratch `settings.toml` the same way `startup::prepare` drops its `DROPPED_KEYS`.
const ALL_OFF: &[(&[&str], &str)] = &[
    (&["metrics"], "enabled"),
    (&["sessionSearch"], "enabled"),
    (&["browser"], "enabled"),
    (&["panel"], "motion"),
    (&["magicKeywords"], "enabled"),
    (&["msg"], "enabled"),
    (&["extensions"], "ts"),
    (&[], "defaultExtensionHooks"),
    (&["eval"], "python"),
    (&["eval"], "js"),
];

/// Why each toggle gets no row of its own, in table order. The surface is what the switch gates,
/// and where its cost is measured when a row here cannot.
const WHY: &[(&str, &str)] = &[
    (
        "toggle: metrics.enabled",
        "the derived sqlite index behind `frank usage` is built and read inside a run, not by `config show` or `prompt dump`; its print-turn RSS cost is the `metrics-off` variant of tests/bench/rss-ablate.py (crates/frank-settings/src/metrics.rs: \"metrics.enabled\")",
    ),
    (
        "toggle: sessionSearch.enabled",
        "the session search tables of the same index and the `all_roles` search of `history_search` are built inside a run, not by `config show` or `prompt dump`; no rss-ablate variant isolates it — the load surface is crates/frank-settings/src/session_search.rs: \"sessionSearch.enabled\"",
    ),
    (
        "toggle: browser.enabled",
        "the bundled browser piece runs on `extensions.bun` inside a turn and serves `browser_read`; `config show` and `prompt dump` only parse the flag — the load surface is crates/frank-settings/src/browser.rs: \"browser.enabled\"",
    ),
    (
        "toggle: panel.motion",
        "the master switch over every `fx.*` animation surface plays in the chat frame loop, which neither command reaches; no rss-ablate variant isolates it — the load surface is crates/frank-settings/src/panel.rs: \"panel.motion\"",
    ),
    (
        "toggle: magicKeywords.enabled",
        "magic keywords act on a turn's prompt in the input box, so `prompt dump` output does not change and `config show` only parses the flag — the load surface is crates/frank-settings/src/magic.rs: \"magicKeywords.enabled\"",
    ),
    (
        "toggle: msg.enabled",
        "the `hub` tool and the chat's agent view live inside a run, so neither command reaches them; no rss-ablate variant isolates it — the load surface is crates/frank-settings/src/msg.rs: \"msg.enabled\"",
    ),
    (
        "toggle: extensions.ts",
        "the TypeScript extension host starts only inside a run (`--no-extensions` is its print-turn switch, the `no-extensions` variant of tests/bench/rss-ablate.py); `config show` and `prompt dump` only parse the flag — the load surface is crates/frank-settings/src/eval.rs: \"extensions.ts\"",
    ),
    (
        "toggle: defaultExtensionHooks",
        "whether the main agent's tool calls raise hooks is decided per tool call inside a run, so neither command reaches it; no rss-ablate variant isolates it — the load surface is crates/frank-settings/src/lib.rs: \"defaultExtensionHooks\"",
    ),
    (
        "toggle: eval.python",
        "the Python eval kernel starts inside a run and backs the `eval` tool's `py` language; neither command starts it, and no rss-ablate variant isolates it — the load surface is crates/frank-settings/src/eval.rs: \"eval.python\"",
    ),
    (
        "toggle: eval.js",
        "the JavaScript eval kernel starts inside a run and backs the `eval` tool's `js` language; neither command starts it, and no rss-ablate variant isolates it — the load surface is crates/frank-settings/src/eval.rs: \"eval.js\"",
    ),
    (
        "toggle: panel.enabled",
        "the live panel starts on a bare `frank` run and its feed ticks there; neither `config show` nor `prompt dump` starts it or ticks the feed — the load surface is crates/frank-settings/src/panel.rs: \"panel.enabled\"",
    ),
    (
        "toggle: panel.sampleMs",
        "spaces the panel-document tick, which runs only while a panel is attached; neither command attaches a panel — the load surface is crates/frank-settings/src/panel.rs: \"panel.sampleMs\"",
    ),
    (
        "toggle: compaction.enabled",
        "compaction runs inside a run when a session nears the model's context window at its thresholds; neither `config show` nor `prompt dump` compacts — the load surface is crates/frank-settings/src/session.rs: \"compaction.enabled\"",
    ),
    (
        "toggle: advisor.enabled",
        "the read-only advisor review runs after each turn inside a run when `modelRoles.advisor` resolves; neither command runs a turn — the load surface is crates/frank-settings/src/lib.rs: \"advisor.enabled\"",
    ),
    (
        "toggle: browser.sessionEnabled",
        "the persistent native `browser_session` session runs inside a turn when a run names it with `--tools`; neither command runs a turn — the load surface is crates/frank-settings/src/browser.rs: \"browser.sessionEnabled\"",
    ),
    (
        "toggle: spend.enabled",
        "the day-wide spend cap is checked per request inside a run, which neither command makes; note the `metrics-off` rss-ablate variant also sets `spend.enabled=false` — the load surface is crates/frank-settings/src/spend.rs: \"spend.enabled\"",
    ),
    (
        "toggle: mcp --no-mcp (no key)",
        "there is no `mcp.enabled` key: the registry has no entry for it (tests/bench/profiles/perf/profile.toml removed it), `crates/frank-settings/src/mcp.rs` holds only limits, and MCP is switched by the `--no-mcp` flag (crates/frank-cli/src/args.rs) inside a run — `config show` and `prompt dump` never start an MCP server",
    ),
    (
        "toggle: lsp (no toggle)",
        "there is no on/off key: `crates/frank-settings/src/lsp.rs` holds `lsp.servers` and timeouts only, so LSP servers start inside a run when a seat names them and neither command reaches that surface",
    ),
    (
        "toggle: rules (no toggle)",
        "there is no `rules.enabled` key: the registry has no entry for it (tests/bench/profiles/perf/profile.toml removed it), and no key in `ALL_OFF` gates rules loading — rules files are read into the prompt inside a run, and no row here reaches or isolates their cost",
    ),
    (
        "toggle: memory (no toggle)",
        "there is no `memory.enabled` key: the registry has no entry for it (tests/bench/profiles/perf/profile.toml removed it), and `MemorySettings` (crates/frank-settings/src/memory.rs:7-27) holds the dir, recall, resume, model, token, inject, consolidate, dedupe and `extract_roles` fields — none of them is an on/off switch, so nothing here can switch memory off",
    ),
];

pub fn measure(ctx: &Ctx) -> Vec<Row> {
    let mut rows: Vec<Row> = WHY
        .iter()
        .map(|(name, why)| Row::skipped(Part::Toggles, *name, *why))
        .collect();
    let home = Home {
        binary: &ctx.binary,
        dir: ctx.scratch.join("toggles"),
    };
    if let Err(error) = prepare(ctx, &home.dir) {
        let why = format!("could not prepare the scratch agent dir: {error:#}");
        rows.extend(measured_skipped(&why));
        return rows;
    }
    let _ = home.time(&["daemon", "stop"]);
    rows.extend(config_row(ctx, &home));
    rows.extend(prompt_row(
        ctx,
        &home,
        ALL_OFF,
        "toggle: all-off prompt dump delta",
    ));
    rows.extend(prompt_row(
        ctx,
        &home,
        &[(&["prompt"], "skills")],
        "toggle: prompt.skills=false prompt dump delta",
    ));
    let _ = home.time(&["daemon", "stop"]);
    rows
}

fn measured_skipped(why: &str) -> Vec<Row> {
    [
        "toggle: all-off config show delta",
        "toggle: all-off prompt dump delta",
        "toggle: prompt.skills=false prompt dump delta",
    ]
    .into_iter()
    .map(|name| Row::skipped(Part::Toggles, name, why))
    .collect()
}

/// Baseline minus all-off, interleaved, on `frank config show`: the settings load surface.
fn config_row(ctx: &Ctx, home: &Home) -> Vec<Row> {
    let name = "toggle: all-off config show delta";
    match delta(ctx, home, &["config", "show"], ALL_OFF) {
        Ok(Some(samples)) => {
            let mut row = Row::from_samples(Part::Toggles, name, Unit::Ms, samples, "");
            row.limiter = format!(
                "baseline minus all-off, interleaved, on `frank config show`: settings layer merge and origin tracking for every key; saved {:.1} ms (negative means all-off ran slower)",
                row.value
            );
            vec![row]
        }
        Ok(None) => vec![Row::skipped(
            Part::Toggles,
            name,
            "reach check failed: `frank config show` output is byte-identical with the ten perf keys off, so the switch does not reach this surface",
        )],
        Err(error) => vec![Row::skipped(Part::Toggles, name, format!("{error:#}"))],
    }
}

/// Baseline minus `keys` off, interleaved, on `frank prompt dump`.
fn prompt_row(ctx: &Ctx, home: &Home, keys: &[(&[&str], &str)], name: &str) -> Vec<Row> {
    match delta(ctx, home, &["prompt", "dump"], keys) {
        Ok(Some(samples)) => {
            let mut row = Row::from_samples(Part::Toggles, name, Unit::Ms, samples, "");
            row.limiter = format!(
                "baseline minus off, interleaved, on `frank prompt dump`: prompt asset reads, docs index and fingerprint over the dump the off settings assemble; saved {:.1} ms (negative means off ran slower)",
                row.value
            );
            vec![row]
        }
        Ok(None) => vec![Row::skipped(
            Part::Toggles,
            name,
            "reach check failed: `frank prompt dump` output is byte-identical with the switch off, so the switch does not reach this surface",
        )],
        Err(error) => vec![Row::skipped(Part::Toggles, name, format!("{error:#}"))],
    }
}

/// Interleaved baseline/off samples of `args`; `Ok(None)` when the off output is byte-identical to
/// the baseline, the reach check that demotes a row to skipped.
fn delta(
    ctx: &Ctx,
    home: &Home,
    args: &[&str],
    keys: &[(&[&str], &str)],
) -> anyhow::Result<Option<Vec<f64>>> {
    let settings = home.dir.join("settings.toml");
    let baseline_toml = fs::read_to_string(&settings).unwrap_or_default();
    let sampled = measure_delta(ctx, home, args, keys, &settings);
    // The baseline settings go back whatever the off runs did, so the next row starts clean.
    fs::write(&settings, &baseline_toml)?;
    sampled
}

fn measure_delta(
    ctx: &Ctx,
    home: &Home,
    args: &[&str],
    keys: &[(&[&str], &str)],
    settings: &std::path::Path,
) -> anyhow::Result<Option<Vec<f64>>> {
    let baseline = output(home, args)?;
    let baseline_toml = fs::read_to_string(settings).unwrap_or_default();
    set_keys(settings, keys)?;
    let off = output(home, args)?;
    if off == baseline {
        return Ok(None);
    }
    let mut samples = Vec::with_capacity(ctx.runs);
    for _ in 0..ctx.runs {
        fs::write(settings, &baseline_toml)?;
        let base = home.time(args)?;
        set_keys(settings, keys)?;
        let off_ms = home.time(args)?;
        samples.push(base - off_ms);
    }
    Ok(Some(samples))
}

/// One run's stdout, failing on a nonzero exit — the same capture `startup::Home::stdout` does,
/// spelled here on the `pub(super)` command so `startup.rs` keeps no widened surface for this slice.
fn output(home: &Home, args: &[&str]) -> anyhow::Result<String> {
    let out = home
        .command(args)
        .output()
        .with_context(|| format!("run frank {}", args.join(" ")))?;
    anyhow::ensure!(
        out.status.success(),
        "frank {} exited with {}",
        args.join(" "),
        out.status
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Sets each key false in the scratch `settings.toml`, the same toml `Table` parse and rewrite
/// `startup::prepare` uses for its `DROPPED_KEYS`.
fn set_keys(settings: &std::path::Path, keys: &[(&[&str], &str)]) -> anyhow::Result<()> {
    let mut table: toml::Table = if settings.is_file() {
        fs::read_to_string(settings)?
            .parse()
            .context("parse the scratch settings.toml")?
    } else {
        toml::Table::new()
    };
    for (path, key) in keys {
        set_false(&mut table, path, key)?;
    }
    fs::write(settings, toml::to_string(&table)?)?;
    Ok(())
}

/// Sets `key = false` under `path`, creating each missing table on the way down.
fn set_false(table: &mut toml::Table, path: &[&str], key: &str) -> anyhow::Result<()> {
    if let Some((head, rest)) = path.split_first() {
        let child = table
            .entry(*head)
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .context("a perf key's table is not a table")?;
        return set_false(child, rest, key);
    }
    table.insert(key.to_owned(), toml::Value::Boolean(false));
    Ok(())
}
