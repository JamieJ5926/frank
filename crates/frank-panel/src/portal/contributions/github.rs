//! Only the contributions worker runs commands. None of these commands changes a repository.
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{Portal, hub, local::Local, now};
use serde_json::{Value, json};

pub(super) const HOUR: u64 = 3_600_000;
const CAP: &str = "GitHub hourly request limit reached";
const FAILED: &str = "GitHub could not be read";
type Result<T> = std::result::Result<T, &'static str>;

fn output(command: &mut Command, seconds: u64) -> std::result::Result<Option<String>, ()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ())?;
    let mut pipe = child.stdout.take().ok_or(())?;
    let reader = thread::spawn(move || {
        let mut text = String::new();
        pipe.read_to_string(&mut text).ok().map(|_| text)
    });
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return match reader.join() {
                    Ok(Some(text)) => Ok(Some(text)),
                    _ => Err(()),
                };
            }
            Ok(Some(_)) => return Ok(None),
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(POLL_STEP_MS))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(());
            }
        }
    }
}

const POLL_STEP_MS: u64 = 10;

#[derive(Clone, PartialEq)]
pub(super) struct Remote {
    pub upstream: String,
    pub fork: String,
}

fn github(url: &str) -> Option<&str> {
    let path = if let Some(rest) = url.strip_prefix("git@") {
        rest.strip_prefix("github.com:")
    } else {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("ssh://"))?;
        let rest = rest.strip_prefix("git@").unwrap_or(rest);
        rest.strip_prefix("github.com/")
    }?
    .trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    [owner, repo]
        .iter()
        .all(|part| {
            !part.is_empty()
                && !part.starts_with(['-', '.'])
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
        .then_some(path)
}

fn owner(repo: &str) -> &str {
    repo.split('/').next().unwrap_or_default()
}

/// `Err(())` when git could not answer (missing, timed out, failed); `Ok(None)` when it answered that
/// the directory has no upstream from another owner.
fn scan(dir: &Path) -> std::result::Result<Option<Remote>, ()> {
    // A folder counts only when git names it as the top of its own work tree, so a subfolder of
    // another checkout never lends its remotes.
    let top = output(
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--show-toplevel"])
            .env("GIT_OPTIONAL_LOCKS", "0"),
        3,
    )?;
    let Some(top) = top else {
        return Ok(None);
    };
    if fs::canonicalize(top.trim()).ok() != fs::canonicalize(dir).ok() {
        return Ok(None);
    }
    let text = output(
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["remote", "-v"])
            .env("GIT_OPTIONAL_LOCKS", "0"),
        3,
    )?
    .ok_or(())?;
    let remotes: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (name, url) = (parts.next()?, parts.next()?);
            (parts.next()? == "(fetch)").then_some((name, github(url)))
        })
        .collect();
    let Some(fork) = remotes.iter().find(|r| r.0 == "origin").and_then(|r| r.1) else {
        return Ok(None);
    };
    let different = |repo: &str| !owner(repo).eq_ignore_ascii_case(owner(fork));
    let upstream = match remotes.iter().find(|r| r.0 == "upstream") {
        Some(r) => match r.1.filter(|s| different(s)) {
            Some(found) => found,
            None => return Ok(None),
        },
        None => match remotes.iter().filter_map(|r| r.1).find(|s| different(s)) {
            Some(found) => found,
            None => return Ok(None),
        },
    };
    Ok(Some(Remote {
        upstream: upstream.into(),
        fork: fork.into(),
    }))
}

/// Outer `None`: git could not be asked. `Some(Some(remote))`: a candidate. `Some(None)`: no upstream from another owner.
pub(super) fn discover(folder: &Path) -> Option<Option<Remote>> {
    match scan(folder) {
        Ok(Some(remote)) => return Some(Some(remote)),
        Err(()) => return None,
        Ok(None) => {}
    }
    let children = fs::read_dir(folder).ok()?;
    let mut failed = false;
    for child in children.flatten() {
        if !child.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        match scan(&child.path()) {
            Ok(Some(remote)) => return Some(Some(remote)),
            Err(()) => failed = true,
            Ok(None) => {}
        }
    }
    if failed { None } else { Some(None) }
}

#[derive(Default)]
pub(super) struct Log {
    calls: VecDeque<Value>,
    last: Option<u64>,
    remaining: Option<u64>,
    reset: Option<u64>,
}

impl Log {
    fn prune(&mut self, at: u64) {
        while self
            .calls
            .front()
            .is_some_and(|c| at.saturating_sub(c["at"].as_u64().unwrap_or_default()) >= HOUR)
        {
            self.calls.pop_front();
        }
    }

    pub fn report(&mut self, portal: &Portal) -> Value {
        self.prune(now());
        let panel = &portal.settings.panel;
        json!({"requestsLastHour": self.calls.len(), "hourlyCap": panel.contributions_requests_per_hour,
            "refreshSecs": panel.contributions_refresh_secs, "lastRequestAt": self.last,
            "rateRemaining": self.remaining, "rateResetAt": self.reset, "calls": self.calls})
    }
}

