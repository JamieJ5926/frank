//! The runbooks tab: the written procedures each project follows. The daemon lists them as a run in
//! the project's folder loads them. Nothing here changes one.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use frank_rpc::commands::entries::Op;
use frank_rpc::commands::playbooks::{PlaybookOrigin, PlaybookRow, Playbooks};
use frank_rpc::protocol::{PLAYBOOKS, ServerMsg};
use serde_json::json;

use super::shape::{self, Project};
use super::{Ask, Hit, Portal, Refusal, Reply, Tab};

pub const TAB: Tab = Tab {
    name: "runbooks",
    read: Some(read),
    acts: &[],
    rows: None,
    line: Some(line),
    find: Some(find),
    start: None,
};

const RESTART: &str = "Frank needs a restart to show runbooks.";

const KEPT_FOR_SECS: u64 = 30;
/// How long a project's runbooks stay as the search read them. The search types on every pause, so it asks the
/// daemon once in this time, not once a letter.
const KEPT_FOR: Duration = Duration::from_secs(KEPT_FOR_SECS);

/// The runbooks each project's folder lists, by folder, with when they were listed.
static KEPT: Mutex<BTreeMap<String, (Instant, Vec<PlaybookRow>)>> = Mutex::new(BTreeMap::new());

/// `?project=<key>` gives `{books}`, or `{notice}` while the running Frank is too old to list them; with `id=<name>` it gives that one book with its text.
fn read(portal: &Portal, ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let key = ask
        .project
        .ok_or_else(|| Refusal::Bad("Pick a project.".to_owned()))?;
    let project = shape::projects(portal)
        .into_iter()
        .find(|project| project.key == key)
        .ok_or_else(|| Refusal::Missing("Frank has no such project.".to_owned()))?;
    let Some(books) = books(portal, &project, ask.id)? else {
        return Ok(Reply::Json(json!({ "notice": RESTART })));
    };
    Ok(Reply::Json(match ask.id {
        None => json!({ "books": books }),
        Some(_) => match books.into_iter().next() {
            Some(book) => json!(book),
            None => return Err(Refusal::Missing("Frank has no such runbook.".to_owned())),
        },
    }))
}

/// `None` when the running Frank cannot list them. A project with several folders lists the runbooks of every one
/// of them, a project's own runbooks first; a name listed in more than one is kept from the first folder that has it.
fn books(
    portal: &Portal,
    project: &Project,
    name: Option<&str>,
) -> Result<Option<Vec<PlaybookRow>>, Refusal> {
    let mut all: Vec<PlaybookRow> = Vec::new();
    let mut listed = false;
    for folder in &project.folders {
        let Some(rows) = books_in(portal, folder, name)? else {
            continue;
        };
        listed = true;
        for row in rows {
            if !all.iter().any(|kept| kept.name == row.name) {
                all.push(row);
            }
        }
    }
    all.sort_by_key(|row| row.origin != PlaybookOrigin::Project);
    Ok(listed.then_some(all))
}

/// The runbooks `folder` lists, or `None` when the running Frank cannot list them.
fn books_in(
    portal: &Portal,
    folder: &str,
    name: Option<&str>,
) -> Result<Option<Vec<PlaybookRow>>, Refusal> {
    let request = Playbooks {
        cwd: folder.to_owned().into(),
        name: name.map(str::to_owned),
    };
    match portal.daemon.call_if(Op::Playbooks(request), PLAYBOOKS)? {
        Some(ServerMsg::Playbooks { playbooks, .. }) => Ok(Some(playbooks)),
        Some(_) => Err(Refusal::Down("Frank did not list the runbooks.".to_owned())),
        None => Ok(None),
    }
}

/// The runbooks whose name or purpose holds every word of `query`, over every project. A runbook several
/// projects list is shown once, under the first project that lists it. A project whose list cannot be read
/// adds no hits.
fn find(portal: &Portal, query: &str) -> Vec<Hit> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut shown: BTreeSet<String> = BTreeSet::new();
    let mut hits = Vec::new();
    for project in shape::projects(portal) {
        for folder in &project.folders {
            let fresh = kept
                .get(folder)
                .is_some_and(|(at, _)| at.elapsed() < KEPT_FOR);
            if !fresh {
                let books = books_in(portal, folder, None)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                kept.insert(folder.clone(), (Instant::now(), books));
            }
            let Some((_, books)) = kept.get(folder) else {
                continue;
            };
            for book in books {
                let text = format!("{} {}", book.name, book.about).to_lowercase();
                let holds = words.iter().all(|word| text.contains(word.as_str()));
                if !holds || !shown.insert(book.name.clone()) {
                    continue;
                }
                hits.push(Hit {
                    kind: "runbook",
                    title: book.name.clone(),
                    sub: book.about.clone(),
                    link: format!("#project/{}/runbooks/{}", project.key, book.name),
                });
            }
        }
    }
    hits
}

fn line(portal: &Portal, project: &Project) -> String {
    match books(portal, project, None) {
        Ok(Some(books)) => books.len().to_string(),
        _ => String::new(),
    }
}
