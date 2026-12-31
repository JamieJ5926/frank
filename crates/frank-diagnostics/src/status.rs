//! `frank status`: the state of the work in one screen. Every section reuses a read an owner
//! already makes: the daemon's lane list, the landing record `tools/land-branch.sh` appends to,
//! `tools/drain.sh` for the GREEN branches not on master, and the session archive's asks.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use frank_fmt::Running;
use frank_panel_wire::LaneActivity;
use frank_rpc::client::{Negotiated, UnixClient};
use frank_rpc::commands::{self, entries::Op};
use frank_rpc::daemon::{DaemonPaths, paused};
use frank_rpc::project::project_root;
use frank_rpc::protocol::{DaemonStatus, DailySpend, LANE_PROJECT, LaneRow, ServerMsg};
use frank_rpc::running::of_rows;
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::update::UpdateSettings;
use frank_types::{LaneState, WorkflowVerdict, since_epoch};
use serde_json::{Value, json};

use crate::silent_faults;
use crate::status_asks;
use crate::status_fallbacks::build_fallbacks;
use crate::status_progress;
pub(crate) use crate::status_facts::{pool_units, print_counts, running};
use crate::status_facts::{
    Goal, at_lane_read_limit, facts_json, lane_read_limit, lanes_segment, machine_running,
    status_facts, summary_line,
};
use crate::table::{Align, Table};

