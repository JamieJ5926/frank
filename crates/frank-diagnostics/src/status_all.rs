//! `frank status --all`: the whole queue as text, one screen. It reads the daemon's status and lane
//! list, the build-slot directory, the program store, the root hub, the landing record and
//! the local master ref. It never runs `tools/drain.sh` and never fetches.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

use anyhow::Result;
use chrono::{Local, TimeZone};
use frank_tools_lanes::msg::Envelope;
use frank_runtime::runtime::policy;
use frank_runtime::runtime::setup::Setup;
use frank_settings::Settings;
use frank_settings::capacity::CapacitySettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::msg::MsgSettings;
use frank_settings::pretty::PrettySettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::program::ProgramSettings;
use frank_settings::update::UpdateSettings;
use frank_fmt::{Running, spark};
use frank_fs::path_utils::resolve_under;
use frank_loadbalance::slots;
use frank_orch::pool::{self, Unit};
use frank_proc::process_groups::{phys_footprint, process_alive};
use frank_proc::process_table::ProcEntry;
use frank_rpc::client::UnixClient;
use frank_rpc::commands::inbox::InboxCall;
use frank_rpc::daemon::{DaemonPaths, build_id, paused};
use frank_rpc::protocol::{DaemonStatus, LaneRow};
use frank_rpc::running::of_rows;

use crate::capacity_tsv::rss_samples;
use crate::doctor::{rss_sparkline, slope_mib_per_hour, window_start};
use crate::status::{self, resolve};
use crate::table::{Align, Table};
use super::status_all_tail::{disk_section, landings_section, swap_section};

pub(super) const MIB: f64 = 1024.0 * 1024.0;

/// The `capacity.tsv` columns of the parts, in the order the section prints them.
const PARTS: [(&str, &str); 4] = [
    ("daemon", "footprint_mb"),
    ("lanes", "lanes_rss_mb"),
    ("chat", "chat_rss_mb"),
    ("panel", "panel_rss_mb"),
];

/// Prints every section as text, in the order the brief names them. `pretty` (or `FRANK_PRETTY=1`)
/// prints the Frank units as a table and adds the lanes sparkline.
pub async fn run<T: Table>(trust_override: Option<bool>, pretty: bool) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = &setup.global_only.settings;
    let gate = settings.get::<GateSettings>();
    let update = settings.get::<UpdateSettings>();
    let pretty = status::pretty_on(pretty).then(|| settings.get::<PrettySettings>());
    let paths = DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &setup.agent_dir)?;
    let socket = paths.socket();
    let now = SystemTime::now();

    let status = frank_daemon_control::daemon_spawn::probe(&socket).await;
    let lanes = match &status {
        Some(_) => Some(lane_rows(&socket).await),
        None => None,
    };
    let rows = match &lanes {
        Some(Ok(rows)) => Some(rows.as_slice()),
        _ => None,
    };
    let counted = rows.map(|rows| (rows, of_rows(rows)));
    let slot_dir =
        match frank_settings::gate::derived(settings, &setup.agent_dir, "gate.slotDir")? {
            Some(dir) => dir,
            None => resolve(
                &frank_settings::gate::derived_value(settings, "gate.slotDir"),
                None,
            )?,
        };
    let waiters = known(slots::live_tickets(&slot_dir, &process_alive)).map(|tickets| {
        tickets.into_iter().map(|ticket| ticket.holder).collect::<Vec<_>>()
    });

    let headline = match (&status, &lanes, &counted) {
        (Some(s), _, Some((rows, count))) => status::running_line(
            rows,
            count,
            now,
            s,
            paused(paths.dir()),
            setup.loaded.settings.get::<LanesSettings>().refill_target,
        ),
        (Some(s), Some(Err(error)), _) => format!(
            "daemon pid {} ({}): lane list failed ({error})",
            s.pid, s.build
        ),
        _ => status::not_answering(&paths),
    };
    println!("{headline}");
    println!("{}", install_line(update, &setup.agent_dir));
    rss_section(status.as_ref(), rows, &setup.agent_dir, settings);
    let note = match &lanes {
        Some(Err(_)) => "lane list failed",
        _ => "daemon not answering",
    };
    frank_section::<T>(counted.as_ref(), note, now, pretty);
    if let Some(pretty) = pretty {
        let samples = lanes_samples(
            &setup.agent_dir.join("data").join("capacity.tsv"),
            &pretty.lanes_column,
            pretty.spark_samples,
        );
        match samples {
            Some(line) if !line.is_empty() => println!("lanes {line}"),
            _ => println!("lanes (no samples)"),
        }
    }
    let busy = known(slots::live_slots(&slot_dir, &process_alive))
        .map_or_else(|| "-".to_owned(), |used| used.len().to_string());
    println!("build slots: {busy} busy");
    println!("{}", waiters_line(waiters.as_deref()));
    pending_section(settings.get::<ProgramSettings>().store.as_deref());
    mail_section(
        settings,
        &setup.agent_dir,
        &update.repo,
        &settings.get::<MsgSettings>().root_name,
    );
    inbox_section(&socket, status.is_some()).await;
    landings_section(&resolve(
        &gate.landings_file,
        Some(setup.agent_dir.as_path()),
    )?);
    disk_section(&setup.agent_dir);
    swap_section();
    Ok(())
}

