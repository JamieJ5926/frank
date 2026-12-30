//! The Costs page: what is left of each allowance and, with `span`, what the calls cost over time and today's totals.
//! The reading is in `frank_panel_tabs::portal::costs`; this gives it the page's JSON.

use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_panel_tabs::portal::costs::{
    self, Allowance, Bar, Pace, ProjectFolder, ProjectSpan, ProjectTable, Share, Span, Sums,
    WindowKind,
};
use serde_json::{Value, json};

use super::{Ask, Portal, Refusal, Reply, Tab, shape};

pub const TAB: Tab = Tab {
    name: "costs",
    read: Some(read),
    acts: &[],
    rows: None,
    line: None,
    find: None,
    start: Some(start),
};

const POLL_MS: u64 = 250;
const DAY_TTL_SECS: u64 = 30;
const WEEK_TTL_SECS: u64 = 30;
const MONTH_TTL_SECS: u64 = 300;
const SPAN_TTL_SECS: u64 = 60;

/// How often the background thread checks whether a held project table is stale.
const POLL: Duration = Duration::from_millis(POLL_MS);
/// The project tables and how long each may be held before a refresh.
const PROJECT_SPANS: [(ProjectSpan, Duration); 3] = [
    (ProjectSpan::Day, Duration::from_secs(DAY_TTL_SECS)),
    (ProjectSpan::Week, Duration::from_secs(WEEK_TTL_SECS)),
    (ProjectSpan::Month, Duration::from_secs(MONTH_TTL_SECS)),
];
/// A project's paid money is shown while its table is younger than this many times what it may be held.
const PAID_TTLS: u32 = 2;
/// How long a computed span body may be held before a refresh.
const SPAN_TTL: Duration = Duration::from_secs(SPAN_TTL_SECS);

struct Held {
    table: Option<ProjectTable>,
    refreshed: Option<Instant>,
}

static PROJECT_CACHE: LazyLock<RwLock<[Held; 3]>> = LazyLock::new(|| {
    RwLock::new([
        Held {
            table: None,
            refreshed: None,
        },
        Held {
            table: None,
            refreshed: None,
        },
        Held {
            table: None,
            refreshed: None,
        },
    ])
});

struct HeldSpan {
    body: Option<Value>,
    refreshed: Option<Instant>,
}

static SPAN_CACHE: LazyLock<RwLock<[HeldSpan; 4]>> = LazyLock::new(|| {
    RwLock::new([
        HeldSpan {
            body: None,
            refreshed: None,
        },
        HeldSpan {
            body: None,
            refreshed: None,
        },
        HeldSpan {
            body: None,
            refreshed: None,
        },
        HeldSpan {
            body: None,
            refreshed: None,
        },
    ])
});

fn span_slot(span: Span) -> usize {
    match span {
        Span::Hour => 0,
        Span::HalfDay => 1,
        Span::Day => 2,
        Span::Week => 3,
    }
}

fn slot(span: ProjectSpan) -> usize {
    match span {
        ProjectSpan::Day => 0,
        ProjectSpan::Week => 1,
        ProjectSpan::Month => 2,
    }
}

fn project_folders<'a>(projects: &'a [shape::Project]) -> Vec<ProjectFolder<'a>> {
    projects
        .iter()
        .map(|project| ProjectFolder {
            key: &project.key,
            folder: &project.folder,
            folders: &project.folders,
        })
        .collect()
}

/// Starts the background thread that keeps the day and week project tables warm while a page is open.
pub fn start(portal: &Arc<Portal>) {
    let portal = Arc::clone(portal);
    thread::spawn(move || {
        loop {
            refresh_stale(&portal);
            thread::sleep(POLL);
        }
    });
}

