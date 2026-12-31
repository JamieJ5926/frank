//! The shared shapes of the portal's JSON (contract section 3). JSON fields are camelCase and every
//! time is epoch milliseconds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use frank_rpc::panel::wire::{InboxFrom, InboxLine, PanelState};
use serde::{Deserialize, Serialize};

use super::Portal;
use crate::tabs::portal::projects::ProjectNotes;
use crate::tabs::project as shared;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub key: String,
    /// The key `plan` step ids use when a `panel.notes` name changed the project's key, so steps keep the id their
    /// comments and votes were stored under. Not sent to the page.
    #[serde(skip)]
    pub step_key: Option<String>,
    /// Keys this project had before: a prior name key or a folder-collision key; lookups, posts and comments read
    /// them. Not sent to the page.
    #[serde(skip)]
    pub previous_keys: Vec<String>,
    pub name: String,
    pub colour: Option<String>,
    /// The project's first folder: the first `panel.notes` row that gives its notes normally, else the folder it was
    /// made for.
    pub folder: String,
    /// Every folder the project holds: `folder` first, then the folders `panel.notes` gives the same notes folder.
    pub folders: Vec<String>,
    pub notes: Option<String>,
    pub parked: bool,
    pub chat: Option<String>,
    pub running: u64,
    pub waiting: u64,
    pub last: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contribution: Option<super::contributions::ProjectInfo>,
}

impl Project {
    /// Whether `folder` is one of the project's folders or lies inside one.
    pub fn holds(&self, folder: &str) -> bool {
        let folder = Path::new(folder);
        !folder.as_os_str().is_empty() && self.folders.iter().any(|own| folder.starts_with(own))
    }

    /// Whether `folder` is the project's: a folder it holds or, when `folder` is a name rather than a path, its key, its
    /// name or the folder-rule key it had before. A name is what an inbox item's `project` field gives when
    /// `frank inbox add --project` names a project.
    pub fn is_for(&self, folder: &str) -> bool {
        self.holds(folder)
            || (!Path::new(folder).is_absolute()
                && (self.key == folder
                    || self.name == folder
                    || self.previous_keys.iter().any(|key| key == folder)))
    }

    /// The key `plan` step ids use: the folder-rule key when a name gave the project a new key, so a step keeps the
    /// id its comments and votes were stored under; else the key.
    pub fn step_key(&self) -> &str {
        self.step_key.as_deref().unwrap_or(&self.key)
    }

    /// Every key a `plan` step's replies may be stored under: `step_key()` first, then each distinct key in
    /// `previous_keys`.
    pub fn step_keys(&self) -> Vec<&str> {
        let mut keys = vec![self.step_key()];
        for key in &self.previous_keys {
            if !keys.contains(&key.as_str()) {
                keys.push(key);
            }
        }
        keys
    }

    /// How many path parts the deepest of the project's folders holding `folder` has; 0 when none does.
    pub fn depth_in(&self, folder: &str) -> usize {
        let folder = Path::new(folder);
        self.folders
            .iter()
            .filter(|own| folder.starts_with(own))
            .map(|own| Path::new(own).components().count())
            .max()
            .unwrap_or(0)
    }
}

