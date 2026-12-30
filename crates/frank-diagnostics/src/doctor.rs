//! `frank doctor`, one screen of health checks. Each check reuses a read an owner already makes.
//! Those reads are the build stamp, `update::resolve`, the daemon probe and lock holder, the process table, the
//! lanes op, the gate disk read, `tools/scratch.sh status`, and the accounts load. The store size
//! rows walk the stores and keep their samples in `data/store-sizes.tsv`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use frank_archive::accounts;
use frank_archive::metrics::cost_split::{self, ProviderKind};
use frank_daemon_control::host::probe_peers;
use frank_daemon_control::{awake, daemon_probe, daemon_spawn};
use frank_loader::Seats;
use frank_loadbalance::disk::disk_floor;
use frank_rpc::client::UnixClient;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::daemon::restart_log::install_throttle_window_secs;
use frank_rpc::protocol::{DaemonStatus, RowKind};
use frank_runtime::generation;
use frank_runtime::runtime::setup::Setup;
use frank_settings::capacity::CapacitySettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::devices;
use frank_settings::gate::GateSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::pretty::PrettySettings;
use frank_settings::remote::MachinesSettings;
use frank_settings::rpc::RpcSettings;
use frank_settings::silent::DoctorSettings;
use frank_settings::update::{InstallPolicy, UpdateSettings};
use frank_types::{AssistantContent, LaneState, Message};
use tokio_util::sync::CancellationToken;

use crate::capacity_tsv::{for_each_row, stamp_at};
use crate::disk_map;
use crate::disk_rows;
use crate::doctor_placed::lanes_row;
use crate::doctor_print::{print_report, print_rows};
use crate::ps_table::{daemon_pids, orphan_tunnels, process_table};
use crate::seams::{ReplyFailure, UpdateTarget};
use crate::silent_faults;
use crate::store_rows;

/// One line of the report. `fix` is printed only when `ok` is false.
pub(crate) struct Check {
    name: Cow<'static, str>,
    ok: bool,
    detail: String,
    fix: String,
}

impl Check {
    pub(crate) fn pass(name: impl Into<Cow<'static, str>>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: true,
            detail: detail.into(),
            fix: String::new(),
        }
    }

    /// The row as (name, ok, detail, fix), for the printer module.
    pub(crate) fn parts(&self) -> (&str, bool, &str, &str) {
        (&self.name, self.ok, &self.detail, &self.fix)
    }

    pub(crate) fn fail(
        name: impl Into<Cow<'static, str>>,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            ok: false,
            detail: detail.into(),
            fix: fix.into(),
        }
    }
}

/// Prints the report and returns an error when a check fails, so the CLI exits 1. With `json`,
/// prints one JSON array of `{name, ok, detail, fix}` objects instead of the streamed text report.
pub async fn run<U: UpdateTarget, F: ReplyFailure>(trust_override: Option<bool>, json: bool) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    // Walking the stores is slow, so it runs beside the other checks.
    let stores = store_rows::Sampling::start(&setup)?;
    let settings = &setup.global_only.settings;
    let daemon = settings.get::<DaemonSettings>();
    let paths = DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)?;
    let lanes_elsewhere = daemon.lanes_elsewhere();
    let lane_paths = if lanes_elsewhere {
        DaemonPaths::resolve(daemon.lane_daemon_dir(), &setup.agent_dir)?
    } else {
        paths.clone()
    };
    let update = U::resolve(settings, &setup.agent_dir);

    // The same wait `frank daemon status` gives its probe (`daemon.startTimeoutMs`): a loaded daemon
    // that answers late is still answering, so only a daemon that stays silent for that long is no answer.
    let wait = Duration::from_millis(daemon.start_timeout_ms);
    let probe = daemon_probe::probe_within(&paths, wait).await;
    let lane_probe = if lanes_elsewhere {
        daemon_probe::probe_within(&lane_paths, wait).await
    } else {
        probe.clone()
    };
    let mut stall_dirs = vec![paths.dir()];
    if lanes_elsewhere {
        stall_dirs.push(lane_paths.dir());
    }
    let holder = if probe.is_none() {
        daemon_spawn::holder(&paths)
    } else {
        None
    };
    let kept = probe
        .as_ref()
        .map(|status| status.pid)
        .or(holder.as_ref().map(|holder| holder.pid));

    if !json {
        println!("{}", awake::status_line(&paths).await);
    }
    let table = process_table();
    let capacity = settings.get::<CapacitySettings>();
    let mut checks = vec![
        build_check(&update, settings.get::<UpdateSettings>(), probe.as_ref()),
        daemon_check(
            probe.as_ref(),
            holder.as_ref(),
            last_landing_rss(&setup),
            daemon.auto_start,
        ),
        stall_sample_check(
            &stall_dirs,
            daemon.stall_sample_window_hours,
            Local::now().naive_local(),
        ),
        peers_check(&setup, &lane_paths, lane_probe.as_ref()).await,
        rss_check(&setup),
        cpu_check(&setup),
        duplicates_check(kept, paths.dir(), table.as_deref()),
        tunnels_check(table.as_deref()),
        lanes_check(&lane_paths, lane_probe.is_some(), awake::call_limit()).await,
        disk_check(&setup)?,
        capacity_check(&update, &capacity.launch_agent_label, &capacity.job_script),
        credentials_check(&setup),
    ];
    checks.extend(disk_map::rows(&setup));
    print_rows(&checks, json);
    let stores_at = checks.len();
    checks.extend(disk_rows::rows(&setup));
    checks.push(crate::doctor_last_exit::check(paths.dir()));
    checks.push(crate::backup_row::check(&setup));
    checks.push(crate::offdisk_row::check(&setup));
    checks.push(crate::cold_row::check(&setup));
    print_rows(&checks[stores_at..], json);
    let scratch = scratch_check(
        &update,
        &setup.loaded.settings.get::<GateSettings>().scratch_script,
        settings.get::<GateSettings>().scratch_status_rows,
    );
    print_rows(&scratch, json);
    let models = models_checks::<F>(&setup, trust_override).await;
    print_rows(&models, json);
    let features = feature_checks(&setup)?;
    let seats = Seats::load_with(&setup.role_roots(), &generation::plugin_agent_dirs(&setup)?);
    let seat_skips: Vec<Check> = seats
        .canary_skips()
        .map(|problem| Check::fail("seat", problem, ""))
        .collect();
    print_rows(features.iter().chain(&seat_skips), json);
    let faults = silent_faults::run(settings, &setup.agent_dir);
    let store_checks = stores.finish().await;
    print_rows(&store_checks, json);
    checks.splice(stores_at..stores_at, store_checks);
    print_report(&checks, &scratch, &models, &features, &seat_skips, &faults, json);
    let failed = checks
        .iter()
        .chain(&scratch)
        .chain(&models)
        .chain(&features)
        .chain(&seat_skips)
        .filter(|check| !check.ok)
        .count()
        + faults.iter().filter(|fault| !fault.ok).count();
    match failed {
        0 => Ok(()),
        1 => bail!("1 check failed"),
        n => bail!("{n} checks failed"),
    }
}