/// Prints the sections as text, or with `json` prints them as one JSON object. Text mode prints
/// the headline first, at once, then each section as it finishes; json mode prints only the object.
/// The running counts are every project's; the lane sections keep the lanes of the current directory's project, unless `every` (`--all`) or the daemon predates
/// the `lane_project` capability (its rows name no project), which shows every project with a note.
/// `pretty` (or `FRANK_PRETTY=1`) aligns the running-lanes rows as a table; json ignores it.
pub async fn run<T: Table>(
    trust_override: Option<bool>,
    json: bool,
    every: bool,
    pretty: bool,
) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = &setup.global_only.settings;
    let gate = settings.get::<GateSettings>();
    let pretty = pretty_on(pretty) && !json;
    let landings_file = resolve(&gate.landings_file, Some(setup.agent_dir.as_path()))?;
    let cache = ready_cache(&landings_file, gate.status_hours)?;
    // `--all` runs no drain (docs/usage.md): no refresh is started and no READY section printed.
    let drain = setup
        .loaded
        .settings
        .get::<GateSettings>()
        .drain_script
        .clone();
    let max_age = Duration::from_secs(gate.status_ready_cache_secs);
    let scan = if every || drain.is_empty() {
        ReadyScanStart::Fresh
    } else {
        ready_scan(&drain, gate.status_hours, &cache, max_age)
    };
    let window = Duration::from_secs(gate.status_hours * 3600);
    let paths = DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &setup.agent_dir)?;

    let facts = status_facts(settings, &settings.get::<UpdateSettings>(), &setup.agent_dir);

    // The silent-fault probes (ssh to each machine) and the archive reads are the slow sections.
    // They run on their own threads beside the daemon reads below and are joined where they print.
    // Both start after `status_facts`, so their subprocesses never spawn beside its git calls.
    let faults = (!json).then(|| {
        let (settings, agent_dir) = (settings.clone(), setup.agent_dir.clone());
        std::thread::spawn(move || silent_faults::run(&settings, &agent_dir))
    });
    let search = settings.get::<SessionSearchSettings>();
    let archive = {
        let agent_dir = setup.agent_dir.clone();
        let (path, busy_timeout_ms) = (search.archive_path.clone(), search.archive_read_busy_timeout_ms);
        std::thread::spawn(move || {
            status_progress::archive_sections(&agent_dir, path.as_deref(), busy_timeout_ms, json)
        })
    };

    // The same wait `frank daemon status` and `frank doctor` give their probe (`daemon.startTimeoutMs`),
    // so a loaded daemon that answers late is still answering.
    let start_wait = Duration::from_millis(settings.get::<DaemonSettings>().start_timeout_ms);
    let status = frank_daemon_control::daemon_probe::probe_within(&paths, start_wait).await;
    // #249 (status-local): `frank status` is called every turn, so its lane read is bounded at
    // 5s whatever `rpc.callTimeoutSecs` reads, and a timeout at that bound is no answer. The
    // bound rides `lanes_with_hello`'s limit, which `within_call` runs under tokio's timeout.
    let lane_limit = lane_read_limit(frank_daemon_control::awake::call_limit());
    let read = match &status {
        Some(_) => Some(
            lanes_with_hello(&paths.socket(), Some(lane_limit))
                .await
                .map_err(|error| {
                    if error == frank_rpc::host::CALL_TIMED_OUT && at_lane_read_limit(lane_limit) {
                        "no answer within 5s".to_string()
                    } else {
                        error
                    }
                }),
        ),
        None => None,
    };
    let legacy =
        matches!(&read, Some(Ok((negotiated, _))) if !negotiated.capabilities.has(LANE_PROJECT));
    // A cwd that is gone (deleted under the shell) has no project: every project is shown.
    let scope = if legacy || every {
        None
    } else {
        std::env::current_dir().ok().map(|dir| project_root(&dir))
    };
    let note = legacy.then_some(
        "daemon predates protocol minor 24: showing every project (restart the daemon with this build to filter)",
    );
    let now = SystemTime::now();
    let merged = &setup.loaded.settings;
    let target = merged.get::<LanesSettings>().refill_target;
    let refill = merged.get::<LanesSettings>().refill;
    let daemon_refill = status.as_ref().and_then(|s| s.refill);
    // Counted before the project filter: the goal and the running counts are the same from whatever
    // folder, and the counts are the ones the panel and the chat show.
    let on_machine = match &read {
        Some(Ok((_, rows))) => machine_running(rows),
        _ => 0,
    };
    let count = match &read {
        Some(Ok((_, rows))) => Some(of_rows(rows)),
        _ => None,
    };
    // Top-level lanes are the depth-0 rows: leads and the units no lead started. No tier is that set, so
    // the summary line counts them separately.
    let top_level = match &read {
        Some(Ok((_, rows))) => Some(running(rows).iter().filter(|row| row.depth == 0).count()),
        _ => None,
    };
    let (headline, daemon_error) = match (&status, &read, &count) {
        (Some(s), Some(Ok((_, rows))), Some(count)) => (
            running_line(rows, count, now, s, paused(paths.dir()), target),
            None,
        ),
        (Some(s), Some(Err(error)), _) => (
            format!(
                "daemon pid {} ({}): lane list failed ({error})",
                s.pid, s.build
            ),
            Some(error.clone()),
        ),
        _ => {
            let text = not_answering(&paths);
            (text.clone(), Some(text))
        }
    };
    let lanes = read.map(|read| {
        read.map(|(_, rows)| status_progress::in_project(rows, scope.as_deref()))
    });
    if !json {
        if let Some(note) = note {
            println!("{note}");
        }
        println!("{headline}");
        let total = count.as_ref().map(Running::total);
        if let (Some(root), Some(total), Some(Ok(rows))) = (&scope, total, &lanes) {
            let shown = running(rows).len();
            if shown < total {
                let project = root.file_name().unwrap_or(root.as_os_str()).to_string_lossy();
                println!("showing {shown} of {total} lanes, in {project}; frank status --all lists every project");
            }
        }
        let goal = Goal { wanted: merged.get::<LanesSettings>().running_target, machine: on_machine };
        println!("{}", summary_line(&facts, &lanes_segment(total, top_level, target, goal, refill, daemon_refill)));
        std::io::stdout().flush()?;
    }
    let (frank_units, settled) = match (&lanes, &count) {
        (Some(Ok(rows)), Some(count)) => (
            unit_rows::<T>(rows, count, now, json, pretty),
            lanes_settled(rows, now, window, gate.status_hours, json),
        ),
        (failed, _) => {
            if !json {
                let reason = match failed {
                    Some(Err(error)) => format!("daemon unreachable ({error})"),
                    _ => "daemon not answering".to_string(),
                };
                print_counts(Err(&reason));
                println!("lanes settled: {reason}");
            }
            (Value::Null, Value::Null)
        }
    };
    let providers_off = &settings.disabled_providers;
    if !json {
        println!("{}", frank_daemon_control::awake::status_line(&paths).await);
        let listed = if providers_off.is_empty() {
            "none".to_string()
        } else {
            providers_off.join(",")
        };
        println!("providers off: {listed}");
    }
    if let Some(faults) = faults {
        println!("{}", silent_faults::status_line(&joined(faults)));
    }
    let spend = status.as_ref().and_then(|s| s.daily_spend.as_ref());
    if let Some(spend) = spend.filter(|_| !json) {
        println!("{}", spend_line(spend));
    }
    let landings = landings(&landings_file, window, gate.status_hours, json);
    if !json {
        build_fallbacks();
    }
    // Open asks and progress read the archive read-only; a missing or unreadable archive
    // is `unavailable` in its section, never a failed status.
    let (asks, progress) = joined(archive);
    if !json {
        match &asks {
            Ok(tracked) => status_asks::print_asks(tracked),
            Err(error) => status_asks::print_unavailable(error),
        }
        match &progress {
            Ok(requests) => status_progress::print_progress(requests),
            Err(error) => status_progress::print_unavailable(error),
        }
    }
    let improvements = top_improvements::<T>(settings, json);
    let ready = if every {
        Value::Null
    } else if drain.is_empty() {
        if !json {
            println!("ready branches: gate.drainScript is not set");
        }
        Value::Null
    } else {
        ready_branches(
            scan,
            &drain,
            &cache,
            Duration::from_secs(gate.status_ready_wait_secs),
            json,
            max_age,
        )
    };
    if json {
        let mut out = json!({
            "unitRows": frank_units,
            "lanesSettled": settled,
            "daemonError": daemon_error,
            "providersOff": providers_off,
            "dailySpend": spend,
            "accountUsage": status.as_ref().map_or_else(|| json!([]), |s| json!(s.account_usage)),
            "landings": landings,
            "readyBranches": ready,
            "openAsks": asks.as_ref().map_or_else(|_| json!([]), status_asks::asks_json),
            // A placeholder: `write_document` writes the progress section in this position.
            "progress": null,
            "topImprovements": improvements,
        });
        // Every project's running lanes: leads, units and workers sum to `lanesRunning`.
        out["leadsRunning"] = json!(count.as_ref().map(|count| count.leads));
        out["unitsRunning"] = json!(count.as_ref().map(|count| count.units));
        out["workersRunning"] = json!(count.as_ref().map(|count| count.workers));
        out["lanesRunning"] = json!(count.as_ref().map(Running::total));
        // The top-level writers of the listed project, as `pool units running` prints them.
        out["poolUnitsRunning"] = match &lanes {
            Some(Ok(rows)) => json!(pool_units(&running(rows))),
            _ => Value::Null,
        };
        out["refillTarget"] = json!(target);
        for (key, value) in facts_json(&facts, top_level, refill, daemon_refill) {
            out[key] = value;
        }
        if let Some(note) = note {
            out["note"] = json!(note);
        }
        if let Err(error) = &asks {
            out["openAsksError"] = json!(error);
        }
        let document = out.as_object().context("the --json document is an object")?;
        let mut printed = BufWriter::new(PrintedStdout);
        write_document(&mut printed, document, &progress)?;
        printed.write_all(b"\n")?;
        printed.flush()?;
    }
    Ok(())
}