/// The lane list, read over its own connection within `rpc.callTimeoutSecs`.
async fn lane_rows(socket: &Path) -> Result<Vec<LaneRow>, String> {
    let read = async { UnixClient::connect(socket).await?.lanes().await };
    frank_daemon_control::awake::within_call(frank_daemon_control::awake::call_limit(), read)
        .await
        .map_err(|error| error.to_string())
}

/// A build sha without the `-dirty` suffix a dirty tree adds: the landing rows hold clean shas.
pub(super) fn clean_sha(sha: &str) -> &str {
    sha.split('-').next().unwrap_or(sha)
}

/// The installed build against the local `<update.remote>/<update.branch>` ref. Nothing is
/// fetched, so the master word is only as new as the last fetch.
fn install_line(update: &UpdateSettings, agent_dir: &Path) -> String {
    let build = build_id();
    let head = format!(
        "installed build: frank {} ({}); {}/{}",
        build.version, build.sha, update.remote, update.branch
    );
    if update.repo.is_empty() {
        return format!("{head} unknown (update.repo is empty)");
    }
    // The same resolver `frank update` uses for the same setting (update.rs), so both name one checkout.
    let repo = match resolve_under(agent_dir, update.repo.trim(), "", "update.repo") {
        Ok(repo) => repo,
        Err(error) => return format!("{head} unknown ({error:#})"),
    };
    let master = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "rev-parse",
            "--short=8",
            &format!("{}/{}", update.remote, update.branch),
        ])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    match master {
        Some(sha) => {
            // The ref is 8 characters; the build sha may be longer (`rev-parse --short` picks its width).
            let clean = clean_sha(build.sha);
            let verdict = if clean == "unknown" {
                "unknown (the build has no git sha)"
            } else if clean.starts_with(sha.as_str()) || sha.starts_with(clean) {
                "up to date"
            } else {
                "differs"
            };
            format!("{head} {sha} (local ref, not fetched): {verdict}")
        }
        None => format!("{head} unknown (local ref, not fetched)"),
    }
}