fn build_check<U: UpdateTarget>(
    update: &Result<U>,
    update_settings: &UpdateSettings,
    daemon: Option<&DaemonStatus>,
) -> Check {
    let trunk = format!("{}/{}", update_settings.remote, update_settings.branch);
    let build = frank_rpc::daemon::build_id().sha;
    let live = daemon.filter(|status| !frank_rpc::daemon::same_build(&status.build, build));
    let target = match update {
        Ok(target) => target,
        Err(_) if update_settings.repo.trim().is_empty() => {
            // No checkout to read the trunk ref from: only a daemon on another build fails the row.
            return match live {
                None => Check::pass(
                    "build",
                    "update.repo is empty: no source checkout to compare with",
                ),
                Some(status) => Check::fail(
                    "build",
                    format!(
                        "this build {build}, the running daemon (pid {}) runs build {}",
                        status.pid, status.build
                    ),
                    "frank daemon reload",
                ),
            };
        }
        Err(error) => return Check::fail("build", format!("{error:#}"), "frank update --check"),
    };
    let Some(origin) = git_line(target.repo(), &["rev-parse", "--short=12", &trunk]) else {
        return Check::fail(
            "build",
            format!("{trunk} is missing in {}", target.repo().display()),
            "frank update --check",
        );
    };
    // The local `<update.remote>/<update.branch>` ref is read, not fetched, so the check stays offline.
    let matches = !build.is_empty() && origin.starts_with(build);
    // A build that differs from the trunk ref only where no build input changed holds it too.
    let covers = !matches
        && !build.is_empty()
        && target
            .build_inputs_changed(build, &origin)
            .is_ok_and(|changed| !changed);
    match (matches || covers, live) {
        (true, None) if matches => Check::pass("build", format!("{build} matches {trunk}")),
        (true, None) => Check::pass(
            "build",
            format!(
                "this build {build} covers {trunk} {origin}: no build input changed between them"
            ),
        ),
        (true, Some(status)) => Check::fail(
            "build",
            format!(
                "this build {build}, the running daemon (pid {}) runs build {}",
                status.pid, status.build
            ),
            "frank daemon reload",
        ),
        (false, live) => {
            let mut detail = format!("this build {build}, {trunk} {origin}");
            if let Some(status) = live {
                detail.push_str(&format!(
                    ", the running daemon (pid {}) runs build {}",
                    status.pid, status.build
                ));
            } else if let Some(check) = lag_check(target.repo(), update_settings, build, &origin) {
                return check;
            }
            Check::fail("build", detail, "frank update")
        }
    }
}

/// The row for a `build` that is behind the trunk commit `origin`, or `None` when it is not an ancestor
/// of `origin` or a git read fails. Under `update.install = manual` any lag passes. Under the other
/// policies the oldest landing the build lacks may be as old as the install throttle window, which
/// holds installs back that long; a window of zero or less allows no lag.
fn lag_check(repo: &Path, update: &UpdateSettings, build: &str, origin: &str) -> Option<Check> {
    let extra = format!("{origin}..{build}");
    if git_line(repo, &["rev-list", "--count", &extra])? != "0" {
        return None;
    }
    let missing = format!("{build}..{origin}");
    let commits = git_line(repo, &["rev-list", "--count", &missing])?;
    let lag = format!("{} {commits} commits ahead of {build}", update.branch);
    if update.install == InstallPolicy::Manual {
        return Some(Check::pass(
            "build",
            format!("{lag}; update.install = manual, installs happen on demand"),
        ));
    }
    // Newest first, so the last line is the oldest landing.
    let landed = git_line(repo, &["log", "--first-parent", "--format=%ct", &missing])?;
    let oldest = landed.lines().last()?.parse::<i64>().ok()?;
    let age = Utc::now().timestamp() - oldest;
    let raw = std::env::var("INSTALL_VERIFY_MIN_INTERVAL_SECS").ok();
    let limit = install_throttle_window_secs(raw.as_deref());
    let detail = format!(
        "{lag}, the oldest landed {} min ago; limit {limit} s (INSTALL_VERIFY_MIN_INTERVAL_SECS)",
        age / 60
    );
    Some(if limit > 0 && age <= limit {
        Check::pass("build", detail)
    } else {
        Check::fail("build", detail, "frank update")
    })
}

