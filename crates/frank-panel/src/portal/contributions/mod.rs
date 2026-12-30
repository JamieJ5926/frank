//! The contribution queue. Requests only see published snapshots; the worker owns all I/O.
mod github;
mod local;
mod owner;

use super::shape::Project;
use super::{Ask, Hit, Portal, Refusal, Reply, Tab};
use github::{Remote, Snapshot, ms};
use local::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TAB: Tab = Tab {
    name: "contributions",
    read: Some(read),
    acts: &[],
    rows: None,
    line: Some(line),
    find: Some(|_, query| find(query)),
    start: Some(start),
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub you: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<u64>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default, Clone)]
struct Listed {
    key: String,
    name: String,
    listed_at: u64,
    last_view: Option<u64>,
    canonical: Option<PathBuf>,
    scanned: Option<u64>,
    stale: bool,
}

#[derive(Default, Clone)]
struct Entry {
    remote: Option<Remote>,
    discovered: Option<u64>,
    attempt: Option<u64>,
    checking: bool,
    page: Option<Arc<Page>>,
    error: Option<&'static str>,
}

struct Page {
    info: ProjectInfo,
    list: Value,
    drafts: BTreeMap<u64, String>,
}

#[derive(Default)]
struct Hub {
    listed: BTreeMap<String, Listed>,
    entries: BTreeMap<PathBuf, Entry>,
    log: github::Log,
}

fn hub() -> MutexGuard<'static, Hub> {
    static HUB: LazyLock<Mutex<Hub>> = LazyLock::new(Mutex::default);
    HUB.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Called with the complete project table. Canonicalization belongs to the worker too.
pub fn classify(_portal: &Portal, projects: &mut [Project]) {
    let mut held = hub();
    let at = now();
    let mut listed = BTreeMap::new();
    for project in projects {
        let mut row = held.listed.remove(&project.folder).unwrap_or_default();
        row.key.clone_from(&project.key);
        row.name.clone_from(&project.name);
        row.listed_at = at;
        project.kind = None;
        project.contribution = None;
        if !row.stale {
            if let Some(entry) = row
                .canonical
                .as_ref()
                .and_then(|path| held.entries.get(path))
            {
                if let Some(page) = &entry.page {
                    if page.info.state == "contributions" {
                        project.kind = Some(page.info.state.clone());
                        project.contribution = Some(page.info.clone());
                    }
                } else if let Some(remote) = entry.remote.as_ref().filter(|_| entry.error.is_none()) {
                    project.contribution = Some(ProjectInfo {
                        state: "checking".into(),
                        upstream: Some(remote.upstream.clone()),
                        fork: Some(remote.fork.clone()),
                        ..ProjectInfo::default()
                    });
                }
            }
        }
        listed.insert(project.folder.clone(), row);
    }
    held.listed = listed;
}

pub fn line(_portal: &Portal, project: &Project) -> String {
    match &project.contribution {
        Some(info) => match (info.open, info.you) {
            (Some(open), Some(you)) => format!("{open} open · {you} for you"),
            _ => "Checking".into(),
        },
        None => String::new(),
    }
}

fn empty() -> Value {
    json!({"checkedAt":null,"incomplete":[],"counts":{"open":null,"prepared":null,"merged":null,"closed":null},
        "mergedMedianHours":null,"mergedWithTimes":null,"open":null,"prepared":null,"merged":null,"closed":null,
        "next":null,"nextCheckedAt":null,"local":{"folderReadAt":null,"statusAt":null,"preparedAt":null,"issuesAt":null,"missing":[]}})
}

