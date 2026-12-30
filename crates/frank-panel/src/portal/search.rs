//! Search across the whole page: the waiting questions, the projects and screens, then what each
//! tab's `find` hits. `GET /api/search?q=` answers with groups, the best first in each. Each `find`
//! runs on its own thread, so one that is slow or fails leaves the others' hits and is named.

use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;

use super::shape::{self, CallState, Project};
use super::{Ask, Hit, Portal, Refusal, Reply, TABS, Tab, calls};

pub const TAB: Tab = Tab {
    name: "search",
    read: Some(read),
    acts: &[],
    rows: None,
    line: None,
    find: None,
    start: Some(keep),
};

/// The rows one group shows, as many as the mock-up's box lists.
const SHOWN: usize = 9;
/// The characters of the text below a title, and how many of them come before the word found.
const SPAN: usize = 160;
const BEFORE: usize = 40;

/// The screens of the page: title, the text below it, address.
const SCREENS: [(&str, &str, &str); 6] = [
    ("Home", "", "#home"),
    ("Chat", "", "#chat/main"),
    ("Agents", "", "#agents"),
    ("Costs", "", "#costs"),
    ("Research", "reports, findings and mock-ups", "#research"),
    (
        "Machine and settings",
        "machines, which model does which job, settings",
        "#setup",
    ),
];

/// A project's tabs after its posts, which the project itself opens: address part and label.
const PROJECT_TABS: [(&str, &str); 5] = [
    ("research", "Research"),
    ("plan", "Plan"),
    ("chat", "Chat"),
    ("agents", "Agents"),
    ("runbooks", "Runbooks"),
];

/// The portal, for the threads that run a `find`: `read` is lent it, and a slow one outlives the loan.
static PORTAL: OnceLock<Weak<Portal>> = OnceLock::new();

fn keep(portal: &Arc<Portal>) {
    // one portal per process: a second start has nothing to add
    let _ = PORTAL.set(Arc::downgrade(portal));
}

#[derive(Serialize)]
struct Group {
    kind: &'static str,
    hits: Vec<Row>,
    /// Hits of this kind that are not listed.
    more: usize,
}

#[derive(Serialize)]
struct Row {
    title: String,
    sub: String,
    link: String,
}

fn read(_portal: &Portal, ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let portal = PORTAL
        .get()
        .and_then(Weak::upgrade)
        .ok_or_else(|| Refusal::Down("Frank is still starting.".to_owned()))?;
    let words: Vec<String> = ask
        .query
        .get("q")
        .map_or("", String::as_str)
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    let phrase = words.join(" ");
    let projects = shape::projects(&portal);

    let mut groups = group(questions(&portal, &projects, &words), &words, &phrase);
    groups.extend(group(places(&projects, &words), &words, &phrase));
    let mut searched = vec!["questions", "projects", "screens"];
    let mut missed = Vec::new();

    // An empty box lists where he can go; no tab is asked for every thing it has.
    if !words.is_empty() {
        let mut found = Vec::new();
        for (name, hits) in ask_tabs(&portal, &phrase) {
            match hits {
                Some(hits) => {
                    searched.push(name);
                    found.extend(group(hits, &words, &phrase));
                }
                None => missed.push(name),
            }
        }
        // the kind with the best hit comes first; equal ones keep the order of the tabs
        found.sort_by_key(|(best, _)| *best);
        groups.extend(found);
    }

    let groups: Vec<Group> = groups.into_iter().map(|(_, group)| group).collect();
    Ok(Reply::Json(json!({
        "groups": groups,
        "searched": searched,
        "missed": missed,
    })))
}

/// Every tab's hits, in the order of `TABS`; `None` for one that failed or did not answer in time.
/// The wait is `panel.writeTimeoutSecs`, the time the portal waits for the daemon.
fn ask_tabs(portal: &Arc<Portal>, phrase: &str) -> Vec<(&'static str, Option<Vec<Hit>>)> {
    let asked: Vec<_> = TABS
        .iter()
        .filter_map(|tab| Some((tab.name, tab.find?)))
        .map(|(name, find)| {
            let (send, answer) = mpsc::channel();
            let portal = Arc::clone(portal);
            let phrase = phrase.to_owned();
            thread::spawn(move || {
                // nobody listens once the wait is over
                let _ = send.send(find(&portal, &phrase));
            });
            (name, answer)
        })
        .collect();
    let end = Instant::now() + Duration::from_secs(portal.settings.panel.write_timeout_secs);
    asked
        .into_iter()
        .map(|(name, answer)| {
            let left = end.saturating_duration_since(Instant::now());
            (name, answer.recv_timeout(left).ok())
        })
        .collect()
}