/// One clause per `[machines.<name>]` row, in name order: whether its daemon answers over the forward and
/// which build it runs. A row fails when it does not answer or runs another build than this one; its fix is
/// `frank host update <name>`. The clause and missing-tools fix live in `doctor_peers`.
/// A `buildOnly` row runs no daemon, so it gets a clause and never a fix. With no rows the row passes.
async fn peers_check(setup: &Setup, paths: &DaemonPaths, probe: Option<&DaemonStatus>) -> Check {
    let settings = &setup.global_only.settings;
    let machines = settings.get::<MachinesSettings>().list();
    if machines.is_empty() {
        return Check::pass("peers", "no [machines] rows");
    }
    let timeout = Duration::from_secs(settings.get::<LanesSettings>().call_timeout_secs);
    let peers = probe_peers(
        &machines,
        probe,
        paths.dir(),
        setup
            .global_only
            .settings
            .default_model
            .as_deref()
            .filter(|model| !model.is_empty())
            .or_else(|| {
                let app = setup.app.default_model.trim();
                (!app.is_empty()).then_some(app)
            }),
        timeout,
        settings.get::<RpcSettings>().reply_max_bytes,
    )
    .await;
    let build = frank_rpc::daemon::build_id().sha;
    let mut clauses = Vec::with_capacity(machines.len());
    let mut fixes = Vec::new();
    for (machine, peer) in machines.iter().zip(&peers) {
        let row = crate::doctor_peers::peer_row(&machine.name, peer, &build);
        clauses.push(row.clause);
        if !row.same {
            if row.cred_broken {
                fixes.push(format!(
                    "fix the credential on {} (models.toml/accounts.toml there), then re-check",
                    machine.name
                ));
            } else {
                fixes.push(format!("frank host update {}", machine.name));
            }
        }
        if let Some(fix) = row.missing_fix {
            fixes.push(fix);
        }
    }
    let detail = clauses.join("; ");
    if fixes.is_empty() {
        Check::pass("peers", detail)
    } else {
        Check::fail("peers", detail, fixes.join("; "))
    }
}

fn daemon_check(
    probe: Option<&DaemonStatus>,
    holder: Option<&daemon_spawn::Holder>,
    landing: Option<(String, f64)>,
    auto_start: bool,
) -> Check {
    if let Some(status) = probe {
        let footprint = match footprint_mib(status.pid) {
            Some(mib) => format!("footprint {mib} MiB"),
            None => "footprint unknown".to_owned(),
        };
        let landing = landing.map_or_else(String::new, |(sha, mb)| {
            let sha8 = sha.get(..8).unwrap_or(&sha);
            format!(", last landing footprint {mb:.1} MB ({sha8})")
        });
        return Check::pass(
            "daemon",
            format!(
                "pid {}, up {}s, {footprint}{landing}",
                status.pid, status.uptime_secs
            ),
        );
    }
    match holder {
        Some(holder) => Check::fail(
            "daemon",
            format!(
                "pid {} holds the lock on build {} but does not answer",
                holder.pid, holder.build
            ),
            "frank daemon stop",
        ),
        None if auto_start => Check::pass(
            "daemon",
            "not running: a chat or a session command (daemon ps, send, steer, cancel, attach) starts it when daemon.autoStart is on; a `frank -p` turn's first `task` spawn starts it too, unless an operator stop is in place; frank lane needs `frank daemon start` first; an operator stop blocks autostart until `frank daemon start`",
        ),
        None => Check::fail("daemon", "not running", "frank daemon start"),
    }
}

/// The newest stall sample the daemon wrote under any of `dirs` (`stall-*.txt`, named by UTC time,
/// so the newest name is the last written) whose modified time falls in the last `window_hours`
/// hours. A sample is information, so the row never fails; a missing dir reads as none.
fn stall_sample_check(dirs: &[&Path], window_hours: u64, now: NaiveDateTime) -> Check {
    let since = window_start(now, u32::try_from(window_hours).unwrap_or(u32::MAX));
    let newest = dirs
        .iter()
        .filter_map(|dir| std::fs::read_dir(*dir).ok())
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_str()?.to_owned();
            if !(name.starts_with("stall-") && name.ends_with(".txt")) {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            let when = DateTime::<Local>::from(modified).naive_local();
            (when >= since).then(|| (name, entry.path(), when))
        })
        .max_by(|a, b| a.0.cmp(&b.0));
    match newest {
        Some((_, path, when)) => {
            Check::pass("stalls", format!("{} written {when}", path.display()))
        }
        None => Check::pass("stalls", format!("none in the last {window_hours} h")),
    }
}

const NO_CAPACITY_TSV: &str = "no capacity.tsv yet: the capacity job writes daemon samples there";