/// Writes the `--json` object to `out`, each key of `document` in its order, as `serde_json` writes an
/// object. The `progress` placeholder is the progress section, streamed by
/// `status_progress::write_progress_json`, or the `{"error": ...}` an unreadable archive gives.
fn write_document(
    out: &mut impl Write,
    document: &serde_json::Map<String, Value>,
    progress: &std::result::Result<status_progress::ProgressSummary, String>,
) -> std::io::Result<()> {
    out.write_all(b"{")?;
    for (i, (key, value)) in document.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut *out, key)?;
        out.write_all(b":")?;
        if key == "progress" {
            match progress {
                Ok(summary) => status_progress::write_progress_json(&mut *out, summary)?,
                Err(error) => serde_json::to_writer(&mut *out, &json!({"error": error}))?,
            }
        } else {
            serde_json::to_writer(&mut *out, value)?;
        }
    }
    out.write_all(b"}")
}

/// The `--json` bytes go out through `print!`, the path `println!` takes. A closed pipe then panics
/// with the message `install_sigpipe_hook` turns into a quiet exit 141, as the one-string `println!`
/// did before the document was streamed.
struct PrintedStdout;

impl Write for PrintedStdout {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = std::str::from_utf8(buf).map_err(std::io::Error::other)?;
        print!("{text}");
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()
    }
}

