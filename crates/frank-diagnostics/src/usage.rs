use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::table::{Align, Table};
use anyhow::{Context, anyhow};
use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, Utc};
use frank_archive::metrics::{
    self, CostSourceMix, Filter, GroupBy, PruneReport, Reclaim, Report, TimingStat, Totals,
    schema::SCHEMA_VERSION,
};
use frank_rpc::daemon::DaemonPaths;
use frank_runtime::runtime::setup::Setup;
use frank_session::session::{SessionEntry, SessionManager};
use frank_settings::{
    daemon::DaemonSettings, gate::GateSettings, metrics::MetricsSettings,
    session_search::SessionSearchSettings,
};
use frank_types::{AssistantContent, Cost, Message};

pub mod landings;
pub mod plans;
pub mod program;

mod plan_lines;
mod runs_out;
use plan_lines::plan_line;

/// The `--group-by` key that prints the prompt-cache miss report instead of the call rows.
const CAUSE_GROUP: &str = "cause";

/// The `frank usage` flags. The CLI passes the text it validated; `run` resolves the time values.
#[derive(Debug, Default)]
pub struct Request {
    pub rebuild: bool,
    pub prune: bool,
    pub from_calls: bool,
    pub json: bool,
    pub since: Option<TimeBound>,
    pub until: Option<TimeBound>,
    pub session: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub account: Option<String>,
    pub lane: Option<String>,
    pub outcome: Option<String>,
    pub purpose: Option<String>,
    pub tool: Option<String>,
    pub group_by: Option<String>,
    /// Print one row per unit the program store names, instead of the call report.
    pub units: bool,
    /// Print one row per build the program store names, instead of the call report.
    pub builds: bool,
    /// Print one row per `land/*` tag, instead of the call report.
    pub landings: bool,
    /// Print one row per group of `lane_runs` rows, instead of the call report.
    pub lanes: bool,
    /// Print one row per issue number the `lane_runs` rows carry, instead of the call report.
    pub issues: bool,
    /// Copy this source's rows into the metrics index and print them. Only `cli-proxy` is accepted.
    pub source: Option<String>,
}

/// A flag that would filter or replace the proxy row print. `--json` is allowed.
fn source_conflict(request: &Request) -> Option<&'static str> {
    if request.rebuild {
        return Some("--rebuild");
    }
    if request.prune {
        return Some("--prune");
    }
    if request.from_calls {
        return Some("--from-calls");
    }
    if request.since.is_some() {
        return Some("--since");
    }
    if request.until.is_some() {
        return Some("--until");
    }
    if request.session.is_some() {
        return Some("--session");
    }
    if request.model.is_some() {
        return Some("--model");
    }
    if request.provider.is_some() {
        return Some("--provider");
    }
    if request.account.is_some() {
        return Some("--account");
    }
    if request.lane.is_some() {
        return Some("--lane");
    }
    if request.outcome.is_some() {
        return Some("--outcome");
    }
    if request.purpose.is_some() {
        return Some("--purpose");
    }
    if request.tool.is_some() {
        return Some("--tool");
    }
    if request.group_by.is_some() {
        return Some("--group-by");
    }
    if request.units {
        return Some("--units");
    }
    if request.builds {
        return Some("--builds");
    }
    if request.landings {
        return Some("--landings");
    }
    if request.lanes {
        return Some("--lanes");
    }
    if request.issues {
        return Some("--issues");
    }
    None
}

/// Prints the `frank usage` report. The skipped-session warnings go to stderr before it.
pub fn run<T: Table>(
    request: &Request,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let (warnings, text) = text::<T>(request, session_dir, trust_override);
    for warning in &warnings {
        eprintln!("{warning}");
    }
    print!("{}", text?);
    Ok(())
}