pub fn read(portal: &Portal, ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let key = ask
        .project
        .ok_or_else(|| Refusal::Bad("The request names no project.".into()))?;
    let number = ask
        .id
        .map(|id| {
            id.parse::<u64>()
                .map_err(|_| Refusal::Bad("Name a pull request by number.".into()))
        })
        .transpose()?;
    let (entry, log) = {
        let mut held = hub();
        let row = held
            .listed
            .values_mut()
            .find(|row| row.key == key)
            .ok_or_else(|| {
                Refusal::Missing("This project is not a contributions project.".into())
            })?;
        row.last_view = Some(now());
        let path = if row.stale { None } else { row.canonical.clone() };
        let entry = path
            .and_then(|p| held.entries.get(&p).cloned())
            .unwrap_or_default();
        (entry, held.log.report(portal))
    };
    let mut list = entry
        .page
        .as_ref()
        .map_or_else(empty, |page| page.list.clone());
    let candidate = entry.remote.as_ref();
    let state = entry.page.as_ref().map_or_else(
        || {
            if entry.checking || candidate.is_some() {
                "checking"
            } else if entry.discovered.is_some() {
                "normal"
            } else {
                "unknown"
            }
        },
        |page| page.info.state.as_str(),
    );
    list["state"] = json!(state);
    list["project"] = json!(key);
    list["upstream"] = json!(candidate.map(|r| &r.upstream));
    list["fork"] = json!(candidate.map(|r| &r.fork));
    list["attemptAt"] = json!(entry.attempt);
    list["checking"] = json!(entry.checking);
    list["github"] = log;
    if let Some(error) = entry.error {
        if let Some(notes) = list["incomplete"].as_array_mut() {
            notes.push(json!(error));
            if entry.page.is_some() {
                notes.push(json!(
                    "GitHub could not be read; showing data from an earlier check"
                ));
            }
        }
    }
    if let Some(n) = number {
        // A draft is only as fresh as the snapshot it came from: carry that age and any gap with it.
        let mut detail = entry
            .page
            .as_ref()
            .and_then(|page| page.detail(n))
            .ok_or_else(|| Refusal::Missing("Frank has no such pull request.".into()))?;
        for field in ["state", "checkedAt", "attemptAt", "checking", "incomplete"] {
            detail[field] = list[field].clone();
        }
        return Ok(Reply::Json(detail));
    }
    Ok(Reply::Json(list))
}

fn rows<'a>(list: &'a Value, kind: &str) -> impl Iterator<Item = &'a Value> {
    list[kind].as_array().into_iter().flatten()
}

impl Page {
    fn detail(&self, number: u64) -> Option<Value> {
        for kind in ["open", "merged", "closed"] {
            let Some(pr) = rows(&self.list, kind).find(|pr| pr["number"] == number) else {
                continue;
            };
            let mut detail = pr.clone();
            let mut prepared = rows(&self.list, "prepared")
                .find(|p| p["number"] == number)
                .cloned()
                .unwrap_or_default();
            if !prepared.is_null() {
                prepared["draft"] = json!(self.drafts.get(&number));
            }
            detail["kind"] = json!(kind);
            detail["branch"] = prepared["branch"].clone();
            detail["prepared"] = prepared;
            for key in [
                "publishedHead",
                "localHead",
                "compareUrl",
                "who",
                "why",
                "notes",
                "checks",
                "checkNote",
                "conflict",
                "evidence",
                "mergedAt",
                "hours",
            ] {
                if detail.get(key).is_none() {
                    detail[key] = Value::Null;
                }
            }
            return Some(detail);
        }
        None
    }