/// The daemon footprint trend over `capacity.rssTrendHours`, read from the capacity sampler's `capacity.tsv`. The footprint is the figure the daemon is judged by: ps RSS counts freed pages the allocator keeps as reclaimable.
fn rss_check(setup: &Setup) -> Check {
    let hours = setup
        .global_only
        .settings
        .get::<CapacitySettings>()
        .rss_trend_hours;
    let since = window_start(Local::now().naive_local(), hours);
    if !setup.agent_dir.join("data").join("capacity.tsv").exists() {
        return Check::pass("rss", NO_CAPACITY_TSV);
    }
    let text = std::fs::read_to_string(setup.agent_dir.join("data").join("capacity.tsv"))
        .unwrap_or_default();
    // capacity-sample.sh writes 0 to daemon_rss_mb for a tick taken while no daemon ran, and leaves
    // footprint_mb empty there. The liveness test reads daemon_rss_mb; the figure is the footprint of
    // those live ticks.
    let mut any_rss = false;
    let mut live: BTreeSet<i64> = BTreeSet::new();
    let mut footprint: Vec<(i64, f64)> = Vec::new();
    for_each_row(&text, &["daemon_rss_mb", "footprint_mb"], since, |ts, figures| {
        any_rss |= figures[0].is_some();
        if figures[0].is_some_and(|mib| mib > 0.0) {
            live.insert(ts);
        }
        footprint.extend(figures[1].map(|mib| (ts, mib)));
    });
    drop(text);
    if !any_rss {
        return Check::fail(
            "rss",
            format!("no daemon rss samples in the last {hours} h"),
            sampler_fix(setup),
        );
    }
    if live.is_empty() {
        return Check::fail(
            "rss",
            format!("no live daemon in the last {hours} h, every sample is a daemonless tick"),
            "start the daemon: frank daemon start",
        );
    }
    let samples: Vec<(NaiveDateTime, f64)> = footprint
        .into_iter()
        .filter(|(ts, _)| live.contains(ts))
        .filter_map(|(key, mib)| stamp_at(key).map(|ts| (ts, mib)))
        .collect();
    if samples.is_empty() {
        return Check::fail(
            "rss",
            format!("no daemon footprint samples in the last {hours} h"),
            sampler_fix(setup),
        );
    }
    let values: Vec<f64> = samples.iter().map(|(_, mib)| *mib).collect();
    let mut sorted = values.clone();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    };
    let slope = slope_mib_per_hour(&samples);
    let spark = rss_sparkline(
        &samples,
        setup
            .global_only
            .settings
            .get::<PrettySettings>()
            .spark_samples,
    );
    let (newest_ts, now_mib) = samples[samples.len() - 1];
    Check::pass(
        "rss",
        format!(
            "daemon footprint {now_mib:.0} MiB at {newest_ts}, {hours} h min {:.0} median {median:.0} max {:.0} MiB, trend {slope:+.1} MiB/h over {} samples {}",
            sorted[0],
            sorted[sorted.len() - 1],
            values.len(),
            spark,
        ),
    )
}

/// The daemon CPU median over the last 24 h of capacity.tsv's `daemon_cpu_avg` column, the average
/// CPU over each sampler window, read the way `rss_check` reads `daemon_rss_mb`. The window peak
/// (`daemon_cpu`) is printed beside it. It fails when the median is at or above
/// `doctor.daemonCpuPercent`.
fn cpu_check(setup: &Setup) -> Check {
    let threshold = setup
        .global_only
        .settings
        .get::<DoctorSettings>()
        .daemon_cpu_percent;
    let since = window_start(Local::now().naive_local(), 24);
    if !setup.agent_dir.join("data").join("capacity.tsv").exists() {
        return Check::pass("cpu", NO_CAPACITY_TSV);
    }
    let text = std::fs::read_to_string(setup.agent_dir.join("data").join("capacity.tsv"))
        .unwrap_or_default();
    // A tick counts when its rss row says a daemon ran, the same test the rss row makes. An idle live
    // daemon reads 0.0 cpu and still counts; capacity-sample.sh writes 0 for both cells when no daemon ran.
    let mut any_rss = false;
    let mut live: BTreeSet<i64> = BTreeSet::new();
    let mut avg: BTreeMap<i64, f64> = BTreeMap::new();
    let mut peak: BTreeMap<i64, f64> = BTreeMap::new();
    for_each_row(&text, &["daemon_rss_mb", "daemon_cpu_avg", "daemon_cpu"], since, |ts, figures| {
        any_rss |= figures[0].is_some();
        if figures[0].is_some_and(|mib| mib > 0.0) {
            live.insert(ts);
        }
        avg.extend(figures[1].map(|average| (ts, average)));
        peak.extend(figures[2].map(|cpu| (ts, cpu)));
    });
    drop(text);
    if !any_rss {
        return Check::fail(
            "cpu",
            "no daemon cpu samples in the last 24 h",
            sampler_fix(setup),
        );
    }
    if live.is_empty() {
        return Check::fail(
            "cpu",
            "no live daemon in the last 24 h, every sample is a daemonless tick",
            "start the daemon: frank daemon start",
        );
    }
    let mut values: Vec<f64> = Vec::new();
    let mut peaks: Vec<f64> = Vec::new();
    let mut omitted = 0usize;
    for ts in &live {
        match avg.get(ts) {
            Some(average) => {
                values.push(*average);
                peaks.extend(peak.get(ts).copied());
            }
            None => omitted += 1,
        }
    }
    if values.is_empty() {
        return Check::fail(
            "cpu",
            format!(
                "no daemon cpu average in the last 24 h, {omitted} live rows carry no daemon_cpu_avg"
            ),
            "the capacity sampler adds the daemon_cpu_avg column on its next run",
        );
    }
    let peak_max = match peaks.iter().copied().max_by(f64::total_cmp) {
        Some(max) => format!("{max:.0}%"),
        None => "n/a".to_owned(),
    };
    let note = if omitted > 0 {
        format!("; {omitted} live rows carry no average and are left out")
    } else {
        String::new()
    };
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    let median = if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    };
    let count = values.len();
    if median >= threshold as f64 {
        return Check::fail(
            "cpu",
            format!(
                "daemon cpu average median {median:.1}% of one core (at or above doctor.daemonCpuPercent = {threshold}) over {count} samples in the last 24 h; peak max {peak_max}{note}"
            ),
            "reduce the daemon's load, or raise doctor.daemonCpuPercent in settings.toml",
        );
    }
    Check::pass(
        "cpu",
        format!(
            "daemon cpu average median {median:.1}% of one core (below doctor.daemonCpuPercent = {threshold}) over {count} samples in the last 24 h; peak max {peak_max}{note}"
        ),
    )
}

/// The start of a trend window: `hours` before `now`. An out-of-range window reads the whole file
/// rather than panicking.
pub(crate) fn window_start(now: NaiveDateTime, hours: u32) -> NaiveDateTime {
    chrono::TimeDelta::try_hours(i64::from(hours))
        .and_then(|window| now.checked_sub_signed(window))
        .unwrap_or(NaiveDateTime::MIN)
}