/// The `frank usage` report as the text the command prints, each line ending in a newline, and the
/// skipped-session warnings as the command writes them to stderr, prefix included. The warnings come
/// back beside the report, because a report that fails after the index walk still produced them.
pub fn text<T: Table>(
    request: &Request,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> (Vec<String>, anyhow::Result<String>) {
    let mut warnings = Vec::new();
    let report = render::<T>(request, session_dir, trust_override, &mut warnings);
    (warnings, report)
}

fn render<T: Table>(
    request: &Request,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<String> {
    if request.json && request.group_by.as_deref() == Some(CAUSE_GROUP) {
        anyhow::bail!("--group-by cause prints text only, so it cannot be combined with --json");
    }
    let setup = Setup::load(trust_override)?;
    if !setup.loaded.settings.get::<MetricsSettings>().enabled {
        return Ok("The metrics index is disabled (metrics.enabled = false).\n".to_owned());
    }
    if let Some(source) = request.source.as_deref() {
        if source != "cli-proxy" {
            anyhow::bail!("unknown --source {source}: the only source is cli-proxy");
        }
        if let Some(flag) = source_conflict(request) {
            anyhow::bail!(
                "--source cli-proxy prints every proxy row, so it cannot be combined with {flag}"
            );
        }
        let path = metrics::cli_proxy::resolve_db(
            &setup.agent_dir,
            setup
                .loaded
                .settings
                .get::<MetricsSettings>()
                .cli_proxy_db
                .as_deref(),
        )?;
        let frank_archive::index::Store { conn, notes } = setup.index_location().open()?;
        warnings.extend(notes.into_iter().map(|note| format!("frank: {note}")));
        metrics::ensure_generation(&conn)?;
        metrics::cli_proxy::ingest(&conn, &path)?;
        return if request.json {
            metrics::cli_proxy::json_text(&conn)
        } else {
            metrics::cli_proxy::text(&conn)
        };
    }
    let view = request.view()?;
    if let Some(archive_view @ (program::View::Lanes | program::View::Issues)) = view {
        let path = archive_path(&setup)?;
        if let Some(message) = missing_archive(&path) {
            return Ok(message);
        }
        let busy_timeout_ms = archive_busy_timeout_ms(&setup);
        return match archive_view {
            program::View::Issues => {
                program::issues_text::<T>(&path, request.json, busy_timeout_ms)
            }
            _ => {
                let window = filter(request, Utc::now())?;
                program::lane_stats_text::<T>(
                    &path,
                    &program::lane_keys(request.group_by.as_deref())?,
                    (window.since_ms, window.until_ms),
                    request.json,
                    busy_timeout_ms,
                )
            }
        };
    }
    if view == Some(program::View::Landings)
        && let Some(names) = request.group_by.as_deref()
    {
        let gate = setup.global_only.settings.get::<GateSettings>();
        let file = crate::status::resolve(&gate.landings_file, Some(setup.agent_dir.as_path()))?;
        return Ok(landings::grouped_text::<T>(
            &file,
            &landings::parse_groups(names)?,
            request.json,
        ));
    }
    let now = Utc::now();
    let filter = filter(request, now)?;
    let group_by = request
        .group_by
        .as_deref()
        .filter(|name| *name != CAUSE_GROUP)
        .map(|name| {
            GroupBy::from_name(name).ok_or_else(|| anyhow!("unrecognised --group-by {name}"))
        })
        .transpose()?;
    let root = setup.sessions_root(session_dir)?;
    if request.rebuild {
        anyhow::ensure!(
            session_dir.is_none(),
            "--rebuild rebuilds the whole sessions root; drop --session-dir"
        );
        let location = setup.index_location();
        let path = location.path()?;
        if path.exists() {
            let whole = setup.sessions_root(None)?;
            let note = frank_archive::index::replace_damaged(
                &path,
                &whole,
                setup.index_parts(),
                location.busy_timeout_ms,
            )?;
            warnings.push(format!("frank: {note}"));
        }
    }
    // A plain call report reads the index as it stands. Each call is written to the index as its
    // session makes it, so the report needs no catch-up over the session files; the calls a live
    // write missed come from the daemon's archive pass. Every other report, and a plain one on an
    // index that does not exist yet or whose rollup generation is stale, takes the writable path.
    let plain = !request.rebuild
        && !request.prune
        && view.is_none()
        && request.tool.is_none()
        && request.group_by.as_deref() != Some(CAUSE_GROUP)
        && group_by != Some(GroupBy::Trigger)
        && !group_by.is_some_and(|by| by == GroupBy::Tool || by.reads_session_lanes());
    let read_only = if plain {
        setup.index_location().open_read_only()?
    } else {
        None
    };
    let read_only = match read_only {
        Some(store) => {
            metrics::rollup::readiness::generation_current(&store.conn)?.then_some(store)
        }
        None => None,
    };
    let conn = match read_only {
        Some(store) => store.conn,
        None => {
            let frank_archive::index::Store { conn, notes } = setup.index_location().open()?;
            warnings.extend(notes.into_iter().map(|note| format!("frank: {note}")));
            metrics::ensure_generation(&conn)?;
            if std::env::var_os("FRANK_METRICS_READ_COUNTER").is_some() {
                metrics::reset_call_row_reads();
            }
            let caught_up = frank_archive::index::catch_up(
                &conn,
                &root,
                setup.index_parts(),
                frank_archive::index::UNBOUNDED,
            )?;
            if std::env::var_os("FRANK_METRICS_READ_COUNTER").is_some() {
                eprintln!("call-row-reads {}", metrics::call_row_reads());
            }
            warnings.extend(
                caught_up
                    .warnings
                    .into_iter()
                    .map(|warning| format!("frank: skipping {warning}")),
            );
            conn
        }
    };
    let mut text = String::new();
    if request.prune {
        let metrics = setup.loaded.settings.get::<MetricsSettings>();
        let archive_file = archive_path(&setup)?;
        // The search tables move into the session archive, so with no archive yet they wait for the pass.
        if missing_archive(&archive_file).is_none() {
            let archive = frank_archive::session_archive::open_derived(
                &archive_file,
                archive_busy_timeout_ms(&setup),
            )?;
            let floor_gb = setup.loaded.settings.get::<frank_settings::gate::GateSettings>().disk_floor_gb;
            let has_room = || !frank_loadbalance::disk::disk_floor(&archive_file, floor_gb).is_short();
            let roles = frank_archive::session_archive::archive_roles(&setup.loaded.settings);
            let moved = frank_archive::session_archive::hit_move::run(
                &conn,
                &archive,
                now.timestamp_millis(),
                &roles,
                &has_room,
            )?;
            if let Some(piece) = moved.filter(|_| !request.json) {
                text.push_str(&piece);
                text.push('\n');
            }
        }
        // While the search tables remain, the byte cap is off: it must not delete ledger days to pay for their bytes.
        let max_db_bytes = if frank_archive::session_archive::hit_move::hit_present(&conn)? {
            0
        } else {
            metrics.max_db_bytes
        };
        let pruned = metrics::prune(
            &conn,
            metrics.retention_days,
            now.timestamp_millis(),
            metrics.prune_batch_rows,
            max_db_bytes,
        )?;
        let reclaimed = metrics::reclaim(
            &conn,
            metrics.vacuum_free_percent,
            metrics.prune_batch_rows,
            true,
        )?;
        let db_path = setup.index_location().path()?;
        let swept = frank_archive::index::remove_quarantine_copies(&db_path)?;
        let line = prune_line(&pruned, &reclaimed)?;
        if !request.json {
            text.push_str(&line);
            text.push('\n');
            if swept.0 > 0 {
                text.push_str(&format!(
                    "removed quarantine copies: {} ({} bytes)\n",
                    swept.0, swept.1
                ));
            }
        }
    }
    if request.group_by.as_deref() == Some(CAUSE_GROUP) {
        let minimum = setup
            .loaded
            .settings
            .get::<MetricsSettings>()
            .cache_min_prefix;
        let daemon = setup.global_only.settings.get::<DaemonSettings>();
        let daemon_dir = DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)?;
        text.push_str(&metrics::cache_report_text(
            &conn,
            &filter,
            minimum,
            &setup.agent_dir,
            daemon_dir.dir(),
        )?);
        return Ok(text);
    }
    if let Some(view) = view {
        let path = archive_path(&setup)?;
        if let Some(message) = missing_archive(&path) {
            return Ok(format!("{text}{message}"));
        }
        let archive = frank_archive::session_archive::open_read_only_at(
            &path,
            u32::try_from(archive_busy_timeout_ms(&setup)).unwrap_or(u32::MAX),
        )?;
        let index = metrics::program::read(&archive, &conn)?;
        return Ok(format!(
            "{text}{}",
            program::text::<T>(view, &index, request.json)?
        ));
    }
    if group_by.is_some_and(GroupBy::reads_session_lanes) {
        let path = archive_path(&setup)?;
        // A missing archive is created empty by the writable open, as it always was, so unattributed
        // calls still group; an archive that exists is only read.
        let archive = if path.is_file() {
            frank_archive::session_archive::open_read_only_at(
                &path,
                u32::try_from(archive_busy_timeout_ms(&setup)).unwrap_or(u32::MAX),
            )?
        } else {
            frank_archive::session_archive::open(&path, archive_busy_timeout_ms(&setup))?
        };
        metrics::load_session_lanes(&conn, &archive)?;
    }
    let report = metrics::report(&conn, &filter, group_by, request.from_calls)?;
    let facts = session_facts(&root, group_by, &report)?;
    let now_ms = now.timestamp_millis();
    let (mut forecast, lookback_ms) = runs_out::forecasts(&setup, &conn, now_ms)?;
    forecast.extend(runs_out::daemon_forecasts(&setup, now_ms, warnings));
    if request.json {
        let forecast = serde_json::to_value(&forecast)?;
        text.push_str(&json_text(&report, now_ms, &facts, &forecast));
    } else {
        let names = frank_archive::accounts::account_names(&setup.agent_dir);
        text.push_str(&table_text::<T>(&report, group_by, &facts, &names));
        if let Some(line) = plan_line(&plans::list(&setup.agent_dir)?, &filter, now)? {
            text.push_str(&line);
            text.push('\n');
        }
        text.push_str(&runs_out::runs_out_lines(&forecast, lookback_ms, &names));
    }
    Ok(text)
}

/// The line the archive views print in place of their table when no session archive exists yet.
fn missing_archive(path: &Path) -> Option<String> {
    (!path.is_file()).then(|| {
        format!(
            "no session archive at {}; run `frank sessions archive`\n",
            path.display()
        )
    })
}

fn archive_path(setup: &Setup) -> anyhow::Result<PathBuf> {
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    frank_archive::session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())
}