    fn build(remote: &Remote, user: &str, snapshot: &Snapshot, local: Local) -> Self {
        let mut open = Vec::new();
        let mut prepared = Vec::new();
        let mut merged = Vec::new();
        let mut closed = Vec::new();
        let mut hours = Vec::new();
        let mut notes = snapshot.notes.clone();
        let mut seen = std::collections::BTreeSet::new();
        for pr in snapshot.details.iter().chain(&snapshot.prs) {
            let Some(number) = pr["number"].as_u64() else {
                continue;
            };
            if !seen.insert(number) {
                continue;
            }
            if pr["state"] == "OPEN" {
                let summary = local
                    .prepared
                    .get(&number)
                    .map(|p| p.summary(pr))
                    .unwrap_or_default();
                open.push(owner::open(user, pr, &summary));
                if !summary.is_null() {
                    prepared.push(summary);
                }
                continue;
            }
            let created = ms(&pr["createdAt"]);
            let mut item = json!({"number":number,"title":pr["title"],"url":pr["url"],"createdAt":created,"publishedHead":pr["headRefOid"]});
            if pr["state"] == "MERGED" || !pr["mergedAt"].is_null() {
                let at = ms(&pr["mergedAt"]);
                let elapsed = at
                    .zip(created)
                    .and_then(|(a, b)| a.checked_sub(b))
                    .map(|d| d as f64 / github::HOUR as f64);
                hours.extend(elapsed);
                item["hours"] = json!(elapsed);
                item["mergedAt"] = json!(at);
                merged.push(item);
            } else {
                item["closedAt"] = json!(ms(&pr["closedAt"]));
                closed.push(item);
            }
        }
        merged.sort_by(|a, b| b["mergedAt"].as_u64().unwrap_or(0).cmp(&a["mergedAt"].as_u64().unwrap_or(0)));
        closed.sort_by(|a, b| b["closedAt"].as_u64().unwrap_or(0).cmp(&a["closedAt"].as_u64().unwrap_or(0)));
        if open.iter().any(|pr| pr["incomplete"] == true) {
            notes.push("Some pull request details are incomplete".into());
        }
        hours.sort_by(f64::total_cmp);
        let median = (!hours.is_empty())
            .then(|| (hours[(hours.len() - 1) / 2] + hours[hours.len() / 2]) / 2.0);
        let info = ProjectInfo {
            state: if snapshot.prs.is_empty() {
                "normal"
            } else {
                "contributions"
            }
            .into(),
            upstream: Some(remote.upstream.clone()),
            fork: Some(remote.fork.clone()),
            checked_at: snapshot.checked,
            open: Some(open.len() as u64),
            you: Some(open.iter().filter(|p| p["who"] == "you").count() as u64),
        };
        if local.unknown_prepared {
            notes.push("Prepared updates are unknown: the project folder has no status.md or prepared/".into());
        }
        let drafts = local.drafts();
        let (prepared_count, prepared_list) = if local.unknown_prepared {
            (Value::Null, Value::Null)
        } else {
            (json!(prepared.len()), json!(prepared))
        };
        let list = json!({"checkedAt":snapshot.checked,"incomplete":notes,
            "counts":{"open":open.len(),"prepared":prepared_count,"merged":merged.len(),"closed":closed.len()},
            "mergedMedianHours":median,"mergedWithTimes":hours.len(),"open":open,"prepared":prepared_list,"merged":merged,"closed":closed,
            "next":snapshot.next,"nextCheckedAt":snapshot.next_checked,"local":local.report});
        Self {
            info,
            list,
            drafts,
        }
    }
}

pub fn find(query: &str) -> Vec<Hit> {
    let words: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let pages: Vec<_> = {
        let held = hub();
        held.listed
            .values()
            .filter_map(|row| {
                if row.stale {
                    return None;
                }
                let page = held.entries.get(row.canonical.as_ref()?)?.page.clone()?;
                Some((row.key.clone(), row.name.clone(), page))
            })
            .collect()
    };
    let mut hits = Vec::new();
    for (key, name, page) in pages {
        for kind in ["open", "merged", "closed"] {
            for pr in rows(&page.list, kind) {
                let label = match pr["who"].as_str() {
                    Some("you") => "You",
                    Some("us") => "Us",
                    Some("maintainer") => "Maintainer",
                    Some(_) => "Checking",
                    None if kind == "merged" => "Merged",
                    None => "Closed",
                };
                let n = &pr["number"];
                let title = format!("#{n} {}", pr["title"].as_str().unwrap_or_default());
                let mut sub = format!("{name} · {label}");
                if let Some(why) = pr["why"].as_str() {
                    sub.push_str(" · ");
                    sub.push_str(why);
                }
                let text = format!("{title} {sub}").to_lowercase();
                if words.iter().all(|word| text.contains(word.as_str())) {
                    hits.push(Hit {
                        kind: "contribution",
                        title,
                        sub,
                        link: format!("#project/{key}/contributions/{n}"),
                    });
                }
            }
        }
    }
    hits
}

#[derive(Default)]
struct Sweep {
    attempt: Option<u64>,
    error: Option<&'static str>,
    snapshot: Snapshot,
}

/// One worker serializes requests. A shared upstream has one sweep, but each folder has its own drafts.
const TICK_SECS: u64 = 1;

pub fn start(portal: &Arc<Portal>) {
    let portal = Arc::downgrade(portal);
    thread::spawn(move || {
        let mut login = None;
        let mut sweeps = BTreeMap::new();
        while let Some(portal) = portal.upgrade() {
            let folders: Vec<_> = hub().listed.keys().cloned().collect();
            for folder in folders {
                refresh(&portal, &folder, &mut login, &mut sweeps);
            }
            thread::sleep(Duration::from_secs(TICK_SECS));
        }
    });
}