/// The least-squares slope of `samples` in MiB per hour, measured from the first sample. One sample,
/// or samples all at one instant, have no slope.
pub(crate) fn slope_mib_per_hour(samples: &[(NaiveDateTime, f64)]) -> f64 {
    let Some(origin) = samples.first().map(|(ts, _)| *ts) else {
        return 0.0;
    };
    let xs: Vec<f64> = samples
        .iter()
        .map(|(ts, _)| (*ts - origin).num_seconds() as f64 / 3600.0)
        .collect();
    let values: Vec<f64> = samples.iter().map(|(_, mib)| *mib).collect();
    let count = values.len() as f64;
    let mean_x = xs.iter().sum::<f64>() / count;
    let mean_y = values.iter().sum::<f64>() / count;
    let covariance: f64 = xs
        .iter()
        .zip(&values)
        .map(|(x, y)| (x - mean_x) * (y - mean_y))
        .sum();
    let variance: f64 = xs.iter().map(|x| (x - mean_x).powi(2)).sum();
    if variance == 0.0 {
        0.0
    } else {
        covariance / variance
    }
}

/// The samples in `bins` bins, each the mean of its samples, as a sparkline. `bins` is clamped to
/// `1..=samples.len()`.
pub(crate) fn rss_sparkline(samples: &[(NaiveDateTime, f64)], bins: usize) -> String {
    let bins = bins.max(1).min(samples.len());
    let values: Vec<f64> = samples.iter().map(|(_, mib)| *mib).collect();
    let spark_values: Vec<u64> = (0..bins)
        .map(|bin| {
            let (from, to) = (bin * values.len() / bins, (bin + 1) * values.len() / bins);
            let slice = &values[from..to];
            (slice.iter().sum::<f64>() / slice.len() as f64).round() as u64
        })
        .collect();
    frank_fmt::spark::sparkline(&spark_values)
}

/// The newest landing's sha and RSS from the `gate.landingsFile` record. `None` when the file is
/// missing or no row carries a figure.
fn last_landing_rss(setup: &Setup) -> Option<(String, f64)> {
    let settings = &setup.global_only.settings;
    let file = crate::status::resolve(
        &settings.get::<GateSettings>().landings_file,
        Some(setup.agent_dir.as_path()),
    )
    .ok()?;
    landing_rss_mb(&std::fs::read_to_string(file).ok()?)
}

/// The sha and RSS in MB of the newest row whose `rss` column (the eighth) parses as a figure.
fn landing_rss_mb(tsv: &str) -> Option<(String, f64)> {
    tsv.lines().rev().find_map(|line| {
        let fields: Vec<&str> = line.split('\t').collect();
        let mb = fields.get(7)?.parse().ok()?;
        Some((fields.get(2)?.to_string(), mb))
    })
}

fn duplicates_check(kept: Option<u32>, dir: &Path, table: Option<&str>) -> Check {
    let Some(table) = table else {
        return Check::fail(
            "duplicates",
            "the process listing failed",
            "ps -A -o pid=,ppid=,etime=,args=",
        );
    };
    let pids = daemon_pids(dir, Some(table));
    if pids.len() <= 1 {
        return Check::pass(
            "duplicates",
            format!("{} frank-daemon for {}", pids.len(), dir.display()),
        );
    }
    let extra: Vec<String> = pids
        .iter()
        .filter(|pid| Some(**pid) != kept)
        .map(u32::to_string)
        .collect();
    Check::fail(
        "duplicates",
        format!(
            "{} frank-daemon processes: {}",
            pids.len(),
            pids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        format!("kill {}", extra.join(" ")),
    )
}

async fn lanes_check(paths: &DaemonPaths, up: bool, limit: Option<std::time::Duration>) -> Check {
    if !up {
        return Check::pass("lanes", "daemon down");
    }
    let listed = awake::within_call(limit, async {
        let mut client = UnixClient::connect(&paths.socket()).await?;
        client.lanes().await
    })
    .await
    .map_err(|error| error.to_string());
    match listed {
        Ok(rows) => {
            let running = rows
                .iter()
                .filter(|row| row.kind == RowKind::Lane && row.state == LaneState::Running)
                .count();
            lanes_row(running, &rows, std::time::SystemTime::now())
        }
        Err(error) => Check::fail("lanes", error, "frank daemon status"),
    }
}

fn disk_check(setup: &Setup) -> Result<Check> {
    let settings = &setup.global_only.settings;
    let roster = devices::roster(settings, &setup.agent_dir)?;
    let disk = disk_floor(
        roster.lock_dir(),
        settings.get::<GateSettings>().disk_floor_gb,
    );
    let detail = disk.to_string();
    Ok(if disk.free_bytes.is_some() && !disk.is_short() {
        Check::pass("disk", detail)
    } else {
        Check::fail("disk", detail, scratch_fix(setup))
    })
}

/// The fix line that runs the clean verb of the script the gate.scratchScript setting names, when that setting names one.
fn scratch_fix(setup: &Setup) -> String {
    if setup
        .loaded
        .settings
        .get::<GateSettings>()
        .scratch_script
        .is_empty()
    {
        String::new()
    } else {
        format!(
            "{} clean",
            setup.loaded.settings.get::<GateSettings>().scratch_script
        )
    }
}

/// The fix line for a capacity sample that is missing: where `update.installScript` installs the
/// sampler, or none when no install script is set.
fn sampler_fix(setup: &Setup) -> String {
    let install = &setup
        .global_only
        .settings
        .get::<UpdateSettings>()
        .install_script;
    if install.is_empty() {
        String::new()
    } else {
        format!("the capacity sampler writes data/capacity.tsv every 30 s; see {install}")
    }
}

/// The scratch row of `frank doctor`. It runs only when `gate.scratchScript` names a script.
fn scratch_check<U: UpdateTarget>(
    update: &Result<U>,
    script: &str,
    status_rows: u64,
) -> Option<Check> {
    if script.is_empty() {
        return None;
    }
    let path = crate::scratch::script(update, script);
    if !path.is_file() {
        return Some(Check::fail(
            "scratch",
            format!("{script} is missing"),
            "set gate.scratchScript to a script that exists",
        ));
    }
    let output = Command::new(&path)
        .arg("status")
        .env("SCRATCH_STATUS_ROWS", status_rows.to_string())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let output = match output {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            return Some(Check::fail(
                "scratch",
                format!("{script} status exited {}", exit_text(&output.status)),
                format!("{script} status"),
            ));
        }
        Err(error) => {
            return Some(Check::fail(
                "scratch",
                format!("{script} status did not run: {error}"),
                format!("{script} status"),
            ));
        }
    };
    // `scratch.sh` prints `KEEP` or `DELETE`, or `SIZE` for a row a capped status sized but did not
    // judge, then the size as `N.NN GB`.
    let text = String::from_utf8_lossy(&output.stdout);
    let sizes: Vec<f64> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            match fields.next()? {
                "KEEP" | "DELETE" | "SIZE" => fields.next()?.parse().ok(),
                _ => None,
            }
        })
        .collect();
    let total: f64 = sizes.iter().sum();
    let bound = text.lines().map(str::trim).find_map(|line| {
        line.strip_prefix("over ")?
            .strip_suffix(" rows")?
            .parse::<u64>()
            .ok()
    });
    Some(match bound {
        Some(n) => Check::pass(
            "scratch",
            format!("over {n} rows, {total:.2} GB in {} shown", sizes.len()),
        ),
        None => Check::pass("scratch", format!("{} rows, {total:.2} GB", sizes.len())),
    })
}