/// The per-part RSS section, one row per part: its live memory and CPU, then its trend over
/// `capacity.rssTrendHours` from `capacity.tsv`. The daemon's memory is its footprint, the figure it
/// is judged by; ps RSS counts freed pages the allocator keeps. Lanes come from the lane rows,
/// not the process table. Chat clients are not children of the daemon, while lanes run in the daemon
/// and are counted under lanes.
fn rss_section(
    status: Option<&DaemonStatus>,
    rows: Option<&[LaneRow]>,
    agent_dir: &Path,
    settings: &Settings,
) {
    let hours = settings.get::<CapacitySettings>().rss_trend_hours;
    let bins = settings.get::<PrettySettings>().spark_samples;
    let since = window_start(Local::now().naive_local(), hours);
    let tsv =
        std::fs::read_to_string(agent_dir.join("data").join("capacity.tsv")).unwrap_or_default();
    let lanes = rows.map(status::running).unwrap_or_default();
    let table = frank_proc::process_table::process_table();
    let daemon = status.map(|s| s.pid as i32);
    let me = std::process::id() as i32;
    // Parts in `PARTS` order: daemon, lanes, chat, panel.
    let now: [Result<(f64, f32), &str>; 4] = if table.is_empty() {
        [Err("unavailable"); 4]
    } else {
        let daemon_now = match daemon.and_then(|pid| table.iter().find(|e| e.pid == pid)) {
            Some(e) => match status.and_then(|s| phys_footprint(s.pid)) {
                Some(bytes) => Ok((bytes as f64 / MIB, e.cpu_percent)),
                None => Err("footprint unknown"),
            },
            None => Err("not running"),
        };
        let lane_mib: u64 = lanes.iter().filter_map(|r| r.rss).sum();
        // An empty fold is 0.0; `sum` starts at -0.0 and would print `-0.0% cpu` with no lanes.
        let lane_cpu: f32 = lanes
            .iter()
            .filter_map(|r| r.cpu)
            .fold(0.0, |acc, cpu| acc + cpu);
        let (mut chat, mut panel) = (Vec::new(), Vec::new());
        for e in &table {
            // Read at most once per process, and only when `comm` does not settle a match.
            let arg0 = OnceCell::new();
            let named = |name: &str| {
                e.comm == name
                    || arg0
                        .get_or_init(|| frank_proc::process_table::arg0(e.pid))
                        .as_deref()
                        == Some(name)
            };
            if e.pid != me && Some(e.pid) != daemon && Some(e.ppid) != daemon && named("frank") {
                chat.push(e);
            }
            if named("frank-panel") {
                panel.push(e);
            }
        }
        [
            daemon_now,
            Ok((lane_mib as f64, lane_cpu)),
            Ok(totals(chat.into_iter())),
            Ok(totals(panel.into_iter())),
        ]
    };
    println!("rss  per part, trend over {hours} h");
    for (index, &(part, column)) in PARTS.iter().enumerate() {
        let label = if part == "lanes" {
            format!("lanes {}", lanes.len())
        } else {
            part.to_owned()
        };
        let now_cell = match now[index] {
            Ok((mib, cpu)) => format!("{mib:>8.1} MiB {cpu:>6.1}% cpu"),
            Err(word) => word.to_owned(),
        };
        let mut samples = rss_samples(&tsv, column, since);
        // capacity-sample.sh leaves footprint_mb empty for a tick taken while no daemon ran; a 0 is no
        // daemon either, so the daemon's trend keeps live ticks only. The other parts keep zeros, since 0
        // is a real value for them.
        if part == "daemon" {
            samples.retain(|(_, mib)| *mib > 0.0);
        }
        let trend = if samples.is_empty() {
            "trend no samples".to_owned()
        } else {
            format!(
                "trend {:+.1} MiB/h over {} samples {}",
                slope_mib_per_hour(&samples),
                samples.len(),
                rss_sparkline(&samples, bins),
            )
        };
        println!("  {label:<9} {now_cell}  {trend}");
    }
}

/// The summed resident memory in MiB and CPU percent of `entries`.
fn totals<'a>(entries: impl Iterator<Item = &'a ProcEntry>) -> (f64, f32) {
    let (kib, cpu) = entries.fold((0u64, 0f32), |(kib, cpu), e| {
        (kib + e.rss_kib, cpu + e.cpu_percent)
    });
    (kib as f64 / 1024.0, cpu)
}