fn archive_busy_timeout_ms(setup: &Setup) -> u64 {
    setup
        .loaded
        .settings
        .get::<SessionSearchSettings>()
        .archive_busy_timeout_ms
}

/// The window the report covers as `[from, to)` in `YYYY-MM-DD`: the `--since` and `--until` bounds
/// when they name it, else the earliest plan start, else today.
fn report_window(
    filter: &Filter,
    plans: &[plans::Plan],
    now: DateTime<Utc>,
) -> anyhow::Result<(String, String)> {
    let today = midnight(now.date_naive());
    let from_ms = match filter.since_ms {
        Some(ms) => ms,
        None => plans
            .iter()
            .filter_map(|plan| NaiveDate::parse_from_str(&plan.starts, "%Y-%m-%d").ok())
            .min()
            .map_or(today, midnight),
    };
    let to_ms = match filter.until_ms {
        Some(ms) => ms,
        None => midnight(next_day(now.date_naive())?),
    };
    Ok((day_text(from_ms)?, day_text(to_ms)?))
}

/// The UTC day `ms` falls on, as `YYYY-MM-DD`.
fn day_text(ms: i64) -> anyhow::Result<String> {
    let at = DateTime::<Utc>::from_timestamp_millis(ms)
        .with_context(|| format!("{ms} ms is out of range"))?;
    Ok(at.format("%Y-%m-%d").to_string())
}