/// A section thread's result; its panic is this thread's panic.
fn joined<R>(thread: std::thread::JoinHandle<R>) -> R {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The daemon's lane rows and the hello that says what they carry, on one connection.
pub(crate) async fn lanes_with_hello(
    socket: &Path,
    limit: Option<Duration>,
) -> Result<(Negotiated, Vec<LaneRow>), String> {
    frank_daemon_control::awake::within_call(limit, async {
        let mut client = UnixClient::connect(socket)
            .await
            .map_err(|error| error.to_string())?;
        let negotiated = client.hello().await.map_err(|error| error.to_string())?;
        match client
            .call(Op::Lanes(commands::lanes::Lanes { lane: None, running_or_under: None }))
            .await
            .map_err(|error| error.to_string())?
        {
            ServerMsg::Lanes { lanes, .. } => Ok((negotiated, lanes)),
            other => Err(format!("unexpected reply {other:?}")),
        }
    })
    .await
    .map_err(|error| error.to_string())
}

/// The first line of text mode: `count`, the running lanes of every project among `rows`, and the
/// daemon's pid and build.
pub(crate) fn running_line(
    rows: &[LaneRow],
    count: &Running,
    now: SystemTime,
    status: &DaemonStatus,
    paused: bool,
    target: u32,
) -> String {
    let running = running(rows);
    let stalled: Vec<String> = running
        .iter()
        .filter(|r| r.stalled)
        .map(|r| {
            let idle = since(clocks(r).1, now).map_or("-".to_owned(), ago);
            format!("{} last activity {idle} ago", r.lane)
        })
        .collect();
    let stalled_note = if stalled.is_empty() {
        String::new()
    } else {
        format!(" ({} stalled: {})", stalled.len(), stalled.join(", "))
    };
    let head = if paused {
        format!("paused (draining {} lanes)", count.total())
    } else {
        // The counts are lanes; `refillTarget` is `pool_running`'s cap on distinct top-level pool
        // units only (parentless roster rows naming a store unit, each distinct top-level
        // unit counted once), so the headline names it rather than comparing counts to it.
        let refill_target = if target > 0 { format!(", refill target {target}") } else { String::new() };
        // With no lane running the words are already `nothing running`.
        let running_word = if count.total() > 0 { " running" } else { "" };
        let waiting = if count.waiting > 0 { format!(" ({} waiting)", count.waiting) } else { String::new() };
        format!("{}{running_word}{waiting}{stalled_note}{refill_target}", count.words())
    };
    let newest = running.iter().filter_map(|r| since(clocks(r).1, now)).min();
    let daemon = format!("daemon pid {} ({})", status.pid, status.build);
    match newest {
        Some(age) => format!("{head}, newest activity {} ago, {daemon}", ago(age)),
        None => format!("{head}, {daemon}"),
    }
}

/// The spend today: the ceiling whose percent is higher, as `daily_verdict` picks the more severe
/// tier. A tie prints dollars; tokens print alone when only the token ceiling is set.
fn spend_line(spend: &DailySpend) -> String {
    let dollars = spend.cap_usd > 0.0;
    let tokens_bind = spend.token_cap > 0 && (!dollars || spend.token_percent > spend.usd_percent);
    if !spend.metrics_enabled {
        return if dollars {
            format!(
                "spend today: cannot be measured, metrics.enabled is false (ceiling ${:.2})",
                spend.cap_usd
            )
        } else {
            format!(
                "spend today: cannot be measured, metrics.enabled is false (ceiling {} tokens)",
                spend.token_cap
            )
        };
    }
    if tokens_bind {
        format!(
            "spend today: {} tokens of {} ({}%)",
            spend.spent_tokens, spend.token_cap, spend.token_percent
        )
    } else {
        format!(
            "spend today: ${:.2} of ${:.2} ({}%)",
            spend.spent_usd, spend.cap_usd, spend.usd_percent
        )
    }
}

/// Whether the pretty form prints: `--pretty`, or `FRANK_PRETTY=1` in the environment, which a bash
/// tool card that matches a `pretty.commands` row exports.
pub(crate) fn pretty_on(flag: bool) -> bool {
    flag || std::env::var("FRANK_PRETTY").is_ok_and(|value| value == "1")
}

/// The daemon does not answer: say whether this agent folder's daemon is still alive. It is the
/// same decision `frank doctor` makes (the lifetime lock and the activation record), so another
/// folder's daemon never counts.
pub(crate) fn not_answering(paths: &DaemonPaths) -> String {
    match frank_daemon_control::daemon_spawn::holder(paths) {
        Some(holder) => format!(
            "daemon not answering; a frank-daemon process is alive (pid {})",
            holder.pid
        ),
        None => "daemon not answering; no frank-daemon process in this agent folder (gone)".to_string(),
    }
}

/// A settings path: `~` expands, and a relative path joins onto `base` when one is given.
pub fn resolve(text: &str, base: Option<&Path>) -> Result<PathBuf> {
    let path = frank_fs::path_utils::expand_path(text)?;
    Ok(match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    })
}