/// The project a folder belongs to: the one whose folder holds it deepest, or for a name the one whose key or name it
/// is; `None` when no project does. Every lookup of a folder among the projects goes through this.
pub fn project_of<'a>(projects: &'a [Project], folder: &str) -> Option<&'a Project> {
    projects
        .iter()
        .filter(|project| project.is_for(folder))
        .max_by_key(|project| project.depth_in(folder))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Call {
    pub id: String,
    pub project: String,
    pub who: String,
    pub title: String,
    pub why: String,
    pub options: Vec<CallOption>,
    pub suggested: Option<String>,
    /// The question takes several options.
    pub multi: bool,
    pub at: u64,
    pub picture: Option<String>,
    pub picture_caption: Option<String>,
    /// The `#research/<id>` address of the mock-up whose folder holds the picture.
    pub picture_link: Option<String>,
    /// One plain line saying why a picture the question attaches cannot be shown; absent when it has none or shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_problem: Option<String>,
    /// The address of the file the question asks him to read, which serves its bytes; absent when it has none.
    pub read: Option<String>,
    /// The file's name, shown with it.
    pub read_name: Option<String>,
    pub read_caption: Option<String>,
    /// `markdown`, `html`, `pdf`, `image` or `file`, by the file's ending.
    pub read_kind: Option<String>,
    pub state: CallState,
    pub answer: Option<String>,
    pub sends_at: Option<u64>,
    pub problem: Option<String>,
    pub by: Option<String>,
    #[serde(default)]
    pub sent_at: Option<u64>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub answering: bool,
    /// The chat session that asked or answers, never sent to the page.
    #[serde(skip)]
    pub chat: Option<String>,
    /// Replies posted on the question so far.
    #[serde(default)]
    pub replies: usize,
    /// His vote on the question, when he gave one.
    #[serde(default)]
    pub votes: Votes,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallOption {
    pub label: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallState {
    Open,
    Sending,
    Answered,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Post {
    pub id: String,
    pub project: String,
    pub kind: PostKind,
    pub who: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Details>,
    pub at: u64,
    pub picture: Option<String>,
    pub link: Option<String>,
    pub replies: usize,
    pub votes: Votes,
    pub tried: Option<String>,
    /// How many times the same thing happened; repeats fold into one post.
    #[serde(default = "one_time")]
    pub times: u64,
    /// A failure that another agent carried on from: shown, marked, not hidden.
    #[serde(default)]
    pub taken_up: bool,
    /// When the answer to a question reached its chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
    /// Why a recorded answer could not be delivered to the chat that asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The chat the answer went to: a project's name, or `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The chat's first words after the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// The chat is still working on the answer.
    #[serde(default)]
    pub answering: bool,
    /// The changes this day's landed post covers, one line each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    /// The checklist of a finished post: each item with its state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<TodoLine>,
    /// Whether the change this post lands is in the installed build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallState>,
}

fn one_time() -> u64 {
    1
}

/// One landed piece of work in a changes list.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub group: String,
    pub text: String,
    /// The commit or page the piece links to, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// One item of a finished post's checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoLine {
    pub text: String,
    /// `done`, `left` (pending or in progress), `failed` (blocked) or `dropped`.
    pub state: String,
    /// Why an item failed or was left, when the agent said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
}

/// Whether a landed change is in the installed build: `installed: false` means it comes with the next install,
/// `true` means it is on this Mac since `at`, in milliseconds since the epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallState {
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

/// What a post says about its work: the agent that wrote it and its number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Details {
    pub agent: Option<String>,
    pub number: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostKind {
    Call,
    Chose,
    Try,
    Done,
    Problem,
    Job,
    Ask,
    Research,
    Mockup,
    Note,
    Landed,
    Install,
    /// A project chat's message as an older build kept it in `posts.jsonl`; it is read but never listed.
    Message,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Votes {
    pub mine: Option<Vote>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vote {
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    pub post: String,
    pub parent: Option<String>,
    pub part: Option<String>,
    pub who: String,
    pub text: String,
    pub at: u64,
    pub state: CommentState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentState {
    Sent,
    Waiting,
    Answered,
    Failed,
    Held,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub state: StepState,
    pub file: Option<String>,
    pub line: Option<u64>,
    pub proof: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepState {
    Done,
    Now,
    Todo,
    Yours,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub id: String,
    pub who: String,
    pub text: String,
    pub at: u64,
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub project: String,
    pub job: String,
    pub title: String,
    pub state: &'static str,
    pub doing: String,
    pub since: u64,
    pub started: u64,
    pub model: String,
    pub exact: String,
    pub tokens: u64,
    pub parent: Option<String>,
    pub helpers: usize,
    /// Whether the lane's label names a job that runs on a timer.
    pub scheduled: bool,
    /// The latest attempt after this lane, when the attempt rule finds one clearly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

/// Where a reply belongs: the post, the comment it answers, and the part of the post it is on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub post: String,
    pub parent: Option<String>,
    pub part: Option<String>,
}

/// The chat that answers when a project has none: the registered root labelled `main`. None without one.
pub fn main_chat(portal: &Portal) -> Option<String> {
    let state = portal.feed.now()?;
    state
        .sessions
        .iter()
        .flatten()
        .find(|row| row.root.as_ref().is_some_and(|root| root.label == "main"))
        .map(|row| row.id.clone())
}

/// The folder an inbox item belongs to: the item's own project, else the posting session's or lane's folder. `None`
/// when the item has none, as for a root's item with no project.
pub fn folder_of<'a>(state: &'a PanelState, line: &'a InboxLine) -> Option<&'a str> {
    let from = line.from_id.as_deref();
    line.project.as_deref().or_else(|| match line.from_kind {
        InboxFrom::Root => None,
        InboxFrom::Session => state
            .sessions
            .iter()
            .flatten()
            .find(|session| Some(session.id.as_str()) == from)
            .map(|session| session.project.as_str()),
        InboxFrom::Lane => state
            .lanes
            .iter()
            .flatten()
            .find(|lane| Some(lane.id.as_str()) == from)
            .and_then(|lane| lane.project.as_deref().or(lane.session_cwd.as_deref())),
    })
}

/// The projects Frank knows, in `assign_keys` order. The daemon feed's project table is the authority for each project's folders,
/// name, colour and chat; without one (an older daemon) the portal builds the same table from the `panel.notes` rows, the
/// lanes' and registered chats' folders. An open item a person must act on adds its folder when no project holds it.
/// A project's name is its `panel.notes` row's name, else its chat's label, index name or readable folder name. Its colour is the
/// shared colour of its folder (`frank_panel_wire::project`). The key is the name the project's `panel.notes` row gives
/// it, else its folder's name, in lower case with dashes for spaces; two projects whose keys would be the same each get
/// that key with a hash of their folder added (see `assign_keys`).
pub fn projects(portal: &Portal) -> Vec<Project> {
    let Some(state) = portal.feed.now() else {
        return Vec::new();
    };
    let hidden = portal.settings.panel.hidden_folders();
    let rows = shared::parse_note_rows(&portal.settings.panel.notes);
    let groups = shared::note_projects(&rows, |folder| Path::new(folder).is_dir());
    // A project's key base is the name its `panel.notes` row gives it.
    let named: BTreeMap<String, String> = groups
        .iter()
        .filter_map(|group| Some((group.folder.clone(), group.name.clone()?)))
        .collect();
    // The place of each project in `panel.notes`: the position of its group, which is its first row's.
    let mut note_rank: BTreeMap<String, usize> = BTreeMap::new();
    for (rank, group) in groups.iter().enumerate() {
        note_rank.entry(group.folder.clone()).or_insert(rank);
    }
    let mut found: BTreeMap<String, Project> = BTreeMap::new();
    // The chat label each project's chat was registered under, which names a project with no `panel.notes` name.
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    // Projects whose notes facts the feed resolved on its tick, so a page load reads no notes folder for them.
    let mut fed_notes: BTreeSet<String> = BTreeSet::new();
    // The folders `belong` has been called for. A repeat call for a folder changes nothing, so each is called once.
    let mut belonged: BTreeSet<&str> = BTreeSet::new();
    match &state.projects {
        Some(table) => {
            for info in table {
                let folders = if info.folders.is_empty() {
                    vec![info.folder.clone()]
                } else {
                    info.folders.clone()
                };
                let Some(mut project) = new_project(&info.folder, folders) else {
                    continue;
                };
                project.name = info.name.clone();
                project.colour = Some(shared::colour_hex(info.colour));
                project.chat = info.chat.clone();
                if let Some(parked) = info.parked {
                    project.notes = info.notes.clone();
                    project.parked = parked;
                    fed_notes.insert(info.folder.clone());
                }
                found.insert(info.folder.clone(), project);
            }
        }
        None => {
            // Rows of `panel.notes` that share a notes folder are one project, with the folders of all of them.
            for group in &groups {
                if shared::folder_hidden(&hidden, &group.folder) {
                    continue;
                }
                let Some(project) = new_project(&group.folder, group.folders.clone()) else {
                    continue;
                };
                found
                    .entry(group.folder.clone())
                    .and_modify(|held| {
                        for own in &group.folders {
                            if !held.folders.contains(own) {
                                held.folders.push(own.clone());
                            }
                        }
                    })
                    .or_insert(project);
            }
            for lane in state.lanes.iter().flatten() {
                if let Some(folder) = lane.project.as_deref()
                    && belonged.insert(folder)
                {
                    belong(&mut found, &groups, &hidden, folder);
                }
            }
        }
    }
    // A registered root chat's folder is a project, the main one included, whether the feed's table named it or not.
    for row in state.sessions.iter().flatten() {
        if row.root.is_some() && belonged.insert(row.project.as_str()) {
            belong(&mut found, &groups, &hidden, &row.project);
        }
    }
    // A registered root chat is the chat of its project unless it is `main`. The chat in the project's first folder wins,
    // and a chat in another folder is used only when the project has none. A project whose chat the feed gave keeps it.
    // A chat is the chat of at most one project: one already held as a project's chat is never given to another.
    let fed_chat: BTreeSet<String> = found
        .values()
        .filter(|project| project.chat.is_some())
        .map(|project| project.folder.clone())
        .collect();
    let mut taken: BTreeSet<String> = found
        .values()
        .filter_map(|project| project.chat.clone())
        .collect();
    // A root chat's folder is looked up once: which project holds it does not change while the chats are taken.
    let mut holders: BTreeMap<&str, Option<String>> = BTreeMap::new();
    for row in state.sessions.iter().flatten() {
        let Some(root) = &row.root else {
            continue;
        };
        if root.label == "main" || taken.contains(&row.id) {
            continue;
        }
        let holder = holders.entry(row.project.as_str()).or_insert_with(|| {
            if shared::folder_hidden(&hidden, &row.project) {
                return None;
            }
            holder_mut(&mut found, &row.project).map(|project| project.folder.clone())
        });
        let Some(folder) = holder.as_deref() else {
            continue;
        };
        let Some(project) = found.get_mut(folder) else {
            continue;
        };
        if fed_chat.contains(&project.folder) {
            continue;
        }
        if project.chat.is_none() || Path::new(&row.project) == Path::new(&project.folder) {
            project.chat = Some(row.id.clone());
            taken.insert(row.id.clone());
            labels.insert(project.folder.clone(), root.label.clone());
        }
    }
    // Without the feed's table a project's name is worked out now that its chat is known.
    if state.projects.is_none() {
        for project in found.values_mut() {
            let label = labels
                .get(&project.folder)
                .map(String::as_str)
                .filter(|s| !s.is_empty());
            if label.is_none()
                && !named.contains_key(&project.folder)
                && let Some(name) = notes_facts(portal, &project.folder)
                    .notes
                    .as_deref()
                    .and_then(shared::stated_index_name)
            {
                project.name = name;
                continue;
            }
            project.name = shared::resolve_project(&project.folder, label, &groups).1;
        }
    }
    // The folder of an open item a person must act on is a project too, unless a project found already holds it. These
    // come last, so each is checked against every other project.
    let asks: Vec<&str> = state
        .inbox
        .iter()
        .flat_map(|inbox| &inbox.items)
        .filter(|line| line.person)
        .filter_map(|line| folder_of(&state, line))
        .filter(|folder| !shared::folder_hidden(&hidden, folder))
        .collect();
    // Each folder with open items is checked once, in the order its first item gives it: the project one folder
    // makes can hold the next. Its open items are counted for the waiting loop below.
    let mut open: BTreeMap<&str, u64> = BTreeMap::new();
    let mut first_asks: Vec<&str> = Vec::new();
    for &folder in &asks {
        let count = open.entry(folder).or_insert(0);
        if *count == 0 {
            first_asks.push(folder);
        }
        *count += 1;
    }
    for &folder in &first_asks {
        if found.values().any(|project| {
            project.holds(folder)
                || (!Path::new(folder).is_absolute() && goes_by(&named, project, folder))
        }) {
            continue;
        }
        let Some(mut project) = new_project(folder, vec![folder.to_owned()]) else {
            continue;
        };
        project.name = shared::resolve_project(folder, None, &groups).1;
        found.insert(folder.to_owned(), project);
    }
    found.retain(|_, project| {
        !project
            .folders
            .iter()
            .any(|f| shared::folder_hidden(&hidden, f))
    });
    // Each project without the feed's colour takes the shared colour of its folder, among every project's folder.
    let indexes: Vec<(String, u8)> = {
        let listed: BTreeSet<&str> = found.keys().map(String::as_str).collect();
        found
            .values()
            .filter(|project| project.colour.is_none())
            .map(|project| {
                (
                    project.folder.clone(),
                    shared::colour_index(&project.folder, &listed),
                )
            })
            .collect()
    };
    for (folder, index) in indexes {
        if let Some(project) = found.get_mut(&folder) {
            project.colour = Some(shared::colour_hex(index));
        }
    }
    for project in found.values_mut() {
        if fed_notes.contains(&project.folder) {
            continue;
        }
        let facts = notes_facts(portal, &project.folder);
        project.notes = facts
            .notes
            .map(|notes| notes.to_string_lossy().into_owned());
        project.parked = facts.parked;
    }
    // Each lane counts toward the deepest project holding its folder, as `project_of` finds it. The lanes of one folder
    // are summed first: they share that holder.
    let mut lanes_at: BTreeMap<&str, (u64, Option<u64>)> = BTreeMap::new();
    for lane in state.lanes.iter().flatten() {
        let Some(folder) = lane.project.as_deref() else {
            continue;
        };
        let (running, last) = lanes_at.entry(folder).or_insert((0, None));
        if lane.state.as_str() == "running" {
            *running += 1;
        }
        for time in [lane.started_ms, lane.settled_ms].into_iter().flatten() {
            *last = (*last).max(Some(time));
        }
    }
    for (folder, (running, last)) in lanes_at {
        if shared::folder_hidden(&hidden, folder) {
            continue;
        }
        let Some(project) = holder_mut(&mut found, folder) else {
            continue;
        };
        project.running += running;
        project.last = project.last.max(last);
    }
    // A session counts once, using its repository only if no project holds its own folder. Sessions alike in folder and
    // repository make the same match, so each such pair is matched once, with the newest event of its sessions.
    let mut newest_at: BTreeMap<(&str, Option<&str>), u64> = BTreeMap::new();
    for row in state.sessions.iter().flatten() {
        let newest = newest_at
            .entry((row.project.as_str(), row.repo_dir.as_deref()))
            .or_insert(0);
        *newest = (*newest).max(row.last_event_ms);
    }
    for ((folder, repo), newest) in newest_at {
        if shared::folder_hidden(&hidden, folder) {
            continue;
        }
        let held = if found.values().any(|project| project.holds(folder)) {
            folder
        } else {
            let Some(repo) = repo else {
                continue;
            };
            if shared::folder_hidden(&hidden, repo)
                || !found.values().any(|project| project.holds(repo))
            {
                continue;
            }
            repo
        };
        if let Some(project) = holder_mut(&mut found, held) {
            project.last = project.last.max(Some(newest));
        }
    }
    // Each open item counts toward the deepest project it names, as `project_of` finds it.
    for (folder, count) in open {
        let deepest = found
            .values_mut()
            .filter(|project| project.is_for(folder))
            .max_by_key(|project| project.depth_in(folder));
        if let Some(project) = deepest {
            project.waiting += count;
        }
    }
    let mut projects = assign_keys(found, &note_rank, &named);
    super::contributions::classify(portal, &mut projects);
    projects
}

/// A project for `folder`, named by its folder for now, with no colour, chat or lane yet. `None` for a folder with no
/// name. Its key is its folder's name, in lower case with dashes for spaces.
fn new_project(folder: &str, folders: Vec<String>) -> Option<Project> {
    let name = Path::new(folder).file_name()?.to_str()?;
    Some(Project {
        key: key_of(name),
        step_key: None,
        previous_keys: Vec::new(),
        name: name.to_owned(),
        colour: None,
        folder: folder.to_owned(),
        folders,
        notes: None,
        parked: false,
        chat: None,
        running: 0,
        waiting: 0,
        last: None,
        kind: None,
        contribution: None,
    })
}

/// Adds a visible folder only when neither a notes group nor an existing project holds it.
fn belong(
    found: &mut BTreeMap<String, Project>,
    groups: &[shared::Project],
    hidden: &[PathBuf],
    folder: &str,
) {
    if shared::folder_hidden(hidden, folder) {
        return;
    }
    let held = groups.iter().any(|group| {
        group
            .folders
            .iter()
            .any(|own| Path::new(folder).starts_with(own))
    });
    if held
        || found.contains_key(folder)
        || found
            .values()
            .any(|p| p.folders.iter().any(|f| Path::new(f) == Path::new(folder)))
    {
        return;
    }
    if let Some(project) = new_project(folder, vec![folder.to_owned()]) {
        found.insert(folder.to_owned(), project);
    }
}

/// The project whose folder holds `folder` deepest, as `project_of` finds it.
fn holder_mut<'a>(
    found: &'a mut BTreeMap<String, Project>,
    folder: &str,
) -> Option<&'a mut Project> {
    found
        .values_mut()
        .filter(|project| project.holds(folder))
        .max_by_key(|project| project.depth_in(folder))
}

/// Whether `project` goes by `name`: its key, its name, or the key its `panel.notes` row name makes.
fn goes_by(named: &BTreeMap<String, String>, project: &Project, name: &str) -> bool {
    project.key == name
        || project.name == name
        || named
            .get(&project.folder)
            .is_some_and(|row| key_of(row) == name)
}

/// The key a name makes: lower case with dashes for spaces.
fn key_of(name: &str) -> String {
    name.to_lowercase().replace(' ', "-")
}

/// The keys projects went by before, each to its key now, skipping any key that is a project's key now.
pub fn previous_keys(projects: &[Project]) -> BTreeMap<String, String> {
    let current: BTreeSet<&str> = projects.iter().map(|project| project.key.as_str()).collect();
    let mut keys = BTreeMap::new();
    for project in projects {
        for old in &project.previous_keys {
            if old != &project.key && !current.contains(old.as_str()) {
                keys.insert(old.clone(), project.key.clone());
            }
        }
    }
    keys
}

/// The projects with their keys. A key is the name the project's `panel.notes` row gives it, else the folder's name,
/// in lower case with dashes for spaces. Projects whose keys would be the same each get that key with the first 12 hex
/// digits of their folder's SHA-256 added, so they stay apart, and one that collides with none keeps its key. A project
/// whose key changed keeps the folder-rule key it had before. Sorted: the `panel.notes` order first, then the folders
/// with no row by newest use then key, and parked projects last in the same order.
fn assign_keys(
    found: BTreeMap<String, Project>,
    note_rank: &BTreeMap<String, usize>,
    named: &BTreeMap<String, String>,
) -> Vec<Project> {
    let mut old_taken: BTreeMap<String, usize> = BTreeMap::new();
    let mut taken: BTreeMap<String, usize> = BTreeMap::new();
    for project in found.values() {
        *old_taken.entry(project.key.clone()).or_default() += 1;
        let base = named
            .get(&project.folder)
            .map_or_else(|| project.key.clone(), |name| key_of(name));
        *taken.entry(base).or_default() += 1;
    }
    let mut projects: Vec<Project> = found
        .into_values()
        .map(|mut project| {
            let folder_key = project.key.clone();
            let old_key = if old_taken.get(&folder_key).is_some_and(|&count| count > 1) {
                let hash = super::sign_in::sha256_hex(&project.folder);
                format!("{folder_key}-{}", &hash[..12])
            } else {
                folder_key.clone()
            };
            let base = named
                .get(&project.folder)
                .map_or_else(|| folder_key.clone(), |name| key_of(name));
            let new_key = if taken.get(&base).is_some_and(|&count| count > 1) {
                let hash = super::sign_in::sha256_hex(&project.folder);
                format!("{base}-{}", &hash[..12])
            } else {
                base
            };
            let mut previous: Vec<String> = Vec::new();
            if old_key != new_key {
                previous.push(old_key.clone());
            }
            for folder in &project.folders {
                let folder_name_key = named.get(folder).map_or_else(
                    || {
                        Path::new(folder)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map_or_else(|| folder.clone(), key_of)
                    },
                    |name| key_of(name),
                );
                let hash = super::sign_in::sha256_hex(folder);
                let collision_key = format!("{folder_name_key}-{}", &hash[..12]);
                if collision_key != new_key && !previous.contains(&collision_key) {
                    previous.push(collision_key);
                }
            }
            if previous.len() > 1 {
                let mut rest = previous.split_off(1);
                rest.sort();
                rest.dedup();
                previous.extend(rest);
            }
            project.step_key = (old_key != new_key).then(|| old_key.clone());
            project.previous_keys = previous;
            project.key = new_key;
            project
        })
        .collect();
    projects.sort_by_key(|project| {
        (
            project.parked,
            note_rank
                .get(&project.folder)
                .copied()
                .unwrap_or(usize::MAX),
            std::cmp::Reverse(project.last.unwrap_or(0)),
            project.key.clone(),
        )
    });
    projects
}

/// The notes facts of the project at `folder`. They are read from its plan files at most once per
/// `panel.sampleMs`; a read within that time gives the held facts.
fn notes_facts(portal: &Portal, folder: &str) -> ProjectNotes {
    let sample = Duration::from_millis(portal.settings.sample_ms);
    let held = portal
        .notes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(folder)
        .filter(|(_, at)| at.elapsed() < sample)
        .map(|(facts, _)| facts.clone());
    if let Some(facts) = held {
        return facts;
    }
    let notes = portal.settings.panel.notes_folder(Path::new(folder));
    let facts = crate::tabs::portal::projects::notes_of(notes, &portal.settings.plan_files);
    portal
        .notes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(folder.to_owned(), (facts.clone(), Instant::now()));
    facts
}