/// The month is left to `project_table`: only the Costs page shows it.
fn refresh_stale(portal: &Portal) {
    if !portal.feed.watched() {
        return;
    }
    let stale: Vec<ProjectSpan> = {
        let cache = PROJECT_CACHE.read().unwrap_or_else(PoisonError::into_inner);
        PROJECT_SPANS
            .iter()
            .filter(|(span, every)| {
                *span != ProjectSpan::Month
                    && cache[slot(*span)]
                        .refreshed
                        .is_none_or(|at| at.elapsed() >= *every)
            })
            .map(|(span, _)| *span)
            .collect()
    };
    if stale.is_empty() {
        return;
    }
    let projects = shape::projects(portal);
    if projects.is_empty() {
        return;
    }
    let folders = project_folders(&projects);
    // A failed read leaves every table empty until its next refresh.
    let mut tables = costs::project_costs(&portal.agent_dir, &stale, &folders)
        .unwrap_or_default()
        .into_iter();
    let refreshed = Some(Instant::now());
    let mut hidden = false;
    {
        let mut cache = PROJECT_CACHE
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for span in stale {
            let (_, every) = PROJECT_SPANS[slot(span)];
            let held = &mut cache[slot(span)];
            hidden |= held
                .refreshed
                .is_none_or(|at| at.elapsed() >= every * PAID_TTLS);
            *held = Held {
                table: tables.next(),
                refreshed,
            };
        }
    }
    portal.changes.rows();
    // The open pages were read without this money: they read it again now.
    if hidden {
        portal.changes.touch("calls");
    }
}

fn current_range(span: ProjectSpan) -> (i64, i64) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    span.range(now_ms)
}

/// The held table of `span`, when it is of the current day, week or month and was refreshed within `ttls` times
/// what it may be held.
fn held_table(cache: &[Held; 3], span: ProjectSpan, ttls: u32) -> Option<&ProjectTable> {
    let held = &cache[slot(span)];
    let (_, every) = PROJECT_SPANS[slot(span)];
    held.refreshed.filter(|at| at.elapsed() < every * ttls)?;
    held.table
        .as_ref()
        .filter(|table| (table.from_ms, table.to_ms) == current_range(span))
}

/// What project `key` paid per use today, from the held day table; `None` until it is held and current. A project
/// with no calls today spent zero.
pub fn paid_today(key: &str) -> Option<i64> {
    let cache = PROJECT_CACHE.read().unwrap_or_else(PoisonError::into_inner);
    let table = held_table(&cache, ProjectSpan::Day, PAID_TTLS)?;
    Some(
        table
            .projects
            .get(&Some(key.to_owned()))
            .map_or(0, |cost| cost.share.paid_nano),
    )
}

/// `(paid today, list today, paid this week, list this week)` from the held day and week tables. A project with
/// no calls spent zero.
pub fn paid_week_parts(key: &str) -> Option<(i64, i64, i64, i64)> {
    let cache = PROJECT_CACHE.read().unwrap_or_else(PoisonError::into_inner);
    let day_table = held_table(&cache, ProjectSpan::Day, PAID_TTLS)?;
    let week_table = held_table(&cache, ProjectSpan::Week, PAID_TTLS)?;
    let day = day_table
        .projects
        .get(&Some(key.to_owned()))
        .map(|cost| &cost.share);
    let week = week_table
        .projects
        .get(&Some(key.to_owned()))
        .map(|cost| &cost.share);
    Some((
        day.map_or(0, |share| share.paid_nano),
        day.map_or(0, |share| share.list_nano),
        week.map_or(0, |share| share.paid_nano),
        week.map_or(0, |share| share.list_nano),
    ))
}

fn project_table(portal: &Portal, span: ProjectSpan) -> Result<ProjectTable, Refusal> {
    {
        let cache = PROJECT_CACHE.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(table) = held_table(&cache, span, 1) {
            return Ok(table.clone());
        }
    }
    let projects = shape::projects(portal);
    let folders = project_folders(&projects);
    let table = costs::project_costs(&portal.agent_dir, &[span], &folders)
        .map_err(unread)?
        .pop()
        .ok_or_else(|| unread("no table came back"))?;
    {
        let mut cache = PROJECT_CACHE
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let held = &mut cache[slot(span)];
        held.table = Some(table.clone());
        held.refreshed = Some(Instant::now());
    }
    Ok(table)
}