fn exit_text(status: &std::process::ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| "by signal".to_owned(), |code| code.to_string())
}

/// One `models` row per name in `doctor.probeModels`, in order. A name that matches no catalog row
/// fails with its error.
async fn models_checks<F: ReplyFailure>(setup: &Setup, trust_override: Option<bool>) -> Vec<Check> {
    let names = &setup.loaded.settings.get::<DoctorSettings>().probe_models;
    let mut checks = Vec::new();
    for name in names {
        checks.push(probe_check::<F>(name, trust_override).await);
    }
    checks
}

async fn probe_check<F: ReplyFailure>(model: &str, trust_override: Option<bool>) -> Check {
    const FIX: &str = "the row's baseUrl must answer on this machine: start its server, or the tunnel it names; a seat on this row fails until it answers";
    let overrides = frank_runtime::overrides::RunOverrides {
        no_memory_pass: true,
        ..Default::default()
    };
    let flags = frank_runtime::runtime::SessionFlags {
        no_session: true,
        continue_session: false,
        session: None,
        fork: None,
        session_id: None,
        claimed: None, name: None, session_dir: None, overrides: &overrides, lease_session: false,
    };
    let cancel = CancellationToken::new();
    let result = frank_runtime::runtime::prompt(
        Some(model),
        None,
        trust_override,
        &flags,
        &["Reply with the word ready.".to_string()],
        Vec::new(),
        &cancel,
        &mut |_| {},
        &mut |_| {},
        None,
    )
    .await;

    match result {
        Err(e) => Check::fail("models", format!("{model} not answering: {e:#}"), FIX),
        Ok((messages, _)) => match messages.last() {
            Some(Message::Assistant(reply)) => {
                if let Some(text) = F::failure_text(reply) {
                    Check::fail("models", format!("{model} not answering: {text}"), FIX)
                } else {
                    let text = reply
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            AssistantContent::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        Check::fail("models", format!("{model} replied with no text"), FIX)
                    } else {
                        Check::pass("models", format!("{model} answering: {trimmed}"))
                    }
                }
            }
            _ => Check::fail("models", format!("{model} replied with no text"), FIX),
        },
    }
}

/// The capacity job's plist under `$HOME/Library/LaunchAgents`, named by the label from
/// capacity.launchAgentLabel, written by `tools/install.sh`. It
/// must run the copy under `update.binDir/tools`, which `frank update` refreshes; any other is stale.
/// The settings whose built-in default named nothing a checkout needs before the built-in defaults went
/// empty, each with what it turns on. An empty one is off, and its row says which key turns it on.
const OFF_BY_DEFAULT: [(&str, &str); 16] = [
    ("lanes.scratchSweep", "the scratch sweep of landed units"),
    ("lanes.retroScript", "the lane retro script"),
    (
        "sessionSearch.docRoots",
        "archiving vault documents for frank sessions search",
    ),
    ("task.landScript", "landing READY branches (task.autoLand)"),
    (
        "task.landBatchScript",
        "landing several READY heads as one batch",
    ),
    ("task.gateCommand", "the gate command a lane's brief names"),
    ("update.buildScript", "building in frank update"),
    (
        "update.installScript",
        "rewriting the capacity plist after frank update",
    ),
    ("update.probeScript", "the probes after frank update"),
    (
        "update.buildMetricsScript",
        "the build metrics after frank update",
    ),
    (
        "update.installedScripts",
        "copying scripts into the bin dir's tools folder",
    ),
    ("capacity.jobScript", "the capacity job check"),
    ("gate.scratchScript", "frank doctor's scratch row"),
    ("gate.drainScript", "the ready-branch scan in frank status"),
    ("kb.dir", "the knowledge base (frank kb)"),
    (
        "lanes.reviewPaths",
        "the reviewer rule for paths the user sees",
    ),
];