/// What a session row shows beyond its call totals. Every fact is `None` when no source holds it,
/// and a column with no fact prints `?` rather than a zero the sources never claimed.
#[derive(Debug, Clone, Copy, Default)]
struct SessionFacts {
    messages: Option<u64>,
    turns: Option<u64>,
    tool_calls: Option<u64>,
    kind: Option<&'static str>,
}

/// The facts of every session the report groups by, read from the session listing the store already
/// walks: `SessionInfo` holds the message count and the kind, and the entries on the branch hold the
/// assistant messages (the turns) and the tool calls those messages made. A session row for a session
/// the listing does not reach holds none of them.
fn session_facts(
    root: &Path,
    by: Option<GroupBy>,
    report: &Report,
) -> anyhow::Result<HashMap<String, SessionFacts>> {
    let mut facts = HashMap::new();
    if by != Some(GroupBy::Session) {
        return Ok(facts);
    }
    let wanted: Vec<&str> = report
        .groups
        .iter()
        .filter_map(|group| group.key.as_deref())
        .collect();
    for dir in frank_session::session::session_dirs(root)? {
        for info in SessionManager::list(&dir) {
            if !wanted.contains(&info.id.as_str()) {
                continue;
            }
            let mut row = SessionFacts {
                messages: Some(info.message_count as u64),
                kind: Some(info.kind.name()),
                ..SessionFacts::default()
            };
            if let Ok(manager) = SessionManager::open_read_only(Path::new(&info.path)) {
                let (mut turns, mut tool_calls) = (0u64, 0u64);
                for entry in manager.get_branch(None)? {
                    if let SessionEntry::Message(message) = entry.as_ref()
                        && let Message::Assistant(reply) = &message.message
                    {
                        turns += 1;
                        tool_calls += reply
                            .content
                            .iter()
                            .filter(|part| matches!(part, AssistantContent::ToolCall(_)))
                            .count() as u64;
                    }
                }
                row.turns = Some(turns);
                row.tool_calls = Some(tool_calls);
            }
            facts.insert(info.id, row);
        }
    }
    Ok(facts)
}