pub(crate) fn ago(span: Duration) -> String {
    let secs = span.as_secs();
    match secs {
        0..=119 => format!("{secs}s"),
        120..=7199 => format!("{}m", secs / 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

pub(crate) fn since(time: Option<SystemTime>, now: SystemTime) -> Option<Duration> {
    now.duration_since(time?).ok()
}

/// The transcript's creation and last write: the daemon's lane row carries no clock.
pub(crate) fn clocks(row: &LaneRow) -> (Option<SystemTime>, Option<SystemTime>) {
    let meta = row
        .transcript
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok());
    (
        meta.as_ref().and_then(|m| m.created().ok()),
        meta.as_ref().and_then(|m| m.modified().ok()),
    )
}

/// A running lane's stage: the word `LaneActivity::word` gives its activity and wait reason, the one the
/// panel shows, or `running` when the daemon sends no activity.
pub(crate) fn stage(row: &LaneRow) -> &str {
    row.activity.as_ref().map_or("running", |activity| LaneActivity::word(activity, row.wait_reason.as_deref()))
}

/// A running lane's label, then what its stage leaves out: the activity's detail, and the wait reason where
/// that detail does not hold it, so a build whose host stopped answering says so. The detail of a lane that reads
/// `waiting` is its reason.
pub(crate) fn label(row: &LaneRow, now: SystemTime) -> String {
    let now_ms = since_epoch(now).map_or(0, |span| span.as_millis() as u64);
    let reason = row.wait_reason.as_deref();
    let detail = row.activity.as_ref().and_then(|activity| activity.detail(reason, now_ms));
    let unsaid = reason.filter(|reason| {
        stage(row) != "waiting" && !detail.as_deref().is_some_and(|detail| detail.contains(reason))
    });
    let label = row.label.as_deref();
    let parts: Vec<&str> = [label, detail.as_deref(), unsaid].into_iter().flatten().collect();
    if parts.is_empty() { "-".to_owned() } else { parts.join(" · ") }
}

/// The running lanes among `rows`: text prints them under `count`, every project's running counts, and
/// json returns them as the `LaneRow` array. `pretty` prints the same fields as aligned columns.
fn unit_rows<T: Table>(rows: &[LaneRow], count: &Running, now: SystemTime, json: bool, pretty: bool) -> Value {
    let running = running(rows);
    if json {
        return json!(running);
    }
    print_counts(Ok((count, pool_units(&running))));
    let mut shown = vec![false; running.len()];
    let mut cells = Vec::new();
    for (i, row) in running.iter().enumerate() {
        if row.depth == 0 {
            print_tree(&running, i, now, &mut shown, 0, &mut cells);
        }
    }
    for (i, row) in running.iter().enumerate() {
        print_tree(&running, i, now, &mut shown, row.depth as usize, &mut cells);
    }
    if pretty {
        let rows_out: Vec<Vec<String>> = cells
            .into_iter()
            .map(|c| {
                vec![
                    c[0].clone(),
                    c[1].clone(),
                    c[2].clone(),
                    c[3].clone(),
                    format!("runtime {}", c[4]),
                    format!("last activity {} ago", c[5]),
                    c[6].clone(),
                ]
            })
            .collect();
        let aligns = [Align::Left; 7];
        for line in T::lines(&rows_out, &aligns) {
            println!("  {line}");
        }
    } else {
        for c in cells {
            println!(
                "  {:<12} {:<16} {:<23} {:<28} runtime {:<7} last activity {} ago  {}",
                c[0], c[1], c[2], c[3], c[4], c[5], c[6],
            );
        }
    }
    Value::Null
}

/// Collects a running row as its cells (lane, seat, stage, model, runtime, last activity, label and detail), then
/// the running rows whose `parent` is its lane, each indented two spaces deeper.
fn print_tree(
    running: &[&LaneRow],
    i: usize,
    now: SystemTime,
    shown: &mut [bool],
    indent: usize,
    cells: &mut Vec<Vec<String>>,
) {
    if shown[i] {
        return;
    }
    shown[i] = true;
    let row = running[i];
    let (born, last) = clocks(row);
    cells.push(vec![
        format!("{}{}", "  ".repeat(indent), row.lane),
        row.seat.to_string(),
        stage(row).to_owned(),
        row.model.as_deref().unwrap_or("-").to_owned(),
        since(born, now).map_or("-".into(), ago),
        since(last, now).map_or("-".into(), ago),
        label(row, now),
    ]);
    for (j, child) in running.iter().enumerate() {
        if child.parent.as_deref() == Some(row.lane.as_str()) {
            print_tree(running, j, now, shown, indent + 1, cells);
        }
    }
}

fn lanes_settled(
    rows: &[LaneRow],
    now: SystemTime,
    window: Duration,
    hours: u64,
    json: bool,
) -> Value {
    let settled: Vec<(&LaneRow, Duration)> = rows
        .iter()
        .filter(|r| r.state != LaneState::Running && r.depth == 0)
        .filter_map(|r| since(clocks(r).1, now).map(|age| (r, age)))
        .filter(|(_, age)| *age <= window)
        .collect();
    if json {
        return Value::Array(
            settled
                .iter()
                .map(|(row, age)| {
                    json!({
                        "lane": row.lane,
                        "seat": row.seat,
                        "state": row.state.as_str(),
                        "workflow": row.workflow.as_ref().map(workflow_word),
                        "agoSeconds": age.as_secs(),
                        "label": row.label,
                    })
                })
                .collect(),
        );
    }
    println!(
        "top-level lanes settled in the last {hours}h: {}",
        settled.len()
    );
    for (row, age) in settled {
        let workflow = row.workflow.as_ref().map_or("-".to_string(), workflow_word);
        println!(
            "  {:<12} {:<16} {:<10} workflow {:<24} {} ago  {}",
            row.lane,
            row.seat,
            row.state.as_str(),
            workflow,
            ago(age),
            row.label.as_deref().unwrap_or("-"),
        );
    }
    Value::Null
}

fn workflow_word(verdict: &WorkflowVerdict) -> String {
    match verdict {
        WorkflowVerdict::Gaps { gaps, claims } => format!("gaps {gaps}/{claims}"),
        WorkflowVerdict::Pass => "pass".into(),
        WorkflowVerdict::Unread => "unread".into(),
        WorkflowVerdict::NoPlaybook => "no-playbook".into(),
        WorkflowVerdict::Unchecked { .. } => "unchecked".into(),
    }
}

/// The landings inside the window: each row is its tab-separated fields.
fn landings(file: &Path, window: Duration, hours: u64, json: bool) -> Value {
    let build = frank_rpc::daemon::build_id();
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let cutoff =
        chrono::Local::now().naive_local() - chrono::Duration::from_std(window).unwrap_or_default();
    let rows: Vec<Vec<&str>> = text
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .filter(|f| {
            f.len() >= 4
                && chrono::NaiveDateTime::parse_from_str(f[0], "%Y-%m-%dT%H:%M:%S")
                    .is_ok_and(|t| t >= cutoff)
        })
        .collect();
    if json {
        return json!({
            "installedBuild": { "version": build.version, "sha": build.sha },
            "rows": rows,
        });
    }
    println!(
        "landings in the last {hours}h: {} (installed build {} {})",
        rows.len(),
        build.version,
        build.sha
    );
    for f in rows {
        println!("  {}  {:<40} {}  {}", f[0], f[1], f[2], f[3]);
    }
    Value::Null
}

/// The scan's start instant and the channel its finish instant and script output arrive on.
type ReadyScan = (
    Instant,
    mpsc::Receiver<(Instant, std::io::Result<std::process::Output>)>,
);

/// What `ready_scan` leaves for `ready_branches`: fresh, a started scan, or a locked expired cache.
enum ReadyScanStart {
    Fresh,
    Scanning(ReadyScan),
    Locked(PathBuf, u64),
}

/// The ready-branch cache beside the landing record: `ready-branches-<hours>h.txt` in its
/// directory. The window is in the name so a changed `gate.statusHours` never reads a stale list.
fn ready_cache(landings_file: &Path, hours: u64) -> Result<PathBuf> {
    let dir = landings_file.parent().with_context(|| {
        format!(
            "gate.landingsFile {} has no directory",
            landings_file.display()
        )
    })?;
    Ok(dir.join(format!("ready-branches-{hours}h.txt")))
}

/// How long ago the file was last written, from its metadata; None when that is unreadable.
fn modified_age(metadata: std::io::Result<std::fs::Metadata>) -> Option<Duration> {
    metadata.ok()?.modified().ok()?.elapsed().ok()
}

/// Whether the cache, or the scan's failure record beside it, was written within `max_age`.
fn cache_fresh(cache: &Path, max_age: Duration) -> bool {
    modified_age(std::fs::metadata(cache)).is_some_and(|age| age < max_age)
        || modified_age(std::fs::metadata(cache.with_extension("failed")))
            .is_some_and(|age| age < max_age)
}

/// The descriptor the scan's shell inherits the scan lock on, so the lock lasts as long as the scan.
const LOCK_FD: i32 = 9;

/// The shell command of a scan, run with `sh tmp cache err dir drain` under the scan lock. On success it
/// writes stdout to `cache` and clears the failure record; on failure it sends stderr to this shell and
/// copies it to `ready-branches-<hours>h.failed` beside the cache. Every helper runs with `9>&-`, so only
/// this shell holds `LOCK_FD`.
const SCAN_COMMAND: &str = r#"mkdir -p "$4" 9>&- && rm -f "$4"/ready-branches-"$DRAIN_HOURS"h.*.tmp "$4"/ready-branches-"$DRAIN_HOURS"h.*.err 9>&- && "$5" 9>&- > "$1" 2> "$3" && mv "$1" "$2" 9>&- && rm -f "$4"/ready-branches-"$DRAIN_HOURS"h.failed 9>&-; s=$?; if [ $s -ne 0 ]; then cat "$3" 9>&- >&2; cat "$3" 9>&- > "$4"/ready-branches-"$DRAIN_HOURS"h.failed; fi; rm -f "$1" "$3" 9>&-; exit $s"#;

/// Takes the scan lock without waiting: an exclusive flock on `lock`, created when missing. None when
/// another scan holds it. The OS drops the flock when its last descriptor closes, so a crashed scan
/// never leaves the lock held. The open and the flock stay synchronous on the caller's thread: they
/// are local syscalls on the agent directory that return at once in practice, and a helper thread
/// would die with the process anyway.
fn try_scan_lock(lock: &Path) -> std::io::Result<Option<File>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(lock)?;
    // SAFETY: the descriptor is open for the life of `file`, and flock takes no pointer.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(error)
}

/// A scan that failed before its shell ran: its result is ready at once, so `ready_branches`
/// reports it like any failed run.
fn finished_scan(result: std::io::Result<std::process::Output>) -> ReadyScan {
    let (tx, rx) = mpsc::channel();
    let now = Instant::now();
    let _ = tx.send((now, result));
    (now, rx)
}

/// Starts a refresh when the cache and its failure record are both older than `max_age` and no scan lock
/// is held: an exclusive flock on `ready-scan-<hours>h.lock`, held by the scan's shell on `LOCK_FD`.
fn ready_scan(drain: &str, hours: u64, cache: &Path, max_age: Duration) -> ReadyScanStart {
    if cache_fresh(cache, max_age) {
        return ReadyScanStart::Fresh;
    }
    let dir = cache.parent().unwrap_or(Path::new(".")).to_path_buf();
    let lock = dir.join(format!("ready-scan-{hours}h.lock"));
    match std::fs::create_dir_all(&dir).and_then(|()| try_scan_lock(&lock)) {
        Ok(None) => ReadyScanStart::Locked(lock, hours),
        Ok(Some(held)) => start_scan(drain, hours, cache, max_age, held),
        Err(error) => ReadyScanStart::Scanning(finished_scan(Err(error))),
    }
}

/// Starts the scan while `held` is the lock, unless the cache or failure record turned fresh meanwhile.
fn start_scan(
    drain: &str,
    hours: u64,
    cache: &Path,
    max_age: Duration,
    held: File,
) -> ReadyScanStart {
    if cache_fresh(cache, max_age) {
        return ReadyScanStart::Fresh;
    }
    ReadyScanStart::Scanning(spawn_scan(drain, hours, cache, held))
}

/// Runs the drain shell for `cache` under the scan lock `held`, which the shell keeps as `LOCK_FD`.
/// The tmp and err names share one stem built from the cache name and this call's pid and nanos. The
/// scan finishes on its own thread, which closes `held` once the shell has exited; the child is not
/// killed when `frank status` returns.
fn spawn_scan(drain: &str, hours: u64, cache: &Path, held: File) -> ReadyScan {
    let dir = cache.parent().unwrap_or(Path::new(".")).to_path_buf();
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.subsec_nanos());
    let mut stem = cache.with_extension("").into_os_string();
    stem.push(format!(".{}.{nanos}", std::process::id()));
    let mut tmp = stem.clone();
    tmp.push(".tmp");
    let mut err = stem;
    err.push(".err");
    let started = Instant::now();
    let mut command = Command::new("sh");
    command
        .args(["-c", SCAN_COMMAND, "sh"])
        .arg(&tmp)
        .arg(cache)
        .arg(&err)
        .arg(&dir)
        .arg(drain)
        .env("DRAIN_HOURS", hours.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let lock_fd = held.as_raw_fd();
    // SAFETY: the closure runs in the forked child before exec and calls only dup2 and fcntl, which
    // are async-signal-safe. It makes the lock's descriptor LOCK_FD and clears close-on-exec on it.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(lock_fd, LOCK_FD) < 0 || libc::fcntl(LOCK_FD, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return finished_scan(Err(error)),
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let out = child.wait_with_output();
        let _ = tx.send((Instant::now(), out));
        // The lock's own descriptor closes here, after the scan has finished.
        drop(held);
    });
    (started, rx)
}