/// The running lanes under their counts, depth 0 first, each worker indented by its depth. A lane's stage is its
/// activity word (`status::stage`), and what it waits for follows its label (`status::label`). A build-slot wait
/// shows as its activity; a gate ticket names its branch, not a lane, so it cannot be tied to a Frank unit:
/// `build-slot waiters` lists it instead. With `pretty`, the rows are a table of seat, stage and label, and
/// the stage word takes its `stateColours` code on a terminal.
fn frank_section<T: Table>(
    counted: Option<&(&[LaneRow], Running)>,
    note: &str,
    now: SystemTime,
    pretty: Option<&PrettySettings>,
) {
    let Some((rows, count)) = counted else {
        status::print_counts(Err(note));
        return;
    };
    let mut running = status::running(rows);
    running.sort_by_key(|row| row.depth);
    status::print_counts(Ok((count, status::pool_units(&running))));
    if let Some(pretty) = pretty {
        let colour = std::io::stdout().is_terminal();
        let rows_out: Vec<Vec<String>> = running
            .iter()
            .map(|row| {
                let stage = status::stage(row);
                vec![
                    format!("{}{}", "  ".repeat(row.depth as usize), row.seat),
                    spark::paint(stage, pretty.state_sgr(stage).unwrap_or(""), colour),
                    status::label(row, now),
                ]
            })
            .collect();
        for line in T::lines(&rows_out, &[Align::Left, Align::Left, Align::Left]) {
            println!("  {line}");
        }
        let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
        for row in &running {
            *counts.entry(status::stage(row)).or_default() += 1;
        }
        let values: Vec<u64> = counts.values().copied().collect();
        let bar = spark::share_bar(&values, pretty.bar_width);
        if !bar.is_empty() {
            println!("  stages {bar}");
        }
        return;
    }
    for row in running {
        let (born, last) = status::clocks(row);
        println!(
            "{}{:<12} {:<16} {:<23} {:<28} runtime {:<7} last activity {} ago  {}",
            "  ".repeat(row.depth as usize),
            row.lane,
            row.seat,
            status::stage(row),
            row.model.as_deref().unwrap_or("-"),
            status::since(born, now).map_or("-".to_owned(), status::ago),
            status::since(last, now).map_or("-".to_owned(), status::ago),
            status::label(row, now),
        );
    }
}

/// The numeric values of `column` in the capacity sampler's TSV at `file`, last `samples` of them,
/// as a sparkline. The header names the columns; a value that is not a whole number is skipped.
/// `None` when the file or the column is missing.
fn lanes_samples(file: &Path, column: &str, samples: usize) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let index = lines.next()?.split('\t').position(|name| name == column)?;
    let values: Vec<u64> = lines
        .filter_map(|line| line.split('\t').nth(index)?.trim().parse().ok())
        .collect();
    let start = values.len().saturating_sub(samples);
    Some(spark::sparkline(&values[start..]))
}

/// A slot-directory read: a directory no build has made yet holds nothing; any other failure is
/// unknown.
fn known<T>(read: io::Result<Vec<T>>) -> Option<Vec<T>> {
    match read {
        Ok(rows) => Some(rows),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    }
}

fn waiters_line(waiters: Option<&[String]>) -> String {
    let Some(waiters) = waiters else {
        return "build-slot waiters: -".to_owned();
    };
    if waiters.is_empty() {
        "build-slot waiters: 0".to_owned()
    } else {
        format!(
            "build-slot waiters: {} ({})",
            waiters.len(),
            waiters.join(", ")
        )
    }
}

/// The program store's units: the pending count, every state's count, and the next ten pending.
fn pending_section(store: Option<&str>) {
    let Some(text) = store.filter(|text| !text.is_empty()) else {
        println!("pending: no program store set");
        return;
    };
    let dir = match resolve(text, None) {
        Ok(dir) => dir,
        Err(error) => return println!("pending: unavailable ({error:#})"),
    };
    let units = match pool::units(&dir) {
        Ok(units) => units,
        Err(error) => return println!("pending: unavailable ({error})"),
    };
    let mut by_state: BTreeMap<&str, usize> = BTreeMap::new();
    for unit in &units {
        *by_state.entry(unit.state.as_str()).or_default() += 1;
    }
    let pending: Vec<&Unit> = units
        .iter()
        .filter(|unit| unit.state == pool::PENDING)
        .collect();
    println!("pending: {} units in {}", pending.len(), dir.display());
    let counts: Vec<String> = by_state
        .iter()
        .map(|(state, count)| format!("{state}={count}"))
        .collect();
    println!("  by state: {}", counts.join(" "));
    println!("  next 10 pending:");
    for unit in pending.iter().take(10) {
        println!("    {}  {}  {}", unit.id, unit.track, unit.brief);
    }
}