fn prune_line(pruned: &PruneReport, reclaimed: &Reclaim) -> anyhow::Result<String> {
    let cutoff_ms = if pruned.capped && pruned.cap_cutoff_ms > 0 {
        pruned.cap_cutoff_ms
    } else {
        pruned.cutoff_ms
    };
    let mut text = if pruned.retention_days == 0 && !pruned.capped {
        "Nothing pruned: metrics.retentionDays is 0, which keeps every derived row.".to_owned()
    } else {
        let cutoff = DateTime::<Utc>::from_timestamp_millis(cutoff_ms)
            .with_context(|| format!("prune cutoff {cutoff_ms} ms is out of range"))?;
        if pruned.already_pruned && !pruned.capped {
            format!(
                "Nothing pruned: already pruned to the cutoff of {}, the window is {} days.",
                cutoff.format("%Y-%m-%d"),
                pruned.retention_days,
            )
        } else {
            let cap_note = if pruned.capped {
                "; metrics.maxDbBytes cap"
            } else {
                ""
            };
            format!(
                "pruned: {} call rows, {} tool_call rows, {} rollup rows, {} event rows, {} prompt_block rows, {} pending_call rows, {} quota snapshots older than {} UTC (metrics.retentionDays = {}{cap_note}) in {} batches, longest write lock {} ms.",
                pruned.calls,
                pruned.tool_calls,
                pruned.rollup_rows,
                pruned.events,
                pruned.prompt_blocks,
                pruned.pending_calls,
                pruned.quota_snapshots,
                cutoff.format("%Y-%m-%d"),
                pruned.retention_days,
                pruned.batches,
                pruned.longest_hold_ms,
            )
        }
    };
    if reclaimed.converted {
        text.push_str(&format!(
            "\nconverted to incremental vacuum: full VACUUM ran once, file pages freed {}",
            reclaimed.pages_freed
        ));
    } else if reclaimed.pages_freed > 0 {
        text.push_str(&format!(
            "\nshrank the file by {} pages",
            reclaimed.pages_freed
        ));
    }
    if pruned.capped {
        text.push_str(&format!(
            "\nmetrics.maxDbBytes cap: file now {} bytes",
            pruned.file_bytes
        ));
    }
    if !pruned.cap_stop.is_empty() {
        text.push_str(&format!(
            "\nmetrics.maxDbBytes cap stopped: {}; file now {} bytes",
            pruned.cap_stop, pruned.file_bytes
        ));
    }
    if !pruned.quota_copy_stop.is_empty() {
        text.push_str(&format!(
            "\nold account quota snapshots were kept, because copying them to the history file failed: {}",
            pruned.quota_copy_stop
        ));
    }
    Ok(text)
}

impl Request {
    /// The program table the flags ask for. Two of them name two tables, which is an error; a view
    /// and `--group-by` are two reports, which is an error too, except `--landings` and `--lanes`, which group their own rows. A `--group-by` of only lane keys (`role`, `seat`, `playbook`) with no view flag is the `--lanes` view.
    fn view(&self) -> anyhow::Result<Option<program::View>> {
        let named: Vec<program::View> = [
            (self.units, program::View::Units),
            (self.builds, program::View::Builds),
            (self.landings, program::View::Landings),
            (self.lanes, program::View::Lanes),
            (self.issues, program::View::Issues),
        ]
        .into_iter()
        .filter_map(|(set, view)| set.then_some(view))
        .collect();
        let Some(view) = named.first().copied() else {
            let lanes = self.group_by.as_deref().is_some_and(program::is_lane_group);
            return Ok(lanes.then_some(program::View::Lanes));
        };
        if let Some(second) = named.get(1) {
            anyhow::bail!(
                "--{} and --{} print two tables; name one",
                view.name(),
                second.name()
            );
        }
        let groups_its_rows = matches!(view, program::View::Landings | program::View::Lanes);
        if self.group_by.is_some() && !groups_its_rows {
            anyhow::bail!(
                "--group-by reports calls, and --{} reports the program; name one",
                view.name()
            );
        }
        Ok(Some(view))
    }
}

/// A `--since` or `--until` value, already parsed at the CLI boundary and resolved against the clock here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeBound {
    /// `today`: the current UTC day.
    Today,
    /// A calendar date: the whole UTC day.
    Date { year: i32, month: u32, day: u32 },
    /// A span back from now, `<n>d`.
    Days(i64),
    /// A span back from now, `<n>h`.
    Hours(i64),
}

/// `--since` is inclusive: the start of `today` or of the date, or the span back from now.
pub fn start_ms(bound: TimeBound, now: DateTime<Utc>) -> anyhow::Result<i64> {
    match bound {
        TimeBound::Today => Ok(midnight(now.date_naive())),
        TimeBound::Date { year, month, day } => Ok(midnight(calendar_date(year, month, day)?)),
        TimeBound::Days(_) | TimeBound::Hours(_) => back(now, bound),
    }
}

/// `--until` is exclusive: `today` and a date cover their whole UTC day.
fn end_ms(bound: TimeBound, now: DateTime<Utc>) -> anyhow::Result<i64> {
    match bound {
        TimeBound::Today => Ok(midnight(next_day(now.date_naive())?)),
        TimeBound::Date { year, month, day } => {
            Ok(midnight(next_day(calendar_date(year, month, day)?)?))
        }
        TimeBound::Days(_) | TimeBound::Hours(_) => back(now, bound),
    }
}