/// Without `span` or `projects` only the allowances, which is all Home needs and takes no walk over the calls.
fn read(portal: &Portal, ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let project_table = match ask.query.get("projects") {
        Some(projects_name) => {
            let project_span = ProjectSpan::from_name(projects_name).ok_or_else(|| {
                Refusal::Bad("The project table is for a day, a week or a month.".to_owned())
            })?;
            Some(project_table_json(&project_table(portal, project_span)?))
        }
        None => None,
    };
    if ask.query.get("span").is_none()
        && let Some(table) = project_table
    {
        return Ok(Reply::Json(json!({ "projects": table })));
    }
    let Some(name) = ask.query.get("span") else {
        let allowances = costs::allowances(&portal.agent_dir).map_err(unread)?;
        return Ok(Reply::Json(json!({
            "allowances": allowances.iter().map(allowance_json).collect::<Vec<_>>(),
        })));
    };
    let span = Span::from_name(name).ok_or_else(|| {
        Refusal::Bad("One bar can be an hour (hour), 12 hours (12h), a day or a week.".to_owned())
    })?;
    if let Some(mut body) = held_span(span) {
        if let Some(table) = project_table {
            body["projects"] = table;
        }
        return Ok(Reply::Json(body));
    }
    let projects = shape::projects(portal);
    let folders = project_folders(&projects);
    let read =
        costs::costs(&portal.agent_dir, span, &folders, ask.cancel.clone()).map_err(|error| {
        if ask.cancel.load(Ordering::Relaxed) {
            Refusal::Down("cancelled".to_owned())
        } else {
            unread(error)
        }
    })?;
    let mut body = span_body_json(name, &read);
    {
        let mut cache = SPAN_CACHE.write().unwrap_or_else(PoisonError::into_inner);
        cache[span_slot(span)].body = Some(body.clone());
        cache[span_slot(span)].refreshed = Some(Instant::now());
    }
    if let Some(table) = project_table {
        body["projects"] = table;
    }
    Ok(Reply::Json(body))
}

fn held_span(span: Span) -> Option<Value> {
    let cache = SPAN_CACHE.read().unwrap_or_else(PoisonError::into_inner);
    let held = &cache[span_slot(span)];
    if !held.refreshed.is_some_and(|at| at.elapsed() < SPAN_TTL) {
        return None;
    }
    held.body.clone()
}