/// The global-only keys a checkout with a project file used to get from the built-in defaults. Empty in the
/// global settings while that project file is here, the key is the upgrade gap `frank doctor` names.
const MOVED_TO_GLOBAL: [&str; 11] = [
    "lanes.scratchSweep",
    "lanes.retroScript",
    "sessionSearch.docRoots",
    "task.landScript",
    "task.landBatchScript",
    "update.buildScript",
    "update.installScript",
    "update.probeScript",
    "update.buildMetricsScript",
    "update.installedScripts",
    "capacity.jobScript",
];

/// One row per feature `OFF_BY_DEFAULT` turns off: off and the key that turns it on. A key
/// `MOVED_TO_GLOBAL` names is a fail only when the checkout's project file sets it: the loader drops a
/// global-only key from the project layer, so that value is not applied and the global line is missing.
fn feature_checks(setup: &Setup) -> Result<Vec<Check>> {
    let project_file = setup
        .cwd
        .join(&setup.app.project_config_dir)
        .join(frank_settings::FILE);
    let mut checks = Vec::new();
    for (key, feature) in OFF_BY_DEFAULT {
        let text = match frank_settings::value_of(&setup.loaded.settings, &setup.app, key) {
            Ok(text) => text,
            Err(error) => {
                checks.push(Check::fail(key, format!("{error:#}"), "frank config show"));
                continue;
            }
        };
        if !matches!(text.trim(), "" | "[]") {
            continue;
        }
        if MOVED_TO_GLOBAL.contains(&key) && project_sets(&project_file, key)? {
            checks.push(Check::fail(
                key,
                format!("off: {feature} is empty in the global settings"),
                format!(
                    "add the {key} line to {} (docs/usage.md, \"Upgrading across this change\")",
                    setup.global_file.display()
                ),
            ));
        } else {
            checks.push(Check::pass(
                key,
                format!("off: {feature}; set {key} to turn it on"),
            ));
        }
    }
    let model = match frank_settings::value_of(&setup.loaded.settings, &setup.app, "webSearch.model") {
        Ok(text) => text,
        Err(error) => {
            checks.push(Check::fail("web_search", format!("{error:#}"), "frank config show"));
            return Ok(checks);
        }
    };
    checks.push(if model.trim().is_empty() {
        Check::pass("web_search", "off (set webSearch.model to enable)".to_string())
    } else {
        Check::pass("web_search", "on (webSearch.model is set)".to_string())
    });
    Ok(checks)
}

/// Whether the project file at `path` sets the dotted `key` to a value that is not empty.
fn project_sets(path: &Path, key: &str) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut node = &table;
    let mut parts = key.split('.').peekable();
    while let Some(part) = parts.next() {
        let Some(value) = node.get(part) else {
            return Ok(false);
        };
        if parts.peek().is_none() {
            return Ok(match value {
                toml::Value::String(text) => !text.is_empty(),
                toml::Value::Array(items) => !items.is_empty(),
                _ => true,
            });
        }
        let Some(inner) = value.as_table() else {
            return Ok(false);
        };
        node = inner;
    }
    Ok(false)
}

fn capacity_check<U: UpdateTarget>(update: &Result<U>, label: &str, job_script: &str) -> Check {
    if !cfg!(target_os = "macos") {
        return Check::pass("capacity", "no capacity job on this platform");
    }
    if label.is_empty() {
        return Check::fail(
            "capacity",
            "capacity.launchAgentLabel is empty",
            "set capacity.launchAgentLabel and rerun frank doctor",
        );
    }
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        return Check::fail(
            "capacity",
            "HOME is not set",
            "set HOME and rerun frank doctor",
        );
    };
    let fix = match update {
        Ok(update) if !update.install_script().is_empty() => format!(
            "run bash {} --plist-only --prefix {} (it does not build)",
            frank_proc::shell_quote(
                &update
                    .worktree()
                    .join(update.install_script())
                    .display()
                    .to_string()
            ),
            frank_proc::shell_quote(&update.bin_dir().display().to_string())
        ),
        _ => String::new(),
    };
    let plist = Path::new(&home)
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist"));
    let text = match std::fs::read_to_string(&plist) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Check::pass("capacity", "no capacity job plist");
        }
        Err(error) => {
            return Check::fail(
                "capacity",
                format!("{} did not read: {error}", plist.display()),
                fix,
            );
        }
    };
    let Some(script) = capacity_job_script(&text) else {
        return Check::fail(
            "capacity",
            format!("{} names no ProgramArguments script", plist.display()),
            fix,
        );
    };
    let Some(job_name) = Path::new(job_script).file_name() else {
        return Check::fail(
            "capacity",
            "capacity.jobScript is not set",
            "set capacity.jobScript in the global settings file to the capacity job's script",
        );
    };
    let expected = match update {
        Ok(update) => update.bin_dir().join("tools").join(job_name),
        Err(error) => {
            return Check::fail("capacity", format!("{error:#}"), "frank update --check");
        }
    };
    // install.sh writes the path as `pwd` prints it, which keeps a symlink in the prefix; compare resolved paths.
    let same = match (
        std::fs::canonicalize(&script),
        std::fs::canonicalize(&expected),
    ) {
        (Ok(job), Ok(installed)) => job == installed,
        _ => Path::new(&script) == expected,
    };
    if same {
        match launchd_last_exit_code(label) {
            Some(code) if code != 0 => Check::fail(
                "capacity",
                format!("launchd job {label} has last exit code = {code}"),
                "read the job's log, fix the failure, then rerun frank doctor",
            ),
            _ => Check::pass("capacity", format!("capacity job runs {script}")),
        }
    } else {
        Check::fail(
            "capacity",
            format!(
                "capacity job runs {script}, the installed copy is {}",
                expected.display()
            ),
            fix,
        )
    }
}