/// The open questions that wait for him and hold every word.
fn questions(portal: &Portal, projects: &[Project], words: &[String]) -> Vec<Hit> {
    calls::open(portal)
        .into_iter()
        .filter(|call| call.state == CallState::Open)
        .filter(|call| {
            let mut text = format!("{} {}", call.title, call.why);
            for option in &call.options {
                text.push(' ');
                text.push_str(&option.label);
            }
            holds(&text, words)
        })
        .map(|call| Hit {
            kind: "question",
            sub: projects
                .iter()
                .find(|project| project.key == call.project)
                .map_or_else(|| call.project.clone(), |project| project.name.clone()),
            link: format!("#home?call={}", call.id),
            title: super::words::summary(&call.title, super::words::TITLE),
        })
        .collect()
}

/// The projects, the screens and each project's tabs that hold every word.
fn places(projects: &[Project], words: &[String]) -> Vec<Hit> {
    let own = projects.iter().map(|project| Hit {
        kind: "project",
        title: project.name.clone(),
        sub: String::new(),
        link: format!("#project/{}/posts", project.key),
    });
    let screens = SCREENS.iter().map(|(title, sub, link)| Hit {
        kind: "screen",
        title: (*title).to_owned(),
        sub: (*sub).to_owned(),
        link: (*link).to_owned(),
    });
    let tabs = projects.iter().flat_map(|project| {
        PROJECT_TABS.iter().map(move |(tab, label)| Hit {
            kind: "screen",
            title: format!("{}: {label}", project.name),
            sub: String::new(),
            link: format!("#project/{}/{tab}", project.key),
        })
    });
    own.chain(screens)
        .chain(tabs)
        .filter(|hit| holds(&format!("{} {} {}", hit.kind, hit.title, hit.sub), words))
        .collect()
}

fn holds(text: &str, words: &[String]) -> bool {
    let text = text.to_lowercase();
    words.iter().all(|word| text.contains(word.as_str()))
}

/// 0: the title starts with what he typed. 1: it holds every word. 2: the words are in the text below.
fn rank(title: &str, words: &[String], phrase: &str) -> u8 {
    if title.to_lowercase().starts_with(phrase) {
        0
    } else if holds(title, words) {
        1
    } else {
        2
    }
}

/// `hits` by kind, each group best first (equal ones as they came), with the rank of its best.
fn group(hits: Vec<Hit>, words: &[String], phrase: &str) -> Vec<(u8, Group)> {
    let mut kinds: Vec<(&'static str, Vec<(u8, Hit)>)> = Vec::new();
    for hit in hits {
        let ranked = (rank(&hit.title, words, phrase), hit);
        match kinds.iter_mut().find(|(kind, _)| *kind == ranked.1.kind) {
            Some((_, list)) => list.push(ranked),
            None => kinds.push((ranked.1.kind, vec![ranked])),
        }
    }
    kinds
        .into_iter()
        .map(|(kind, mut list)| {
            list.sort_by_key(|(rank, _)| *rank);
            let best = list.first().map_or(2, |(rank, _)| *rank);
            let more = list.len().saturating_sub(SHOWN);
            let hits = list
                .into_iter()
                .take(SHOWN)
                .map(|(_, hit)| Row {
                    sub: snippet(&hit.sub, words),
                    title: hit.title,
                    link: hit.link,
                })
                .collect();
            (best, Group { kind, hits, more })
        })
        .collect()
}

/// The text below a title as one short line, cut so that the first word found in it shows.
fn snippet(text: &str, words: &[String]) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = line.to_lowercase();
    let at = words
        .iter()
        .filter_map(|word| lower.find(word.as_str()))
        .min()
        .map_or(0, |byte| lower[..byte].chars().count());
    line.chars()
        .skip(at.saturating_sub(BEFORE))
        .take(SPAN)
        .collect()
}