fn midnight(date: NaiveDate) -> i64 {
    date.and_time(NaiveTime::MIN).and_utc().timestamp_millis()
}

fn calendar_date(year: i32, month: u32, day: u32) -> anyhow::Result<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month, day)
        .with_context(|| format!("{year}-{month:02}-{day:02} is not a calendar date"))
}

fn next_day(date: NaiveDate) -> anyhow::Result<NaiveDate> {
    date.succ_opt()
        .with_context(|| format!("date {date} has no next day"))
}

fn back(now: DateTime<Utc>, bound: TimeBound) -> anyhow::Result<i64> {
    let span = match bound {
        TimeBound::Days(days) => TimeDelta::try_days(days),
        TimeBound::Hours(hours) => TimeDelta::try_hours(hours),
        TimeBound::Today | TimeBound::Date { .. } => None,
    };
    span.and_then(|span| now.checked_sub_signed(span))
        .map(|at| at.timestamp_millis())
        .with_context(|| format!("span back from now is out of range: {bound:?}"))
}

pub(crate) fn filter(request: &Request, now: DateTime<Utc>) -> anyhow::Result<Filter> {
    Ok(Filter {
        since_ms: request
            .since
            .map(|bound| start_ms(bound, now))
            .transpose()?,
        until_ms: request.until.map(|bound| end_ms(bound, now)).transpose()?,
        session: request.session.clone(),
        model: request.model.clone(),
        provider: request.provider.clone(),
        account: request.account.clone(),
        lane: request.lane.clone(),
        outcome: request.outcome.clone(),
        purpose: request.purpose.clone(),
        tool: request.tool.clone(),
    })
}

/// True when every call row lacks this column, so the column's total is unknown, not zero.
fn all_unknown(totals: &Totals, unknown: u64) -> bool {
    totals.calls > 0 && unknown == totals.calls
}

fn count_cell(totals: &Totals, value: u64, unknown: u64) -> String {
    if all_unknown(totals, unknown) {
        "?".to_owned()
    } else {
        value.to_string()
    }
}

fn json_count(totals: &Totals, value: u64, unknown: u64) -> serde_json::Value {
    if all_unknown(totals, unknown) {
        serde_json::Value::Null
    } else {
        serde_json::json!(value)
    }
}

/// One cost split in dollars, `-` when the split holds no cost.
fn split_cell(nano: i64) -> String {
    if nano == 0 {
        "-".to_owned()
    } else {
        Cost(nano).to_string()
    }
}

/// The account use of the group as text, `-` when no account provider was used.
fn use_cell(totals: &Totals) -> String {
    if totals.account_use.is_empty() {
        "-".to_owned()
    } else {
        metrics::cost_split::account_use_summary(&totals.account_use)
    }
}

fn cost_source_word(mix: &CostSourceMix) -> &str {
    match mix {
        CostSourceMix::NonePriced => "unknown",
        CostSourceMix::One(word) => word,
        CostSourceMix::Mixed => "mixed",
    }
}

/// The share of prompt tokens the provider served from its cache, as a percentage: the reads over
/// every prompt token, the uncached input, the reads and the writes. `None` when no selected call
/// reported the prompt side, or when the prompt side sums to zero.
fn hit_rate(totals: &Totals) -> Option<f64> {
    let unknown = totals.unknown_input.max(totals.unknown_cache_read);
    if totals.calls == 0 || unknown == totals.calls {
        return None;
    }
    let prompt = totals.input + totals.cache_read + totals.cache_write;
    if prompt == 0 {
        return None;
    }
    Some(100.0 * totals.cache_read as f64 / prompt as f64)
}

fn hit_rate_cell(totals: &Totals) -> String {
    hit_rate(totals).map_or_else(|| "?".to_owned(), |rate| format!("{rate:.1}%"))
}

pub(crate) fn ms_cell(value: Option<u64>) -> String {
    value.map_or_else(|| "?".to_owned(), |ms| format!("{ms}ms"))
}

fn tok_cell(value: Option<f64>) -> String {
    value.map_or_else(|| "?".to_owned(), |rate| format!("{rate:.1}"))
}