fn refresh(
    portal: &Portal,
    folder: &str,
    login: &mut Option<String>,
    sweeps: &mut BTreeMap<String, Sweep>,
) {
    let panel = &portal.settings.panel;
    let interval = panel.contributions_refresh_secs * 1000;
    let visible = panel.contributions_visible_secs * 1000;
    let (cached, discover, viewed) = {
        let held = hub();
        let Some(row) = held.listed.get(folder) else {
            return;
        };
        let viewed = row
            .last_view
            .is_some_and(|at| now().saturating_sub(at) <= visible);
        let known = row
            .canonical
            .as_ref()
            .and_then(|path| held.entries.get(path));
        // This folder's last scan of its own path counts even when the canonical checkout is shared
        // with another listed folder, so a failing alias is retried once per interval, not every pass.
        let refreshed = known
            .and_then(|entry| entry.discovered)
            .unwrap_or(0)
            .max(row.scanned.unwrap_or(0));
        let discover = refreshed == 0 || row.listed_at.saturating_sub(refreshed) >= interval;
        if (!discover && !viewed) || (row.stale && !discover) {
            return;
        }
        (row.canonical.clone(), discover, viewed)
    };
    let path = match cached {
        Some(path) if !discover => path,
        _ => match Path::new(folder).canonicalize() {
            Ok(path) => path,
            Err(_) => return,
        },
    };
    let mut entry = hub().entries.get(&path).cloned().unwrap_or_default();
    if discover {
        // A scan that could not run (git missing, timed out) says nothing about the folder: keep the last result.
        let Some(remote) = github::discover(&path) else {
            let mut held = hub();
            let Some(row) = held.listed.get_mut(folder) else {
                return;
            };
            row.scanned = Some(now());
            if let Some(keep) = row.canonical.as_deref() {
                if keep != path {
                    // The folder now points somewhere else and the scan failed: leave the shared
                    // checkout's own discovery due for every path that lists it, and do not serve
                    // the old checkout's cached data as this folder's until a scan succeeds.
                    row.stale = true;
                    return;
                }
                row.stale = false;
            } else {
                row.canonical = Some(path.clone());
            }
            held.entries.entry(path).or_default().discovered = Some(now());
            return;
        };
        let changed = entry.remote != remote;
        if changed {
            entry = Entry {
                remote,
                ..Entry::default()
            };
        }
        entry.discovered = Some(now());
        let mut held = hub();
        let Some(row) = held.listed.get_mut(folder) else {
            return;
        };
        row.canonical = Some(path.clone());
        row.stale = false;
        held.entries.insert(path.clone(), entry.clone());
        drop(held);
        if changed {
            portal.changes.touch("projects");
        }
    }
    let Some(remote) = entry.remote.clone() else {
        return;
    };
    // Only a view (or a page checking on an open project, which asks for this data) starts a read; an idle panel reads nothing.
    let allowed = viewed;
    if !allowed
        || entry
            .attempt
            .is_some_and(|at| now().saturating_sub(at) < interval)
    {
        return;
    }
    let sweep = sweeps
        .entry(remote.upstream.to_ascii_lowercase())
        .or_default();
    let due = sweep
        .attempt
        .is_none_or(|at| now().saturating_sub(at) >= interval);
    if due {
        sweep.attempt = Some(now());
    }
    entry.attempt = sweep.attempt;
    entry.checking = true;
    hub().entries.insert(path.clone(), entry.clone());
    let local = Local::read(&path);
    if due {
        sweep.error = sweep
            .snapshot
            .refresh(portal, &remote.upstream, login, &local)
            .err();
    }
    if sweep.snapshot.checked.is_some() && (sweep.error.is_none() || entry.page.is_none()) {
        entry.page = Some(Arc::new(Page::build(
            &remote,
            login.as_deref().unwrap_or_default(),
            &sweep.snapshot,
            local,
        )));
    }
    entry.error = sweep.error;
    entry.checking = false;
    hub().entries.insert(path, entry);
    portal.changes.touch("contributions");
    portal.changes.touch("projects");
}