struct Client<'a> {
    portal: &'a Portal,
    repo: &'a str,
}

impl Client<'_> {
    fn call(&self, what: &str, args: &[&str]) -> Result<Value> {
        let at = now();
        let mut row = json!({"at": at, "what": what, "ok": false, "cost": null, "write": false, "repo": self.repo, "detail": "read query"});
        {
            let log = &mut hub().log;
            log.prune(at);
            if log.calls.len() as u64 >= self.portal.settings.panel.contributions_requests_per_hour
            {
                return Err(CAP);
            }
            log.last = Some(at);
            log.calls.push_back(row.clone());
        }
        let value = output(
            Command::new("gh")
                .args(args)
                .env("GH_PROMPT_DISABLED", "1"),
            30,
        )
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_default();
        let rate = &value["data"]["rateLimit"];
        row["cost"] = rate["cost"].clone();
        let ok = value["errors"].is_null()
            && match what {
                "user" => value["login"].is_string(),
                "prs" | "pr-open" => value["data"]["search"]["nodes"].is_array(),
                _ => value.is_array(),
            };
        row["ok"] = json!(ok);
        {
            let log = &mut hub().log;
            if !rate.is_null() {
                log.remaining = rate["remaining"].as_u64();
                log.reset = ms(&rate["resetAt"]);
            }
            if let Some(last) = log.calls.back_mut() {
                *last = row.clone();
            }
        }
        let path = self.portal.store.join("contributions-calls.jsonl");
        if OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| writeln!(f, "{row}"))
            .is_err()
        {
            eprintln!("Could not append the contributions read log");
        }
        ok.then_some(value).ok_or(FAILED)
    }

    fn search(&self, login: &str, open: bool, notes: &mut Vec<String>) -> Result<Vec<Value>> {
        let details = if open { DETAILS } else { "" };
        let query = format!(
            "query=query($q:String!, $cursor:String) {{ search(type:ISSUE, query:$q, first:100, after:$cursor) {{ pageInfo {{hasNextPage endCursor}} nodes {{ ... on PullRequest {{ number title url state createdAt updatedAt mergedAt closedAt isDraft headRefOid baseRefOid mergeable reviewDecision repository {{ url }} {details} }} }} }} rateLimit {{ cost remaining resetAt }} }}"
        );
        let filter = if open { "is:open " } else { "" };
        let q = format!("q=repo:{} is:pr {filter}author:{login}", self.repo);
        let mut cursor = String::new();
        let mut rows = Vec::new();
        for _ in 0..3 {
            let mut args = vec!["api", "graphql", "-f", &query, "-f", &q];
            if !cursor.is_empty() {
                args.extend(["-f", cursor.as_str()]);
            }
            let response = self.call(if open { "pr-open" } else { "prs" }, &args)?;
            let search = &response["data"]["search"];
            for node in search["nodes"].as_array().ok_or(FAILED)? {
                if !node["number"].is_u64()
                    || !matches!(node["state"].as_str(), Some("OPEN" | "MERGED" | "CLOSED"))
                {
                    return Err(FAILED);
                }
                rows.push(node.clone());
            }
            let page = &search["pageInfo"];
            if !page["hasNextPage"].as_bool().ok_or(FAILED)? {
                return Ok(rows);
            }
            cursor = format!("cursor={}", page["endCursor"].as_str().ok_or(FAILED)?);
        }
        notes.push("GitHub has more pull requests than shown".into());
        Ok(rows)
    }

    fn next(&self, local: &Local) -> Result<Value> {
        let issues = self.call("issues", &["issue", "list", "-R", self.repo, "--state", "open", "--label", "bug", "--limit", "40", "--json", "number,title,assignees,closedByPullRequestsReferences,labels,url,createdAt,updatedAt"])?;
        let mut choices: Vec<_> = issues
            .as_array()
            .ok_or(FAILED)?
            .iter()
            .filter(|i| {
                i["number"].is_u64()
                    && ["assignees", "closedByPullRequestsReferences"]
                        .iter()
                        .all(|k| i[*k].as_array().is_some_and(Vec::is_empty))
            })
            .collect();
        let observed = |i: &Value| {
            local
                .observed
                .contains(&i["number"].as_u64().unwrap_or_default())
        };
        choices.sort_by_key(|i| {
            (
                !observed(i),
                priority(i),
                std::cmp::Reverse(ms(&i["updatedAt"])),
            )
        });
        let pick = |issue: &Value, caveat: &str| {
            let mut reason = vec![if observed(issue) {
                "Observed bug"
            } else {
                "Bug"
            }];
            if priority(issue) == 0 {
                reason.push("high priority");
            }
            reason.push("unassigned");
            json!({"number":issue["number"], "title":issue["title"], "url":issue["url"], "reason":reason.join(" · "),
                "caveat":caveat, "checkedAt":now()})
        };
        // Two body checks cost at most two of the sweep's calls. A third candidate goes out unchecked,
        // with the overlap caveat, rather than reporting that nothing qualifies.
        let mut choices = choices.into_iter();
        let mut checked = 0;
        while let Some(issue) = choices.next() {
            if checked == 2 {
                return Ok(pick(issue, "Check for overlap"));
            }
            checked += 1;
            let search = format!("{} in:body", issue["number"]);
            let matches = self.call(
                "issue-pr-check",
                &[
                    "pr",
                    "list",
                    "-R",
                    self.repo,
                    "--state",
                    "all",
                    "--search",
                    &search,
                    "--json",
                    "number,state",
                ],
            )?;
            let prs = matches.as_array().ok_or(FAILED)?;
            if prs
                .iter()
                .any(|pr| !matches!(pr["state"].as_str(), Some("MERGED" | "CLOSED")))
            {
                continue;
            }
            let caveat = if prs.len() >= 30 {
                "Check for overlap"
            } else {
                "No closing pull request found; a branch may still exist"
            };
            return Ok(pick(issue, caveat));
        }
        Ok(Value::Null)
    }
}