fn span_body_json(name: &str, read: &costs::Costs) -> Value {
    let mut today = bar_json(&read.today);
    today["projects"] = read
        .projects
        .iter()
        .map(|(project, share)| {
            json!({
                "project": project,
                "calls": share.calls,
                "costNano": share.cost_nano,
                "paidNano": share.paid_nano,
                "listNano": share.list_nano,
            })
        })
        .collect();
    let providers = read
        .providers
        .iter()
        .map(|(provider, sums)| {
            json!({
                "provider": provider,
                "calls": sums.calls,
                "costNano": sums.cost_nano,
                "paidNano": sums.paid_nano,
                "listNano": sums.list_nano,
                "accountTokens": sums.account_tokens,
                "accountUse": sums.account_use,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "span": name,
        "bars": read.bars.iter().map(bar_json).collect::<Vec<_>>(),
        "today": today,
        "providers": providers,
    })
}

fn project_table_json(table: &ProjectTable) -> Value {
    let mut entries: Vec<_> = table.projects.iter().collect();
    entries.sort_by(|(one_key, one), (two_key, two)| match (one_key, two_key) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(_), Some(_)) => two
            .share
            .paid_nano
            .cmp(&one.share.paid_nano)
            .then(two.share.list_nano.cmp(&one.share.list_nano))
            .then(two.share.calls.cmp(&one.share.calls)),
    });
    let rows = entries
        .into_iter()
        .map(|(key, cost)| {
            let roles: Vec<Value> = cost
                .roles
                .iter()
                .map(|(name, share)| {
                    let mut row = share_json(share);
                    row["role"] = json!(name);
                    row
                })
                .collect();
            let models: Vec<Value> = cost
                .models
                .iter()
                .map(|(name, share)| {
                    let mut row = share_json(share);
                    row["model"] = json!(name);
                    row
                })
                .collect();
            let mut row = share_json(&cost.share);
            row["project"] = json!(key);
            row["jobs"] = json!(cost.jobs);
            row["finished"] = json!(cost.finished);
            row["costPerFinishedPaidNano"] =
                json!((cost.finished > 0).then(|| cost.share.paid_nano / cost.finished as i64));
            row["roles"] = json!(roles);
            row["models"] = json!(models);
            row
        })
        .collect::<Vec<_>>();
    json!({
        "span": table.span.name(),
        "from": table.from_ms,
        "to": table.to_ms,
        "total": share_json(&table.total),
        "rows": rows,
    })
}

fn share_json(share: &Share) -> Value {
    json!({
        "calls": share.calls,
        "costNano": share.cost_nano,
        "paidNano": share.paid_nano,
        "listNano": share.list_nano,
        "tokens": share.tokens,
        "accountTokens": share.account_tokens,
    })
}

fn unread(error: impl std::fmt::Display) -> Refusal {
    Refusal::Down(format!("Frank could not read what it has spent: {error:#}"))
}

/// A bar with its total and its models. With no calls the total is `null`: there are no numbers, which is not zero.
fn bar_json(bar: &Bar) -> Value {
    json!({
        "from": bar.from_ms,
        "to": bar.to_ms,
        "total": (bar.total.calls > 0).then(|| sums_json(&bar.total)),
        "models": bar
            .models
            .iter()
            .map(|(model, sums)| {
                let mut row = sums_json(sums);
                row["model"] = json!(model);
                row
            })
            .collect::<Vec<_>>(),
    })
}

/// `costNano` is billionths of a US dollar, whole as Frank stores it, and `null` when no call has a price. `paidNano`
/// is the paid-per-use money and `listNano` the account providers' list price: never added together. `accountUse` is
/// each account's estimated use, an empty array when none.
fn sums_json(sums: &Sums) -> Value {
    json!({
        "calls": sums.calls,
        "costNano": sums.cost_nano,
        "sent": sums.sent,
        "written": sums.written,
        "reused": sums.reused,
        "saved": sums.saved,
        "paidNano": sums.paid_nano,
        "listNano": sums.list_nano,
        "accountTokens": sums.account_tokens,
        "accountUse": sums.account_use,
    })
}

fn allowance_json(allowance: &Allowance) -> Value {
    json!({
        "name": allowance.name,
        "provider": allowance.provider,
        "disabledUntil": allowance.disabled_until_ms,
        "windows": allowance
            .windows
            .iter()
            .map(|window| {
                json!({
                    "name": window.name,
                    "kind": match window.kind {
                        WindowKind::Short => "short",
                        WindowKind::Week => "week",
                        WindowKind::Month => "month",
                        WindowKind::Other => "other",
                    },
                    "left": window.left,
                    "known": window.left.is_some(),
                    "asOf": window.as_of_ms,
                    "pace": match window.pace {
                        Pace::UsedUp => "usedUp",
                        Pace::RunsOut => "runsOut",
                        Pace::Enough => "enough",
                        Pace::Early => "early",
                    },
                    "runsOut": window.runs_out_ms,
                    "startsAgain": window.starts_again_ms,
                })
            })
            .collect::<Vec<_>>(),
    })
}