/// The root's unread count and the blocked and ready reports in its inbox. Both come from the root
/// hub of the project, opened in this process over the same inbox files the daemon's hub reads, so
/// the count and the subjects always agree (the daemon's roster holds the root only once a chat
/// has opened it).
fn mail_section(settings: &Settings, agent_dir: &Path, repo: &str, root: &str) {
    if let Err(error) = root_reports(settings, agent_dir, repo, root) {
        println!("unread root mail: unavailable ({error:#})");
    }
}

fn root_reports(settings: &Settings, agent_dir: &Path, repo: &str, root: &str) -> Result<()> {
    if repo.is_empty() {
        println!("unread root mail: unknown (update.repo is empty)");
        return Ok(());
    }
    let cwd = resolve(repo, None)?;
    let Some(hub) = policy::open_hub(settings, agent_dir, &cwd)? else {
        println!("unread root mail: msg is off");
        return Ok(());
    };
    let envelopes: Vec<Envelope> = hub.unread_mail(root).map_err(anyhow::Error::msg)?;
    let unread = envelopes.len();
    let blocked: Vec<&Envelope> = envelopes
        .iter()
        .filter(|mail| mail.body.trim_start().starts_with("BLOCKED"))
        .collect();
    let ready: Vec<&Envelope> = envelopes
        .iter()
        .filter(|mail| mail.body.trim_start().starts_with("READY"))
        .collect();
    println!("unread root mail: {unread}");
    println!("blocked waiting on you: {}", blocked.len());
    for mail in blocked {
        print_mail("blocked", mail);
    }
    // Ready reports pile up, one per landed unit: the count and the newest one, not every line.
    println!("ready reports unread: {}", ready.len());
    if let Some(mail) = ready.last() {
        print_mail("ready newest", mail);
    }
    Ok(())
}

/// `inbox: N open, M urgent, next due <when>`: the open decision items the daemon holds, and the
/// earliest decide-by time among them as local `YYYY-MM-DD HH:MM:SS`. The listed unit reports
/// (`unit:LANE`) are not held and take no answer, so they are not counted. With no open item it reads
/// `inbox: 0 open, 0 urgent`. A daemon that does not answer the socket probe reads
/// `inbox: daemon not answering`.
async fn inbox_section(socket: &Path, answering: bool) {
    if !answering {
        println!("inbox: daemon not answering");
        return;
    }
    let items = match UnixClient::connect(socket).await {
        Ok(mut client) => client
            .inbox(InboxCall::List { all: false })
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let items = match items {
        Ok(items) => items,
        Err(error) => return println!("inbox: unavailable ({error})"),
    };
    let open: Vec<_> = items
        .iter()
        .filter(|item| item.is_open() && !item.id.starts_with("unit:"))
        .collect();
    if open.is_empty() {
        return println!("inbox: 0 open, 0 urgent");
    }
    let urgent = open.iter().filter(|item| item.urgent).count();
    let next = open
        .iter()
        .map(|item| item.decide_by)
        .min()
        .unwrap_or_default();
    let when = i64::try_from(next)
        .ok()
        .and_then(|ms| Local.timestamp_millis_opt(ms).single())
        .map_or_else(
            || format!("{next} ms"),
            |at| at.format("%Y-%m-%d %H:%M:%S").to_string(),
        );
    println!(
        "inbox: {} open, {urgent} urgent, next due {when}",
        open.len()
    );
}

fn print_mail(kind: &str, mail: &Envelope) {
    let first: String = mail
        .body
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect();
    println!("  {kind} seq={} from={}: {first}", mail.seq, mail.from);
}