/// The `last exit code = N` line that `launchctl print gui/<uid>/<label>` reports, or None when launchd
/// has no numeric exit code for the job (never run, or the job is not loaded).
fn launchd_last_exit_code(label: &str) -> Option<i32> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // SAFETY: getuid reads no memory.
    let uid = unsafe { libc::getuid() };
    let output = std::process::Command::new("launchctl")
        .arg("print")
        .arg(format!("gui/{uid}/{label}"))
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().strip_prefix("last exit code =")?.trim().parse().ok())
}

/// The script the capacity plist runs: the `<string>` element after `<string>/bin/bash</string>` in
/// `ProgramArguments`, with the XML escapes undone. The search covers only the text from the
/// `ProgramArguments` key to the end of its array, and reads that text whole, because a plist may put
/// the elements on one line or on several. A script with a raw `<` has an unclosed string, so it is
/// refused. `&amp;` goes last so `&amp;lt;` stays `&lt;`.
fn capacity_job_script(plist_text: &str) -> Option<String> {
    let arguments = plist_text
        .split_once("<key>ProgramArguments</key>")?
        .1
        .split_once("</array>")?
        .0;
    let after_bash = arguments
        .split_once("<string>/bin/bash</string>")?
        .1
        .trim_start();
    let script = after_bash
        .strip_prefix("<string>")?
        .split_once("</string>")?
        .0;
    if script.contains('<') {
        return None;
    }
    Some(
        script
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

fn credentials_check(setup: &Setup) -> Check {
    let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    match accounts::load(&setup.agent_dir, auth_dir) {
        Ok(loaded) if !loaded.file.accounts.is_empty() => Check::pass(
            "credentials",
            format!("{} accounts", loaded.file.accounts.len()),
        ),
        Ok(_) if zero_account_route(setup) => Check::pass(
            "credentials",
            "0 accounts: a key, key command, local model or other-machine row answers",
        ),
        Ok(_) => Check::fail(
            "credentials",
            "0 accounts: no key, key command, local model or other-machine row",
            "frank login",
        ),
        // The load error text can carry a credential command, so only the fact is printed.
        Err(_) => Check::fail("credentials", "accounts did not load", "frank login"),
    }
}

/// Whether a run with no account has a row that can answer: a kept provider (an environment
/// key, an own Claude login or a relay row for another machine) counts only when it is not
/// switched off (`disabledProviders`), a catalog row with its own key command counts only when
/// its provider is neither Local nor switched off, or a Local provider the settings choose
/// counts only when its provider is not switched off. A `scripted` stand-in row does not count.
/// A bare `defaultModel` is read under `defaultProvider`, as the runtime reads it. A selector that
/// names no catalog row counts by the text before its first `/`, so an `enabledModels` glob such
/// as `ollama/*` is read. A catalog that does not load names no row.
fn zero_account_route(setup: &Setup) -> bool {
    let settings = &setup.loaded.settings;
    let disabled = |provider: &str| settings.disabled_providers.iter().any(|id| id == provider);
    if setup.kept_providers.iter().any(|id| !disabled(id)) {
        return true;
    }
    let Ok(catalog) = generation::Catalog::load_skipping_bad_rows(&setup.agent_dir) else {
        return false;
    };
    let local = |provider: &str| {
        cost_split::kind_of(provider).is_ok_and(|kind| kind == ProviderKind::Local)
    };
    let local_on = |provider: &str| local(provider) && !disabled(provider);
    // The scripted api answers from its script; its credentialCommand is a stand-in, not a key.
    let keyed = catalog.rows().iter().any(|row| {
        !row.credential_command.is_empty()
            && !row.reads_own_login()
            && !local(&row.model.provider)
            && !disabled(&row.model.provider)
            && row.model.api != "scripted"
    });
    // A bare defaultModel resolves under defaultProvider, as `default_model_opt` resolves it; an
    // empty one is unset.
    let default_model = settings
        .default_model
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| match settings.default_provider.as_deref() {
            Some(provider) if !id.contains('/') => format!("{provider}/{id}"),
            _ => id.to_owned(),
        });
    let chosen = |selector: &str| match catalog.find(selector) {
        Ok(row) => local_on(&row.model.provider),
        Err(_) => selector.split_once('/').is_some_and(|(provider, _)| local_on(provider)),
    };
    keyed
        || settings.enabled_providers.iter().any(|provider| local_on(provider))
        || default_model
            .iter()
            .chain(settings.model_roles.values())
            .chain(&settings.enabled_models)
            .any(|selector| chosen(selector))
}

fn tunnels_check(table: Option<&str>) -> Check {
    let Some(table) = table else {
        return Check::fail(
            "tunnels",
            "the process listing failed",
            "ps -A -o pid=,ppid=,etime=,args=",
        );
    };
    let orphans = orphan_tunnels(table);
    if orphans.is_empty() {
        return Check::pass("tunnels", "0 orphan peer tunnels");
    }
    let detail: Vec<String> = orphans
        .iter()
        .map(|orphan| {
            format!(
                "pid {}, age {}, -L {}",
                orphan.pid, orphan.age, orphan.local
            )
        })
        .collect();
    let kill: Vec<String> = orphans
        .iter()
        .map(|orphan| orphan.pid.to_string())
        .collect();
    Check::fail(
        "tunnels",
        format!(
            "{} orphan peer tunnels: {}",
            orphans.len(),
            detail.join("; ")
        ),
        format!("kill {}", kill.join(" ")),
    )
}

/// The physical footprint of `pid` in MiB, the figure #406 gates on (`ps` RSS counts pages the allocator
/// has already returned). `None` when the read fails.
fn footprint_mib(pid: u32) -> Option<u64> {
    frank_proc::process_groups::phys_footprint(pid).map(|bytes| bytes / 1_048_576)
}

/// A git read of the checkout, or `None` when git fails or prints nothing. Never fetches.
fn git_line(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