/// `tools/drain.sh` owns "unmerged fix branch touched recently with GREEN at head". Returns the GREEN
/// lines of the cache, refreshing first when `scan` started one or a lock was free, or null while
/// scanning, on failure, or when a failure record younger than `max_age` says `scan failed`.
fn ready_branches(
    scan: ReadyScanStart,
    drain: &str,
    cache: &Path,
    wait: Duration,
    json: bool,
    max_age: Duration,
) -> Value {
    let scan = match scan {
        ReadyScanStart::Locked(lock, hours) if !cache_fresh(cache, max_age) => {
            match try_scan_lock(&lock) {
                Ok(Some(held)) => start_scan(drain, hours, cache, max_age, held),
                Ok(None) => ReadyScanStart::Locked(lock, hours),
                Err(error) => ReadyScanStart::Scanning(finished_scan(Err(error))),
            }
        }
        scan => scan,
    };
    // A fresh failure record is the result: print its first stderr line and ignore the cache.
    if let Ok(mut file) = File::open(cache.with_extension("failed"))
        && modified_age(file.metadata()).is_some_and(|age| age < max_age)
    {
        let mut bytes = Vec::new();
        let _ = file.read_to_end(&mut bytes);
        if !json {
            let text = String::from_utf8_lossy(&bytes);
            println!("ready branches: scan failed: {}", text.lines().next().unwrap_or("").trim());
        }
        return Value::Null;
    }
    let refreshed = match scan {
        ReadyScanStart::Fresh | ReadyScanStart::Locked(..) => None,
        ReadyScanStart::Scanning((started, rx)) => match rx.recv_timeout(wait.saturating_sub(started.elapsed())) {
            Ok((finished, Ok(out))) if out.status.success() => {
                Some(finished.duration_since(started))
            }
            Ok((_, Ok(out))) => {
                return unavailable(
                    json,
                    anyhow::anyhow!(
                        "gate.drainScript exited with {}: {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                );
            }
            Ok((_, Err(error))) => {
                return unavailable(
                    json,
                    anyhow::Error::from(error).context("run gate.drainScript"),
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !json {
                    println!("ready branches: scanning");
                }
                return Value::Null;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return unavailable(json, anyhow::anyhow!("scan thread ended"));
            }
        },
    };
    // Age and bytes come from one open handle, so both describe the same file even when a scan renames
    // a new cache over the path meanwhile.
    let read = File::open(cache).and_then(|mut file| {
        let age = modified_age(file.metadata());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok((age, bytes))
    });
    let (age, bytes) = match read {
        Ok(read) => read,
        Err(error) => {
            return unavailable(
                json,
                anyhow::Error::from(error).context(format!("read {}", cache.display())),
            );
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let ready: Vec<&str> = text.lines().filter(|l| l.starts_with("GREEN ")).collect();
    if json {
        return json!(ready);
    }
    let source = match refreshed {
        Some(elapsed) => format!("drain scan {:.1}s", elapsed.as_secs_f64()),
        None => format!("cached {}s", age.map_or(0, |age| age.as_secs())),
    };
    println!("READY branches not on master: {} ({source})", ready.len());
    for line in ready {
        println!("  {line}");
    }
    Value::Null
}

/// The text form of a failed ready-branch read; json reads it as null.
fn unavailable(json: bool, error: anyhow::Error) -> Value {
    if !json {
        println!("READY branches not on master: unavailable ({error:#})");
    }
    Value::Null
}

/// The retro ledger (`lanes.retroLedger`) aggregated by the improvement its rules picked: the top
/// 5 by the total seconds they would have saved across the settled lanes in it.
/// Json is an array of `{improvement, lanes, savedSeconds, trigger}`, or null when the ledger path
/// or file is unreadable.
fn top_improvements<T: Table>(settings: &frank_settings::Settings, json: bool) -> Value {
    let file = match resolve(&frank_settings::gate::derived_value(settings, "lanes.retroLedger"), None) {
        Ok(file) => file,
        Err(error) => {
            if !json {
                println!("top improvements: none (ledger path unreadable: {error:#})");
            }
            return Value::Null;
        }
    };
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        // A ledger that does not exist yet (a fresh install) has no rows.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => {
            if !json {
                println!(
                    "top improvements: none (ledger {} unreadable)",
                    file.display()
                );
            }
            return Value::Null;
        }
    };
    // Columns: 0 lane, 1 label, 2 seat, 3 minutes, ..., 15 improvement, 16 trigger, 17 save_s.
    // Rows borrow from `text`; the trigger is cut to 60 chars only for the rows shown.
    let mut totals: BTreeMap<&str, (f64, usize, &str)> = BTreeMap::new();
    let mut fields: Vec<&str> = Vec::with_capacity(18);
    for row in text.lines().skip(1) {
        fields.clear();
        fields.extend(row.split('\t'));
        if fields.len() < 18 || fields[15].is_empty() {
            continue;
        }
        let Ok(save) = fields[17].parse::<f64>() else { continue };
        // Starts at 0.0 so the first add is `0.0 + save`, as before: -0 becomes +0.
        let entry = totals.entry(fields[15]).or_insert((0.0, 0, fields[16]));
        entry.0 += save;
        entry.1 += usize::from(!fields[0].is_empty());
        entry.2 = fields[16];
    }
    if totals.is_empty() {
        if !json {
            println!("top improvements: none");
        }
        return Value::Array(Vec::new());
    }
    let mut ranked: Vec<(&str, (f64, usize, &str))> = totals.into_iter().collect();
    ranked.sort_by(|(_, a), (_, b)| b.0.total_cmp(&a.0));
    ranked.truncate(5);
    let ranked: Vec<(f64, &str, usize, String)> = ranked
        .into_iter()
        .map(|(name, (save, lanes, trigger))| {
            (save, name, lanes, trigger.chars().take(60).collect())
        })
        .collect();
    if json {
        return Value::Array(
            ranked
                .iter()
                .map(|(save, name, lanes, trigger)| {
                    json!({
                        "improvement": name,
                        "lanes": lanes,
                        "savedSeconds": save,
                        "trigger": trigger,
                    })
                })
                .collect(),
        );
    }
    println!("top improvements (from {}):", file.display());
    let table: Vec<Vec<String>> = ranked
        .into_iter()
        .map(|(save, name, lanes, trigger)| {
            vec![name.to_owned(), lanes.to_string(), format!("{save:.1}s"), trigger]
        })
        .collect();
    let aligns = [Align::Left, Align::Right, Align::Right, Align::Left];
    for line in T::lines(&table, &aligns) {
        println!("  {line}");
    }
    Value::Null
}