fn priority(issue: &Value) -> u8 {
    issue["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|label| match label["name"].as_str() {
            Some("prio:p0" | "prio:p1") => 0,
            Some("prio:p2") => 1,
            Some("prio:p3") => 2,
            _ => 3,
        })
        .min()
        .unwrap_or(3)
}

const DETAILS: &str = "
    comments(last:5) { pageInfo {hasPreviousPage} nodes {author {__typename login} body createdAt url} }
    reviews(last:5) { pageInfo {hasPreviousPage} nodes {author {__typename login} body submittedAt url state} }
    reviewThreads(first:10) { pageInfo {hasNextPage} nodes {isResolved comments(last:5) {pageInfo {hasPreviousPage} nodes {author {__typename login} body createdAt url}}} }
    commits(last:1) { nodes { commit { statusCheckRollup { state contexts(first:100) { pageInfo {hasNextPage} nodes {
        ... on CheckRun { name status conclusion } ... on StatusContext { context state }
    } } } } } }";

#[derive(Default)]
pub(super) struct Snapshot {
    pub prs: Vec<Value>,
    pub details: Vec<Value>,
    pub notes: Vec<String>,
    pub checked: Option<u64>,
    pub next: Value,
    pub next_checked: Option<u64>,
    next_attempt: Option<u64>,
    next_error: Option<&'static str>,
}

impl Snapshot {
    pub fn refresh(
        &mut self,
        portal: &Portal,
        repo: &str,
        login: &mut Option<String>,
        local: &Local,
    ) -> Result<()> {
        let client = Client { portal, repo };
        if login.is_none() {
            *login = client.call("user", &["api", "user"])?["login"]
                .as_str()
                .map(str::to_owned);
        }
        let user = login.as_deref().ok_or(FAILED)?;
        let mut notes = Vec::new();
        let prs = if owner(repo).eq_ignore_ascii_case(user) {
            Vec::new()
        } else {
            client.search(user, false, &mut notes)?
        };
        let details = if !prs.is_empty() {
            client.search(user, true, &mut notes)?
        } else {
            Vec::new()
        };
        self.checked = Some(now());
        self.prs = prs;
        self.details = details;
        if !self.prs.is_empty()
            && self
                .next_attempt
                .is_none_or(|at| now().saturating_sub(at) >= HOUR)
        {
            self.next_attempt = Some(now());
            match client.next(local) {
                Ok(next) => {
                    self.next = next;
                    self.next_checked = Some(now());
                    self.next_error = None;
                }
                Err(error) => self.next_error = Some(error),
            }
        }
        if let Some(error) = self.next_error {
            notes.push(format!("Next issue: {error}"));
        }
        self.notes = notes;
        Ok(())
    }
}

/// GitHub UTC dates. Count Gregorian leap days before this year, then days within it.
pub(super) fn ms(value: &Value) -> Option<u64> {
    let dt = value.as_str()?.parse::<toml::value::Datetime>().ok()?;
    let (d, t) = (dt.date?, dt.time?);
    let year = u64::from(d.year);
    if year < 1970 {
        return None;
    }
    let leaps = |y: u64| y / 4 - y / 100 + y / 400;
    let mut days = (year - 1970) * 365 + leaps(year - 1) - leaps(1969);
    days += [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334][usize::from(d.month - 1)]
        + u64::from(d.day - 1);
    if d.month > 2 {
        days += leaps(year) - leaps(year - 1);
    }
    Some(
        ((days * 24 + u64::from(t.hour)) * 60 + u64::from(t.minute)) * 60_000
            + u64::from(t.second) * 1000
            + u64::from(t.nanosecond) / 1_000_000,
    )
}