fn unknown_counts(totals: &Totals) -> [(&'static str, u64); 6] {
    [
        ("input", totals.unknown_input),
        ("output", totals.unknown_output),
        ("cache_read", totals.unknown_cache_read),
        ("cache_write", totals.unknown_cache_write),
        ("reasoning", totals.unknown_reasoning),
        ("cost", totals.unknown_cost),
    ]
}

/// The one-line legend the text table prints above its rows.
const USAGE_LEGEND: &str = "paid: dollars paid per use. list: account use, what it would cost at list price, not added to paid. use: estimated share of the account's 5-hour/weekly limit, or tokens where no reading exists.";

/// The timing headers name the statistic the report computed.
fn measure_columns(timing: TimingStat) -> [(&'static str, bool); 16] {
    let (ttft, latency) = match timing {
        TimingStat::P50 => ("p50_ttft", "p50_latency"),
        TimingStat::Mean => ("mean_ttft", "mean_latency"),
    };
    [
        ("calls", true),
        ("ok", true),
        ("fail", true),
        ("input", true),
        ("output", true),
        ("cache_read", true),
        ("cache_write", true),
        ("hit_rate", true),
        ("reasoning", true),
        ("cost_source", false),
        ("paid", true),
        ("list", true),
        ("use", false),
        (ttft, true),
        (latency, true),
        ("tok_s", true),
    ]
}

fn measure_cells(totals: &Totals) -> Vec<String> {
    vec![
        totals.calls.to_string(),
        totals.ok.to_string(),
        totals.failed.to_string(),
        count_cell(totals, totals.input, totals.unknown_input),
        count_cell(totals, totals.output, totals.unknown_output),
        count_cell(totals, totals.cache_read, totals.unknown_cache_read),
        count_cell(totals, totals.cache_write, totals.unknown_cache_write),
        hit_rate_cell(totals),
        count_cell(totals, totals.reasoning, totals.unknown_reasoning),
        cost_source_word(&totals.cost_source).to_owned(),
        split_cell(totals.paid_cost_nano),
        split_cell(totals.list_cost_nano),
        use_cell(totals),
        ms_cell(totals.ttft_ms),
        ms_cell(totals.latency_ms),
        tok_cell(totals.tok_per_sec),
    ]
}

/// The text table: a header row, one row per group, then the total, then any unknown counts. A
/// session row carries the session's own facts after its key. Each line ends in a newline.
fn table_text<T: Table>(
    report: &Report,
    by: Option<GroupBy>,
    facts: &HashMap<String, SessionFacts>,
    names: &BTreeMap<String, String>,
) -> String {
    let totals = &report.totals;
    let session_rows = by == Some(GroupBy::Session);
    let mut columns: Vec<(&str, bool)> = Vec::new();
    if let Some(by) = by {
        columns.push((by.name(), false));
    }
    if session_rows {
        columns.push(("kind", false));
        columns.push(("messages", true));
        columns.push(("turns", true));
        columns.push(("tool_calls", true));
    }
    columns.extend(measure_columns(totals.timing));

    let mut rows: Vec<Vec<String>> = report
        .groups
        .iter()
        .map(|group| {
            let mut row = Vec::new();
            if by.is_some() {
                row.push(match (by, group.key.as_deref()) {
                    (Some(GroupBy::Account), Some(account)) => {
                        frank_archive::accounts::shown_account(names, account)
                    }
                    _ => group.key.clone().unwrap_or_else(|| "?".to_owned()),
                });
            }
            if session_rows {
                row.extend(session_cells(facts, group.key.as_deref()));
            }
            row.extend(measure_cells(&group.totals));
            row
        })
        .collect();
    let mut total_row = Vec::new();
    if by.is_some() {
        total_row.push("total".to_owned());
    }
    if session_rows {
        let keys: Vec<Option<&str>> = report
            .groups
            .iter()
            .map(|group| group.key.as_deref())
            .collect();
        total_row.push("?".to_owned());
        total_row.extend(session_total_cells(facts, &keys));
    }
    total_row.extend(measure_cells(totals));
    rows.push(total_row);

    let aligns: Vec<Align> = columns
        .iter()
        .map(|(_, right)| if *right { Align::Right } else { Align::Left })
        .collect();
    let header: Vec<String> = columns.iter().map(|(name, _)| (*name).to_owned()).collect();
    rows.insert(0, header);
    let mut text = String::new();
    text.push_str(USAGE_LEGEND);
    text.push('\n');
    for line in T::lines(&rows, &aligns) {
        text.push_str(&line);
        text.push('\n');
    }
    if let Some(footer) = unknown_footer(totals) {
        text.push_str(&footer);
        text.push('\n');
    }
    text
}

/// The `unknown:` footer, or `None` when every counter is zero. Each count is a number of calls. A call
/// that never got a reply reports no usage at all, so input, output and both cache counts are the same
/// number, and neighbouring counters with one number are named together instead of repeating it.
fn unknown_footer(totals: &Totals) -> Option<String> {
    let mut entries: Vec<(Vec<&str>, u64)> = Vec::new();
    for (name, count) in unknown_counts(totals) {
        if count == 0 {
            continue;
        }
        match entries.last_mut() {
            Some((names, last)) if *last == count => names.push(name),
            _ => entries.push((vec![name], count)),
        }
    }
    if entries.is_empty() {
        return None;
    }
    let entries: Vec<String> = entries
        .iter()
        .map(|(names, count)| format!("{} {count}", names.join("/")))
        .collect();
    Some(format!("unknown: {}", entries.join(", ")))
}

/// The four fact cells of one session row: its kind, messages, turns and tool calls, each `?` when
/// no source holds it.
fn session_cells(facts: &HashMap<String, SessionFacts>, key: Option<&str>) -> Vec<String> {
    let row = key
        .and_then(|key| facts.get(key))
        .copied()
        .unwrap_or_default();
    vec![
        row.kind.unwrap_or("?").to_owned(),
        fact_cell(row.messages),
        fact_cell(row.turns),
        fact_cell(row.tool_calls),
    ]
}

/// The three counted fact cells of the total row: the sum over the listed sessions, or `?` when none
/// of them holds the fact.
fn session_total_cells(
    facts: &HashMap<String, SessionFacts>,
    keys: &[Option<&str>],
) -> Vec<String> {
    let sum = |pick: fn(&SessionFacts) -> Option<u64>| {
        keys.iter()
            .flatten()
            .filter_map(|key| facts.get(*key).copied().and_then(|row| pick(&row)))
            .fold(None, |total: Option<u64>, value| {
                Some(total.unwrap_or(0) + value)
            })
            .map_or_else(|| "?".to_owned(), |total| total.to_string())
    };
    vec![
        sum(|row| row.messages),
        sum(|row| row.turns),
        sum(|row| row.tool_calls),
    ]
}

fn fact_cell(value: Option<u64>) -> String {
    value.map_or_else(|| "?".to_owned(), |value| value.to_string())
}

fn json_totals(totals: &Totals) -> serde_json::Value {
    let (cost_nano, cost_usd) = match totals.cost_source {
        CostSourceMix::NonePriced => (serde_json::Value::Null, serde_json::Value::Null),
        _ => (
            serde_json::json!(totals.cost_nano),
            serde_json::json!(Cost(totals.cost_nano).to_string()),
        ),
    };
    serde_json::json!({
        "calls": totals.calls,
        "ok": totals.ok,
        "fail": totals.failed,
        "input": json_count(totals, totals.input, totals.unknown_input),
        "output": json_count(totals, totals.output, totals.unknown_output),
        "cache_read": json_count(totals, totals.cache_read, totals.unknown_cache_read),
        "cache_write": json_count(totals, totals.cache_write, totals.unknown_cache_write),
        "hit_rate": serde_json::json!(hit_rate(totals)),
        "reasoning": json_count(totals, totals.reasoning, totals.unknown_reasoning),
        "cost_nano": cost_nano,
        "cost_usd": cost_usd,
        "cost_source": cost_source_word(&totals.cost_source),
        "paid_cost_nano": totals.paid_cost_nano,
        "paid_cost_usd": Cost(totals.paid_cost_nano).to_string(),
        "list_cost_nano": totals.list_cost_nano,
        "list_cost_usd": Cost(totals.list_cost_nano).to_string(),
        "account_tokens": totals.account_tokens,
        "account_use": totals.account_use,
        "ttft_ms": totals.ttft_ms,
        "latency_ms": totals.latency_ms,
        "timing": totals.timing.name(),
        "tok_per_sec": totals.tok_per_sec,
    })
}

fn json_unknown(totals: &Totals) -> serde_json::Value {
    unknown_counts(totals)
        .into_iter()
        .map(|(name, count)| (name.to_owned(), serde_json::json!(count)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// One session row's facts as the JSON report writes them, or `null` when the row carries none.
fn json_session(facts: &HashMap<String, SessionFacts>, key: Option<&str>) -> serde_json::Value {
    match key.and_then(|key| facts.get(key)) {
        Some(row) => serde_json::json!({
            "kind": row.kind,
            "messages": row.messages,
            "turns": row.turns,
            "tool_calls": row.tool_calls,
        }),
        None => serde_json::Value::Null,
    }
}

/// The `--json` report: an indent-less JSON object and a newline.
fn json_text(
    report: &Report,
    generated_at_ms: i64,
    facts: &HashMap<String, SessionFacts>,
    forecast: &serde_json::Value,
) -> String {
    let groups: Vec<serde_json::Value> = report
        .groups
        .iter()
        .map(|group| {
            serde_json::json!({
                "key": group.key,
                "totals": json_totals(&group.totals),
                "unknown": json_unknown(&group.totals),
                "session": json_session(facts, group.key.as_deref()),
            })
        })
        .collect();
    let value = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "source": report.source.name(),
        "generated_at_ms": generated_at_ms,
        "totals": json_totals(&report.totals),
        "groups": groups,
        "unknown": json_unknown(&report.totals),
        "forecast": forecast,
    });
    format!("{value}\n")
}
