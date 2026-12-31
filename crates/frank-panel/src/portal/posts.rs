//! The Posts tab and the lasting feed: what matters in a project, or in every project, newest first. A post is
//! something to try, a call and what he chose, a finished piece of work, a problem that stops work, a change that
//! landed, research, a mock-up, or what he posted himself (`docs/portal.md`, Posts). A project chat's own messages
//! are not posts.
//!
//! The list is kept in memory and in `posts.jsonl`, which is only added to. One thread brings it up to date: the live
//! document says which agents ended, the archive is read once for a project's past, the answered questions, landed
//! changes and chat `Try this:` lines are kept once by id, and the research index is read from memory. A page request
//! reads memory and asks nothing of the daemon.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_panel_tabs::portal::posts::{self as work, Run};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::lanes::Lanes;
use frank_rpc::panel::create_dir_all_private;
use frank_rpc::panel::wire::{InboxLineState, PanelState};
use frank_rpc::protocol::ServerMsg;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::agents;
use super::feed_posts::{self, Cursor};
use super::shape::{
    self, Call, Details, InstallState, Post, PostKind, Project, Thread, TodoLine, Vote, Votes,
};
use super::{
    Ask, Hit, Portal, Refusal, Reply, Say, Tab, calls, chat, research, today, tries, votes,
};

pub const TAB: Tab = Tab {
    name: "posts",
    read: Some(read),
    acts: &[("post", act_post), ("tried", act_tried)],
    rows: None,
    line: Some(line),
    find: Some(find),
    start: Some(start),
};

const FILE: &str = "posts.jsonl";
const REREAD: &str = "reread.json";
/// Posts one answer carries; the page asks for more as he reads on.
const PAGE: usize = 50;
/// The most things to look at beside the list.
const LOOK: usize = 50;
const TRIES_EVERY_SECS: u64 = 5;
/// How often the chat's `Try this:` lines are brought into the feed.
const TRIES_EVERY: Duration = Duration::from_secs(TRIES_EVERY_SECS);

/// A post as it is kept: what does not change once it is made, and the receipt of an answered question.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Kept {
    id: String,
    project: String,
    kind: PostKind,
    who: String,
    title: String,
    body: String,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copy: Option<String>,
    /// The number of the agent whose work this is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    /// How many times the same thing happened: repeats fold into one post.
    #[serde(default = "one_times")]
    times: u32,
    /// Other ids folded into this one, so a restart does not count them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    also: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat: Option<String>,
    /// The post's title is the goal the agent was started for, so its body is what the agent reported.
    #[serde(default, skip_serializing_if = "is_false")]
    goal: bool,
    /// The changes a landed post counts, as `today` read them for its landing batch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<shape::Change>,
    /// The main-line commits a landed post's changes came from, for its install check when they have no web link.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    commits: Vec<String>,
    /// The job's picture, a file of its workspace served at `/api/posts/<id>/<file>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    picture: Option<String>,
    /// The job's checklist: what it set out to do, and how each part went.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    todos: Vec<TodoLine>,
    /// Whether the installed build has the landed changes of a landing post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install: Option<InstallState>,
    /// How the post was built: 0 before the job's own words were read, 1 once they are.
    #[serde(default)]
    v: u8,
}

fn one_times() -> u32 {
    1
}

fn is_false(flag: &bool) -> bool {
    !flag
}

impl Kept {
    fn plain(
        id: String,
        project: String,
        kind: PostKind,
        who: String,
        title: String,
        body: String,
        at: u64,
    ) -> Kept {
        Kept {
            id,
            project,
            kind,
            who,
            title,
            body,
            at,
            link: None,
            copy: None,
            agent: None,
            times: 1,
            also: Vec::new(),
            answer: None,
            sent_at: None,
            problem: None,
            to: None,
            reply: None,
            chat: None,
            goal: false,
            changes: Vec::new(),
            commits: Vec::new(),
            picture: None,
            todos: Vec::new(),
            install: None,
            v: 0,
        }
    }
}

/// One line of `posts.jsonl`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "line", rename_all = "lowercase")]
enum Line {
    Post(Kept),
    /// What he said of something to try; `None` takes it back.
    Tried {
        id: String,
        result: Option<String>,
    },
    /// The agent's work went on in another agent, so that it stopped is no problem any more.
    Continued {
        agent: String,
    },
    /// A stored answer taken back, because its question is open again or ran out or was dismissed.
    Withdrawn {
        id: String,
    },
}

/// The key a repeated post folds under: one project, kind and title, in one local day; a try has no day and
/// folds by its link and command as well.
type FoldKey = (String, PostKind, String, String, u64);

struct Book {
    file: Option<PathBuf>,
    posts: BTreeMap<String, Kept>,
    /// Every post id ever kept, a fold target or folded in, so a source is not counted twice.
    seen: BTreeSet<String>,
    /// The post each repeat folds into.
    fold: BTreeMap<FoldKey, String>,
    tried: BTreeMap<String, String>,
    continued: BTreeSet<String>,
    /// The agents whose end has been looked at.
    looked: BTreeSet<String>,
    /// The project folders whose past has been read.
    folders: BTreeSet<String>,
    /// The roles that work to a timer.
    timers: BTreeSet<String>,
    /// The file ends inside a line, so the next one starts on its own.
    torn: bool,
    /// Why the list may lack something, in words for the page: his file, and the past.
    unread: Option<String>,
    no_past: Option<String>,
    /// The project key remapping last applied to the stored posts, so a later map (such as one after the peer roster
    /// arrives) is applied too.
    keys_applied: BTreeMap<String, String>,
    /// The live document `keys_applied` was worked out from: the keys are worked out again when another one is there.
    keys_from: Option<Arc<PanelState>>,
    /// Each stored post's project key as last written to `posts.jsonl` (by post id), before any in-memory remap.
    stored: BTreeMap<String, String>,
    /// The agents already checked for a rebuild, kept apart so older versions can still read every post.
    reread: BTreeSet<String>,
}

static BOOK: Mutex<Book> = Mutex::new(Book {
    file: None,
    posts: BTreeMap::new(),
    seen: BTreeSet::new(),
    fold: BTreeMap::new(),
    tried: BTreeMap::new(),
    continued: BTreeSet::new(),
    looked: BTreeSet::new(),
    folders: BTreeSet::new(),
    timers: BTreeSet::new(),
    torn: false,
    unread: None,
    no_past: None,
    keys_applied: BTreeMap::new(),
    keys_from: None,
    stored: BTreeMap::new(),
    reread: BTreeSet::new(),
});

/// The list, read from its file the first time. A stored post names its project by the key it had when the post was
/// kept, so a project whose `panel.notes` name gave it a new key reads its stored posts under that key.
fn book(portal: &Portal) -> MutexGuard<'static, Book> {
    let mut book = BOOK.lock().unwrap_or_else(PoisonError::into_inner);
    let state = portal.feed.now();
    if book.file.is_none() {
        let file = portal.store.join(FILE);
        let keys = project_keys(portal);
        book.load(&file, &keys);
        book.reread = fs::read(portal.store.join(REREAD))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        book.file = Some(file);
        if state.is_some() {
            book.keys_applied = keys;
            book.keys_from = state;
        }
    } else if let Some(state) = state
        && book
            .keys_from
            .as_ref()
            .is_none_or(|from| !Arc::ptr_eq(from, &state))
    {
        let keys = project_keys(portal);
        if keys != book.keys_applied {
            book.remap(&keys);
            book.keys_applied = keys;
        }
        book.keys_from = Some(state);
    }
    book
}

/// Each project's old key to its key now.
fn project_keys(portal: &Portal) -> BTreeMap<String, String> {
    shape::previous_keys(&shape::projects(portal))
}

fn folds(kind: PostKind) -> bool {
    matches!(kind, PostKind::Done | PostKind::Problem | PostKind::Try)
}

/// The key a post folds under, or None when it folds under none: a post with no title would fold into the next untitled
/// post of its project and day, and lose its own text to it.
fn fold_key(post: &Kept) -> Option<FoldKey> {
    if post.title.is_empty() {
        return None;
    }
    if post.kind == PostKind::Try {
        return Some((
            post.project.clone(),
            post.kind,
            post.title.clone(),
            format!(
                "{}\n{}",
                post.link.as_deref().unwrap_or_default(),
                post.copy.as_deref().unwrap_or_default()
            ),
            0,
        ));
    }
    Some((
        post.project.clone(),
        post.kind,
        post.title.clone(),
        String::new(),
        today::day_start(post.at),
    ))
}

impl Book {
    fn load(&mut self, file: &Path, keys: &BTreeMap<String, String>) {
        let text = match std::fs::read(file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                self.unread = Some(format!(
                    "The posts kept on this Mac can't be read: {error}."
                ));
                return;
            }
        };
        self.torn = !text.is_empty() && !text.ends_with('\n');
        let mut lost = 0;
        for line in text.lines().filter(|line| !line.is_empty()) {
            match serde_json::from_str::<Line>(line) {
                Ok(line) => {
                    self.take(line);
                }
                // A rebuild mark of the build between, written as its own line: the posts beside it are all read.
                Err(_) if serde_json::from_str::<Value>(line).is_ok_and(|value| value["line"] == "reread") => {}
                Err(_) => lost += 1,
            }
        }
        if lost > 0 {
            self.unread = Some(format!(
                "{lost} of the posts kept on this Mac can't be read."
            ));
        }
        self.remap(keys);
    }

    /// Gives posts read before the project list was there their projects' keys now, starting each post from its
    /// stored key so losing or regaining an alias moves it back or forward.
    fn remap(&mut self, keys: &BTreeMap<String, String>) {
        for post in self.posts.values_mut() {
            if let Some(stored) = self.stored.get(&post.id) {
                post.project = keys.get(stored).unwrap_or(stored).clone();
            }
        }
        let fold: Vec<(FoldKey, String)> = self
            .posts
            .values()
            .filter(|post| folds(post.kind) && post.times > 0)
            .filter_map(|post| fold_key(post).map(|key| (key, post.id.clone())))
            .collect();
        self.fold.clear();
        for (key, id) in fold {
            self.fold.entry(key).or_insert(id);
        }
    }

    fn index(&mut self, post: &Kept) {
        if folds(post.kind)
            && post.times > 0
            && let Some(key) = fold_key(post)
        {
            self.fold.entry(key).or_insert_with(|| post.id.clone());
        }
    }

    /// What he said of a post: a mark on its id or on any id folded into it counts for the whole group.
    fn tried_of(&self, kept: &Kept) -> Option<String> {
        std::iter::once(&kept.id)
            .chain(&kept.also)
            .find_map(|id| self.tried.get(id))
            .cloned()
    }

    fn unindex(&mut self, post: &Kept) {
        if folds(post.kind)
            && let Some(key) = fold_key(post)
            && self.fold.get(&key).is_some_and(|id| id == &post.id)
        {
            self.fold.remove(&key);
        }
    }

    fn take(&mut self, line: Line) {
        match line {
            Line::Post(post) => {
                self.stored.insert(post.id.clone(), post.project.clone());
                self.looked.extend(post.agent.clone());
                for id in &post.also {
                    if let Some(agent) = id.strip_prefix("l:") {
                        self.looked.insert(agent.to_owned());
                    }
                }
                if let Some(old) = self.posts.get(&post.id).cloned() {
                    self.unindex(&old);
                }
                self.seen.insert(post.id.clone());
                for id in &post.also {
                    self.seen.insert(id.clone());
                }
                self.index(&post);
                self.posts.insert(post.id.clone(), post);
            }
            Line::Tried {
                id,
                result: Some(result),
            } => {
                self.tried.insert(id, result);
            }
            Line::Tried { id, result: None } => {
                self.tried.remove(&id);
            }
            Line::Continued { agent } => {
                self.continued.insert(agent);
            }
            Line::Withdrawn { id } => {
                if let Some(old) = self.posts.remove(&id) {
                    self.unindex(&old);
                }
                self.seen.remove(&id);
            }
        }
    }

    /// Turns the lines about to be written into the lines the file gets: a repeat folds into the post it repeats,
    /// and an update of an id keeps its repeat count and the ids already folded in.
    fn plan(&self, lines: Vec<Line>) -> Vec<Line> {
        let mut overlay: BTreeMap<String, Kept> = BTreeMap::new();
        let mut fresh_fold: BTreeMap<FoldKey, String> = BTreeMap::new();
        let mut planned = Vec::new();
        for line in lines {
            let mut post = match line {
                Line::Post(post) => post,
                other => {
                    planned.push(other);
                    continue;
                }
            };
            if post.times == 0 {
                post.times = 1;
            }
            let current = |id: &str, overlay: &BTreeMap<String, Kept>| {
                overlay
                    .get(id)
                    .cloned()
                    .or_else(|| self.posts.get(id).cloned())
            };
            if let Some(mut cur) = current(&post.id, &overlay) {
                post.times = cur.times.max(post.times);
                for id in cur.also.drain(..) {
                    if !post.also.contains(&id) {
                        post.also.push(id);
                    }
                }
                post.at = post.at.max(cur.at);
                overlay.insert(post.id.clone(), post.clone());
                planned.push(Line::Post(post));
                continue;
            }
            let key = folds(post.kind).then(|| fold_key(&post)).flatten();
            let target = key.as_ref().and_then(|key| {
                fresh_fold
                    .get(key)
                    .cloned()
                    .or_else(|| self.fold.get(key).cloned())
            });
            if let Some(target_id) = target
                && target_id != post.id
                && let Some(mut kept) = current(&target_id, &overlay)
            {
                kept.times = kept.times.saturating_add(post.times);
                kept.at = kept.at.max(post.at);
                kept.body = post.body;
                if !kept.also.contains(&post.id) {
                    kept.also.push(post.id.clone());
                }
                overlay.insert(kept.id.clone(), kept.clone());
                planned.push(Line::Post(kept));
                continue;
            }
            if let Some(key) = key {
                fresh_fold.insert(key, post.id.clone());
            }
            overlay.insert(post.id.clone(), post.clone());
            planned.push(Line::Post(post));
        }
        planned
    }

    /// Adds lines to the file, then to the list, so that the list never holds what the file lacks.
    fn add(&mut self, lines: Vec<Line>) -> io::Result<()> {
        let planned = self.plan(lines);
        if planned.is_empty() {
            return Ok(());
        }
        let Some(file) = &self.file else {
            return Err(io::Error::other("the posts are not open"));
        };
        if let Some(dir) = file.parent() {
            create_dir_all_private(dir)?;
        }
        let mut text = Vec::new();
        if self.torn {
            text.push(b'\n');
        }
        for line in &planned {
            serde_json::to_writer(&mut text, line)?;
            text.push(b'\n');
        }
        let mut out = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(file)?;
        // Until the write is whole, the file may end inside a line.
        self.torn = true;
        out.write_all(&text)?;
        self.torn = false;
        for line in planned {
            self.take(line);
        }
        Ok(())
    }

    /// The posts to show: all of them, or of one project. A chat message kept by an older build is not one of them;
    /// it stays reachable by its id. A post with no words to show is not one of them either; it stays in the file.
    fn shown<'a>(&'a self, project: Option<&'a str>) -> impl Iterator<Item = &'a Kept> {
        self.posts
            .values()
            .filter(|post| post.kind != PostKind::Message)
            .filter(|post| !wordless(post))
            .filter(move |post| project.is_none_or(|project| post.project == project))
    }

    /// A stored post as the opened post, its thread and `all` show it: its words as stored, with a lane-name title
    /// promoted and nothing cut or stripped.
    fn post(&self, portal: &Portal, kept: &Kept) -> Post {
        let (title, body) = promoted(kept.kind, &kept.who, &kept.title, &kept.body, kept.v);
        self.assemble(portal, kept, title, body)
    }

    /// A stored post as a list row shows it: its title in plain words and its stored body (Markdown kept), once.
    fn listed(&self, portal: &Portal, kept: &Kept) -> Post {
        let (title, body) = plain_kept(kept).unwrap_or_else(|| {
            let title = shown_words(kept.kind, &kept.who, &kept.title, &kept.body, kept.v).0;
            let (_, body) = promoted(kept.kind, &kept.who, &kept.title, &kept.body, kept.v);
            (title, body)
        });
        self.assemble(portal, kept, title, body)
    }

    fn assemble(&self, portal: &Portal, kept: &Kept, title: String, body: String) -> Post {
        let carried_on = kept
            .agent
            .as_ref()
            .is_some_and(|agent| self.continued.contains(agent))
            || kept.also.iter().any(|id| {
                id.strip_prefix("l:")
                    .is_some_and(|agent| self.continued.contains(agent))
            });
        let answering = kept.kind == PostKind::Chose
            && kept.sent_at.is_some()
            && kept.reply.is_none()
            && kept
                .chat
                .as_deref()
                .is_some_and(|session| chat::busy(portal, session));
        Post {
            id: kept.id.clone(),
            project: kept.project.clone(),
            kind: kept.kind,
            who: kept.who.clone(),
            title,
            body,
            at: kept.at,
            picture: kept.picture.clone(),
            link: kept.link.clone(),
            copy: kept.copy.clone(),
            replies: 0,
            votes: Votes { mine: None },
            tried: self.tried_of(kept),
            answer: kept.answer.clone(),
            details: kept.agent.clone().map(|number| Details {
                agent: Some(kept.who.clone()),
                number: Some(number),
            }),
            times: u64::from(kept.times.max(1)),
            taken_up: kept.kind == PostKind::Problem && carried_on,
            sent_at: kept.sent_at,
            problem: kept.problem.clone(),
            to: kept.to.clone(),
            reply: kept.reply.clone(),
            answering,
            changes: kept.changes.clone(),
            todos: kept.todos.clone(),
            install: kept.install.clone(),
        }
    }
}

/// The `Try this:` posts of finished agents' reports, newest first, as kept (no research or chat items).
pub(super) fn try_posts(portal: &Portal) -> Vec<Post> {
    let book = book(portal);
    let mut posts: Vec<Post> = book
        .shown(None)
        .filter(|kept| kept.kind == PostKind::Try)
        .map(|kept| book.listed(portal, kept))
        .collect();
    posts.sort_by_key(|post| Reverse(post.at));
    posts
}

/// What he said of each try, by its id: `opened` or `dismissed`, for those not taken back.
pub(super) fn tried_now(portal: &Portal) -> BTreeMap<String, String> {
    let book = book(portal);
    let mut tried = book.tried.clone();
    for kept in book.posts.values() {
        if let Some(result) = book.tried_of(kept) {
            tried.insert(kept.id.clone(), result);
        }
    }
    tried
}

/// One row of the list: a call that is open, which the page draws as a card, or a post.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Item {
    Call(Call),
    Post(Post),
}

/// Where a row's post comes from before it is drawn.
enum Origin {
    Stored,
    Post(Post),
    Call(Call),
}

/// One row before it is drawn: enough to filter, count, order and page it without cloning every post.
struct Row {
    at: u64,
    id: String,
    kind: PostKind,
    is_call: bool,
    tried: bool,
    origin: Origin,
}

impl Row {
    /// The tag of the row above the list that shows it.
    fn tag(&self) -> &'static str {
        if self.is_call {
            return "calls";
        }
        match self.kind {
            PostKind::Call | PostKind::Chose => "calls",
            PostKind::Try => "try",
            PostKind::Problem => "problem",
            PostKind::Job | PostKind::Ask => "mine",
            _ => "done",
        }
    }
}

/// Every row of the feed, a stored post, a research piece, an answered question, a landed change today or an open
/// call, once by id, and without asking the daemon. With `feed` (the Home feed), a stored done or problem post the feed
/// cannot show in plain words (`plain_kept`) is left out, and so is a legacy daily landed post, which the landing batch
/// posts replace; a project's own list still shows them. An answered question (a `chose` post) is in both and stays. A
/// question that is still open, or whose answer can still be undone, is not in the Home feed: NEEDS YOU holds it.
fn gather(portal: &Portal, project: Option<&str>, feed: bool) -> Vec<Row> {
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    {
        let book = book(portal);
        for kept in book
            .shown(project)
            .filter(|kept| kept.kind != PostKind::Note)
            .filter(|kept| !feed || !(kept.kind == PostKind::Landed && legacy_landed(&kept.id)))
            .filter(|kept| {
                !feed
                    || !matches!(kept.kind, PostKind::Done | PostKind::Problem)
                    || plain_kept(kept).is_some()
            })
        {
            rows.insert(
                kept.id.clone(),
                Row {
                    at: kept.at,
                    id: kept.id.clone(),
                    kind: kept.kind,
                    is_call: false,
                    tried: book.tried_of(kept).is_some(),
                    origin: Origin::Stored,
                },
            );
        }
    }
    // The research index in memory: one post per piece, whatever its age; tried marks an opened mock-up.
    let pieces = research::reports(portal, project);
    {
        let book = book(portal);
        for mut post in pieces {
            if post.kind == PostKind::Note || rows.contains_key(&post.id) {
                continue;
            }
            let tried = book.tried.get(&post.id).cloned();
            let is_tried = tried.is_some();
            post.tried = tried;
            rows.insert(
                post.id.clone(),
                Row {
                    at: post.at,
                    id: post.id.clone(),
                    kind: post.kind,
                    is_call: false,
                    tried: is_tried,
                    origin: Origin::Post(post),
                },
            );
        }
    }
    // Questions answered on the page or in the terminal.
    {
        let answered = calls::answered(portal);
        let book = book(portal);
        for call in answered {
            if project.is_some_and(|key| call.project != key) {
                continue;
            }
            if book.posts.contains_key(&call.id) {
                continue;
            }
            let post = chose(call);
            rows.insert(
                post.id.clone(),
                Row {
                    at: post.at,
                    id: post.id.clone(),
                    kind: post.kind,
                    is_call: false,
                    tried: false,
                    origin: Origin::Post(post),
                },
            );
        }
    }
    // Changes landed today, one row per landing batch, from the background read, even before they are stored. Today's
    // post replaces a stored row of the same id, so its changes and installed marks are the fresh ones.
    for one in today::landed_posts() {
        if project.is_some_and(|key| one.project != key) {
            continue;
        }
        for batch in &one.batches {
            let post = batch_post(&one.project, batch);
            let id = post.id.clone();
            rows.insert(
                id.clone(),
                Row {
                    at: post.at,
                    id,
                    kind: PostKind::Landed,
                    is_call: false,
                    tried: false,
                    origin: Origin::Post(post),
                },
            );
        }
    }
    // Installs of a build that replaced another, from the background read; a project's list has its own.
    for post in today::install_posts() {
        if project.is_some_and(|key| post.project != key) {
            continue;
        }
        rows.insert(
            post.id.clone(),
            Row {
                at: post.at,
                id: post.id.clone(),
                kind: PostKind::Install,
                is_call: false,
                tried: false,
                origin: Origin::Post(post),
            },
        );
    }
    // Open questions wait as calls rows in a project's Posts; on Home they stand in NEEDS YOU only, so the post kept of
    // an answer he took back, or one that did not go, gives way to the open question in both.
    for call in calls::open(portal) {
        let Some(key) = project else {
            rows.remove(&call.id);
            continue;
        };
        if call.project != key {
            continue;
        }
        let id = call.id.clone();
        rows.insert(
            id.clone(),
            Row {
                at: call.at,
                id,
                kind: PostKind::Call,
                is_call: true,
                tried: false,
                origin: Origin::Call(call),
            },
        );
    }
    rows.into_values().collect()
}

/// Every post, newest first; those of `project` when it is named. Open questions are not posts.
pub fn all(portal: &Portal, project: Option<&str>) -> Vec<Post> {
    let rows = gather(portal, project, false);
    let mut posts: Vec<Post> = Vec::new();
    {
        let book = book(portal);
        for row in rows {
            if row.is_call {
                continue;
            }
            match row.origin {
                Origin::Stored => {
                    if let Some(kept) = book.posts.get(&row.id) {
                        posts.push(book.post(portal, kept));
                    }
                }
                Origin::Post(post) => posts.push(post),
                Origin::Call(_) => {}
            }
        }
    }
    fill_counts(portal, &mut posts);
    posts.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    posts
}

/// The title of the last finished post of each of `projects`, as `one_line` cuts it: the first in the order of `all`
/// whose line has words. Only stored posts are finished work, since the other sources of `gather` make posts of other
/// kinds, and only the posts looked at are put in words. A project with none is left out.
pub(super) fn last_done(
    portal: &Portal,
    projects: &BTreeSet<&str>,
    one_line: fn(&str) -> String,
) -> BTreeMap<String, String> {
    let book = book(portal);
    let mut done: Vec<&Kept> = book
        .posts
        .values()
        .filter(|post| post.kind == PostKind::Done && projects.contains(post.project.as_str()))
        .collect();
    done.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    let mut titles = BTreeMap::new();
    for post in done {
        if titles.contains_key(&post.project) || wordless(post) {
            continue;
        }
        let (title, _) = promoted(post.kind, &post.who, &post.title, &post.body, post.v);
        let title = one_line(&title);
        if !title.is_empty() {
            titles.insert(post.project.clone(), title);
        }
    }
    titles
}

/// The post for a job's `l:<lane>` id: its own post, the stored post a repeat of it folded into, or a post built
/// from its archived run when Posts left the job out (a helper, a child or a scheduled job).
pub(super) fn job(portal: &Portal, lane: &str) -> Option<Post> {
    let id = format!("l:{lane}");
    if let Some(post) = all(portal, None).into_iter().find(|post| post.id == id) {
        return Some(post);
    }
    {
        let book = book(portal);
        if let Some(kept) = book
            .posts
            .values()
            .find(|kept| kept.also.iter().any(|also| also == &id))
        {
            return Some(book.post(portal, kept));
        }
    }
    let run = work::one_run(&portal.agent_dir, lane)?;
    let projects = shape::projects(portal);
    let key = run
        .workspace
        .as_deref()
        .and_then(|folder| shape::project_of(&projects, folder))
        .map(|project| project.key.clone())
        .unwrap_or_default();
    posts_of(portal, &key, &run)
        .into_iter()
        .find_map(|line| match line {
            Line::Post(kept) if kept.id == id => Some(kept),
            _ => None,
        })
        .map(|kept| book(portal).post(portal, &kept))
}

fn fill_counts(portal: &Portal, posts: &mut [Post]) {
    let ids: Vec<&str> = posts.iter().map(|post| post.id.as_str()).collect();
    let replies = feed_posts::reply_counts(portal, &ids);
    let mine = votes::mine(portal, &ids);
    drop(ids);
    for post in posts {
        post.replies = replies.get(&post.id).copied().unwrap_or(0);
        post.votes.mine = match mine.get(&post.id) {
            Some(&"up") => Some(Vote::Up),
            Some(&"down") => Some(Vote::Down),
            _ => None,
        };
    }
}

fn fill_item_counts(portal: &Portal, items: &mut [Item]) {
    let ids: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            Item::Post(post) => Some(post.id.clone()),
            Item::Call(_) => None,
        })
        .collect();
    let borrowed: Vec<&str> = ids.iter().map(String::as_str).collect();
    let replies = feed_posts::reply_counts(portal, &borrowed);
    let mine = votes::mine(portal, &borrowed);
    for item in items {
        if let Item::Post(post) = item {
            post.replies = replies.get(&post.id).copied().unwrap_or(0);
            post.votes.mine = match mine.get(&post.id) {
                Some(&"up") => Some(Vote::Up),
                Some(&"down") => Some(Vote::Down),
                _ => None,
            };
        }
    }
}

/// A call he answered, as the post that shows what he chose.
fn chose(call: Call) -> Post {
    Post {
        id: call.id,
        project: call.project,
        kind: PostKind::Chose,
        who: call.who,
        title: call.title,
        body: call.why,
        at: call.at,
        picture: call.picture,
        link: None,
        copy: None,
        replies: 0,
        votes: Votes { mine: None },
        tried: None,
        answer: call.answer,
        details: None,
        times: 1,
        taken_up: false,
        sent_at: call.sent_at,
        problem: call.problem,
        to: call.to,
        reply: call.reply,
        answering: call.answering,
        changes: Vec::new(),
        todos: Vec::new(),
        install: None,
    }
}

/// `GET /api/posts?project=`, with `tag` and `sort` (`calls`, `new`, `top`) as the buttons above the list set them,
/// `count` for how many rows, and the cursor: `after=<at>:<id>` for older rows, `since=<at>:<id>` for `{new}`; or
/// `?id=` for one post. Without `project` the order is newest first across every project.
fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    if let Some(relative) = ask.query.get("file") {
        return lane_file(portal, ask.id.unwrap_or_default(), relative);
    }
    if let Some(id) = ask.id {
        let post = find_post(portal, id)
            .ok_or_else(|| Refusal::Missing("There is no such post.".to_owned()))?;
        return Ok(Reply::Json(json!({ "post": post })));
    }
    let asked = |name: &str| ask.query.get(name).map(String::as_str);
    let mut rows = gather(portal, ask.project, ask.project.is_none());
    let mut look: Vec<Post> = Vec::new();
    {
        let book = book(portal);
        for row in rows
            .iter()
            .filter(|row| !row.is_call && row.kind == PostKind::Try && !row.tried)
        {
            match &row.origin {
                Origin::Stored => {
                    if let Some(kept) = book.posts.get(&row.id) {
                        look.push(book.listed(portal, kept));
                    }
                }
                Origin::Post(post) => {
                    let mut post = post.clone();
                    plain_words(&mut post);
                    look.push(post);
                }
                Origin::Call(_) => {}
            }
        }
    }
    look.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    look.truncate(LOOK);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::from([("all", rows.len())]);
    for row in &rows {
        *counts.entry(row.tag()).or_default() += 1;
    }
    if let Some(tag) = asked("tag").filter(|tag| *tag != "all") {
        rows.retain(|row| row.tag() == tag);
    }
    let sort = asked("sort").unwrap_or(if ask.project.is_none() {
        "new"
    } else {
        "calls"
    });
    let mut ranked: BTreeMap<String, (i8, usize)> = BTreeMap::new();
    if sort == "top" {
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        let votes_mine = votes::mine(portal, &ids);
        let replies = feed_posts::reply_counts(portal, &ids);
        for row in &rows {
            if row.is_call {
                ranked.insert(row.id.clone(), (0, 0));
                continue;
            }
            let vote = match votes_mine.get(row.id.as_str()) {
                Some(&"up") => 1,
                Some(&"down") => -1,
                _ => 0,
            };
            ranked.insert(
                row.id.clone(),
                (vote, replies.get(&row.id).copied().unwrap_or(0)),
            );
        }
    }
    match sort {
        "new" => rows.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id))),
        "top" => rows.sort_by(|a, b| {
            let ra = ranked.get(&a.id).copied().unwrap_or((0, 0));
            let rb = ranked.get(&b.id).copied().unwrap_or((0, 0));
            rb.cmp(&ra)
                .then_with(|| b.at.cmp(&a.at))
                .then_with(|| b.id.cmp(&a.id))
        }),
        _ => rows.sort_by(|a, b| {
            b.is_call
                .cmp(&a.is_call)
                .then_with(|| b.at.cmp(&a.at))
                .then_with(|| b.id.cmp(&a.id))
        }),
    }
    if let Some(since) = asked("since").and_then(Cursor::parse) {
        let fresh = if sort == "new" {
            rows.iter()
                .filter(|row| since.newer(row.at, &row.id))
                .count()
        } else {
            let cut = rows.iter().position(|row| row.id == since.id);
            match cut {
                Some(at) => at,
                None => rows
                    .iter()
                    .filter(|row| since.newer(row.at, &row.id))
                    .count(),
            }
        };
        return Ok(Reply::Json(json!({ "new": fresh })));
    }
    if let Some(after) = asked("after").and_then(Cursor::parse) {
        let cut = rows.iter().position(|row| row.id == after.id);
        rows = if sort == "new" {
            rows.into_iter()
                .filter(|row| after.older(row.at, &row.id))
                .collect()
        } else {
            match cut {
                Some(at) => rows.into_iter().skip(at + 1).collect(),
                None => rows
                    .into_iter()
                    .filter(|row| after.older(row.at, &row.id))
                    .collect(),
            }
        };
    }
    let count = asked("count")
        .and_then(|count| count.parse().ok())
        .unwrap_or(PAGE);
    let more = rows.len().saturating_sub(count);
    let page: Vec<Row> = rows.into_iter().take(count).collect();
    let next = if more > 0 {
        page.last().map(|row| Cursor::of(row.at, &row.id))
    } else {
        None
    };
    let mut items: Vec<Item> = Vec::new();
    {
        let book = book(portal);
        for row in page {
            match row.origin {
                Origin::Call(call) => items.push(Item::Call(call)),
                Origin::Post(mut post) => {
                    plain_words(&mut post);
                    items.push(Item::Post(post));
                }
                Origin::Stored => {
                    if let Some(kept) = book.posts.get(&row.id) {
                        items.push(Item::Post(book.listed(portal, kept)));
                    }
                }
            }
        }
    }
    fill_item_counts(portal, &mut items);
    for item in &mut items {
        match item {
            Item::Post(post) => show_post(post),
            Item::Call(call) => calls::shown_call(call),
        }
    }
    for post in &mut look {
        show_post(post);
    }
    let book = book(portal);
    let problems: Vec<String> = [&book.unread, &book.no_past]
        .into_iter()
        .filter_map(|text| text.clone())
        .collect();
    drop(book);
    Ok(Reply::Json(json!({
        "items": items,
        "next": next,
        "counts": counts,
        "more": more,
        "page": PAGE,
        "look": look,
        "problems": problems,
    })))
}

/// Whether a stored post has neither a title nor a body to show once `shown_words` has made them plain. Tries, landed
/// changes, the user's own jobs and questions, and answered posts always show.
fn wordless(post: &Kept) -> bool {
    if post.answer.is_some()
        || matches!(
            post.kind,
            PostKind::Try | PostKind::Landed | PostKind::Job | PostKind::Ask
        )
    {
        return false;
    }
    if !post.todos.is_empty() && !post.title.trim().is_empty() {
        return false;
    }
    let (title, body) = shown_words(post.kind, &post.who, &post.title, &post.body, post.v);
    title.is_empty() && body.is_empty()
}

/// A post's title and body in plain words, as a list row shows them: both cut and stripped, then promoted as
/// `promote` does. Nothing is written back.
fn shown_words(kind: PostKind, who: &str, title: &str, body: &str, v: u8) -> (String, String) {
    let title = super::words::markdown(title, super::words::TITLE);
    let body = super::words::markdown(body, super::words::BODY);
    match promote(kind, who, &title, &body, v) {
        Some((first, rest)) => (super::words::markdown(&first, super::words::TITLE), rest),
        None => (title, body),
    }
}

/// A stored done or problem post's title and body for a list row, or `None` when the feed shows it another
/// way: a post of another kind, a helper's job, or a post with no sentence a person can read. A goal post's title is
/// the goal; an older post takes its title from the first sentence of its body.
fn plain_kept(k: &Kept) -> Option<(String, String)> {
    if !matches!(k.kind, PostKind::Done | PostKind::Problem) {
        return None;
    }
    if super::words::helper_job(&k.who) {
        return None;
    }
    // A job built from its own words (v 1) keeps its stored title and result as they are.
    if k.v >= 1 {
        if k.title.trim().is_empty() {
            return None;
        }
        return Some((
            super::words::summary(&k.title, super::words::TITLE),
            k.body.clone(),
        ));
    }
    if k.goal {
        return Some((
            super::words::summary(&k.title, super::words::TITLE),
            k.body.clone(),
        ));
    }
    if !k.title.trim().is_empty() && k.title.trim() != k.who.trim() && super::words::plain(&k.title)
    {
        return Some((
            super::words::summary(&k.title, super::words::TITLE),
            k.body.clone(),
        ));
    }
    let (first, rest) = super::words::plain_split(&k.body)?;
    Some((
        super::words::summary(first.trim_end_matches('.').trim(), super::words::TITLE),
        rest.trim_start().to_owned(),
    ))
}

/// A post's title and body as stored, with a lane-name title promoted by `promote` and nothing cut or stripped.
fn promoted(kind: PostKind, who: &str, title: &str, body: &str, v: u8) -> (String, String) {
    promote(kind, who, title, body, v).unwrap_or_else(|| (title.to_owned(), body.to_owned()))
}

/// A done or problem post whose title is its lane's own name (`who`), or that name followed by `cannot go on` or
/// `stopped`, takes the first sentence of its body as its title and the rest as its body; a lane name with no body to
/// take from gives no title. `None` when the title is not a lane name, so a promoted title is not promoted again. A
/// post built from its job's own words (`v` 1 or later) names its job in the title, which may be the lane's name.
fn promote(kind: PostKind, who: &str, title: &str, body: &str, v: u8) -> Option<(String, String)> {
    if v >= 1 {
        return None;
    }
    let stop = matches!(kind, PostKind::Done | PostKind::Problem)
        && title
            .strip_prefix(who)
            .is_some_and(|rest| rest.starts_with(" cannot go on") || rest.starts_with(" stopped"));
    if title != who && !stop {
        return None;
    }
    Some(match sentence_end(body) {
        Some(end) => (
            body[..=end].to_owned(),
            body[end + 1..].trim_start().to_owned(),
        ),
        None => (body.to_owned(), String::new()),
    })
}

/// The index of the full stop that ends a body's first sentence: a `.` followed by a space, a line break or a tab.
fn sentence_end(body: &str) -> Option<usize> {
    body.match_indices('.')
        .map(|(at, _)| at)
        .find(|&at| body[at + 1..].starts_with(char::is_whitespace))
}

/// A post made outside the book (a research piece, an answered question, a landed change) in plain words, as a stored
/// post already is by `Book::post`.
fn plain_words(post: &mut Post) {
    let (title, _) = shown_words(post.kind, &post.who, &post.title, &post.body, 0);
    let (_, body) = promoted(post.kind, &post.who, &post.title, &post.body, 0);
    post.title = title;
    post.body = body;
}

/// A post as a list row shows it: its answer in plain words. Its title and body are plain already.
fn show_post(post: &mut Post) {
    post.answer = post
        .answer
        .as_deref()
        .map(|answer| super::words::summary(answer, super::words::ANSWER));
}

/// One post by id, from the feed's sources.
fn find_post(portal: &Portal, id: &str) -> Option<Post> {
    let stored = {
        let book = book(portal);
        book.posts.get(id).map(|kept| book.post(portal, kept))
    };
    let mut post = if let Some(post) = stored {
        post
    } else if let Some(mut post) = research::pieces(portal, None)
        .into_iter()
        .find(|post| post.id == id)
    {
        post.tried = book(portal).tried.get(id).cloned();
        post
    } else if let Some(call) = calls::answered(portal)
        .into_iter()
        .find(|call| call.id == id)
    {
        chose(call)
    } else if let Some(post) = today::landed_posts().iter().find_map(|one| {
        one.batches
            .iter()
            .map(|batch| batch_post(&one.project, batch))
            .find(|post| post.id == id)
    }) {
        post
    } else if let Some(post) = today::install_posts()
        .into_iter()
        .find(|post| post.id == id)
    {
        post
    } else {
        return None;
    };
    let ids = [post.id.as_str()];
    let replies = feed_posts::reply_counts(portal, &ids);
    let mine = votes::mine(portal, &ids);
    post.replies = replies.get(&post.id).copied().unwrap_or(0);
    post.votes.mine = match mine.get(&post.id) {
        Some(&"up") => Some(Vote::Up),
        Some(&"down") => Some(Vote::Down),
        _ => None,
    };
    Some(post)
}

/// Whether a stored id is an old daily landed post, `landed:<project>:<day>` with the day in milliseconds. A batch post's
/// id ends in its batch key (`batch-<n>`, `public-<n>`, `land-<n>`), never in digits alone. The feed does not show the
/// old ones; the landing batch posts replace them.
fn legacy_landed(id: &str) -> bool {
    id.starts_with("landed:")
        && id
            .rsplit(':')
            .next()
            .is_some_and(|last| !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The UTC calendar day of `ms` (milliseconds since the epoch) as `yyyymmdd`.
fn utc_day(ms: u64) -> String {
    // Howard Hinnant's `civil_from_days`, on days since 1970-01-01.
    let z = (ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}")
}

/// One landing batch as a post: the changes it counts, named in the body's first three. Its id carries the UTC day of
/// the batch, so a batch key that recurs on another day is a post of its own.
fn batch_post(project: &str, batch: &today::Batch) -> Post {
    let title = match batch.changes.len() {
        1 => "1 change landed".to_owned(),
        count => format!("{count} changes landed"),
    };
    // The changes are the list itself, so the body is empty; whether the installed build has them is the batch's mark.
    let installed = batch.installed == Some(true);
    Post {
        id: format!("landed:{}:{}:{}", project, utc_day(batch.first), batch.key),
        project: project.to_owned(),
        kind: PostKind::Landed,
        who: "landed".to_owned(),
        title,
        body: String::new(),
        at: batch.at,
        picture: None,
        link: None,
        copy: None,
        replies: 0,
        votes: Votes { mine: None },
        tried: None,
        answer: None,
        details: None,
        times: 1,
        taken_up: false,
        sent_at: None,
        problem: None,
        to: None,
        reply: None,
        answering: false,
        changes: batch.changes.clone(),
        todos: Vec::new(),
        install: Some(InstallState {
            installed,
            at: if installed {
                today::installed_at()
            } else {
                None
            },
        }),
    }
}

fn line(portal: &Portal, project: &Project) -> String {
    let waiting = calls::open(portal)
        .iter()
        .filter(|call| call.project == project.key)
        .count();
    if waiting > 0 {
        return format!("{waiting} to answer");
    }
    let answered = calls::answered(portal);
    let book = book(portal);
    let fresh = answered
        .iter()
        .filter(|call| call.project == project.key && !book.posts.contains_key(&call.id))
        .count();
    let stored = book.shown(Some(&project.key)).count();
    drop(book);
    match stored + fresh {
        0 => String::new(),
        posts => posts.to_string(),
    }
}

/// The posts a search finds: a stored post by its title, body, checklist and changes; today's landed and install posts
/// by their title and changes, once by link. Every query word must appear in the text, ignoring case.
fn find(portal: &Portal, words: &str) -> Vec<Hit> {
    let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let matches = |text: &str| {
        let text = text.to_lowercase();
        words.iter().all(|word| text.contains(word.as_str()))
    };
    let mut hits: Vec<Hit> = Vec::new();
    let mut links: BTreeSet<String> = BTreeSet::new();
    {
        let book = book(portal);
        let mut found: Vec<&Kept> = book
            .shown(None)
            .filter(|post| {
                let checklist = post.todos.iter().map(|todo| todo.text.as_str());
                let changes = post.changes.iter().map(|change| change.text.as_str());
                let text = std::iter::once(post.title.as_str())
                    .chain(std::iter::once(post.body.as_str()))
                    .chain(checklist)
                    .chain(changes)
                    .collect::<Vec<_>>()
                    .join(" ");
                matches(&text)
            })
            .collect();
        found.sort_by_key(|post| Reverse(post.at));
        for post in found {
            let (title, sub) = shown_words(post.kind, &post.who, &post.title, &post.body, post.v);
            let link = format!("#post/{}", post.id);
            links.insert(link.clone());
            hits.push(Hit {
                kind: "post",
                title,
                sub,
                link,
            });
        }
    }
    let mut fresh: Vec<Post> = Vec::new();
    for one in today::landed_posts() {
        for batch in &one.batches {
            fresh.push(batch_post(&one.project, batch));
        }
    }
    fresh.extend(today::install_posts());
    fresh.sort_by_key(|post| Reverse(post.at));
    for post in fresh {
        let changes: Vec<&str> = post
            .changes
            .iter()
            .map(|change| change.text.as_str())
            .collect();
        if !matches(&format!("{} {}", post.title, changes.join(" "))) {
            continue;
        }
        let link = format!("#post/{}", post.id);
        if links.insert(link.clone()) {
            hits.push(Hit {
                kind: "post",
                title: post.title,
                sub: changes.join("; "),
                link,
            });
        }
    }
    hits
}

/// `post` {project, kind: job|ask, text}: sends it to the project's chat and keeps it. The answer comes back under it.
fn act_post(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let text = field(say, "text").unwrap_or_default().trim();
    if text.is_empty() {
        return Err(Refusal::Bad("Write what you want first.".to_owned()));
    }
    let kind = match field(say, "kind") {
        Some("job") => PostKind::Job,
        Some("ask") => PostKind::Ask,
        _ => {
            return Err(Refusal::Bad(
                "Say whether it is a job or a question.".to_owned(),
            ));
        }
    };
    let key = field(say, "project").unwrap_or_default();
    if !shape::projects(portal)
        .iter()
        .any(|project| project.key == key)
    {
        return Err(Refusal::Missing("There is no such project.".to_owned()));
    }
    let (title, body) = text.split_once('\n').unwrap_or((text, ""));
    let at = now_ms();
    let kept = {
        let mut book = book(portal);
        let mut number = at;
        while book.posts.contains_key(&format!("p:{number}")) {
            number += 1;
        }
        let kept = Kept {
            id: format!("p:{number}"),
            project: key.to_owned(),
            kind,
            who: "you".to_owned(),
            title: title.trim().to_owned(),
            body: body.trim().to_owned(),
            at,
            link: None,
            copy: None,
            agent: None,
            times: 1,
            also: Vec::new(),
            answer: None,
            sent_at: None,
            problem: None,
            to: None,
            reply: None,
            chat: None,
            goal: false,
            changes: Vec::new(),
            commits: Vec::new(),
            picture: None,
            todos: Vec::new(),
            install: None,
            v: 0,
        };
        // Kept before it is sent, so an answer always has its post.
        book.add(vec![Line::Post(kept.clone())]).map_err(not_kept)?;
        kept
    };
    portal.changes.touch(TAB.name);
    let back = Thread {
        post: kept.id.clone(),
        parent: None,
        part: None,
    };
    // The post stands even when the chat can't be reached: the page says why, and he can reply under it to ask again.
    let why = match chat::ask(portal, key, text, back) {
        Ok(()) => None,
        Err(Refusal::Bad(why) | Refusal::Missing(why) | Refusal::Down(why)) => Some(why),
    };
    let offer = why.as_deref().and_then(chat::offer);
    Ok(json!({ "id": kept.id, "why": why, "offer": offer }))
}

/// `tried` {id, result}: what he said of something to try, for a try post or for a mock-up or chat line of the try
/// list. `opened` or `dismissed` takes it off the list for good; no result takes it back, as for posts.
fn act_tried(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let id = field(say, "id").unwrap_or_default().to_owned();
    let result = field(say, "result")
        .map(str::trim)
        .filter(|result| !result.is_empty())
        .map(str::to_owned);
    let kept = {
        let book = book(portal);
        book.posts
            .get(&id)
            .is_some_and(|post| post.kind == PostKind::Try)
            || book.tried.contains_key(&id)
    };
    if !kept && !tries::all(portal).iter().any(|post| post.id == id) {
        return Err(Refusal::Missing(
            "There is nothing to try by that name.".to_owned(),
        ));
    }
    book(portal)
        .add(vec![Line::Tried { id, result }])
        .map_err(not_kept)?;
    portal.changes.touch(TAB.name);
    Ok(json!({}))
}

fn field<'a>(say: &'a Say, name: &str) -> Option<&'a str> {
    say.body.get(name).and_then(Value::as_str)
}

fn not_kept(error: io::Error) -> Refusal {
    Refusal::Down(format!("This could not be kept on this Mac: {error}."))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Keeps the list up to date for as long as the page is served.
fn start(portal: &Arc<Portal>) {
    let portal = Arc::clone(portal);
    let look = Duration::from_millis(portal.settings.sample_ms);
    thread::spawn(move || {
        let mut last: Option<Arc<PanelState>> = None;
        let mut tried_at: Option<Instant> = None;
        loop {
            if let Some(state) = portal.feed.now() {
                if last.as_ref().is_none_or(|last| !Arc::ptr_eq(last, &state)) {
                    let projects = shape::projects(&portal);
                    let scheduled = scheduled(&state);
                    read_past(&portal, &projects, &scheduled);
                    read_live(&portal, &state, &projects, &scheduled);
                    last = Some(state);
                }
                let with_tries = tried_at.is_none_or(|at| at.elapsed() >= TRIES_EVERY);
                sync_feed(&portal, with_tries);
                if with_tries {
                    tried_at = Some(Instant::now());
                }
            }
            thread::sleep(look);
        }
    });
}

/// Brings the feed's own sources in: answered questions, today's landed changes and chat tries.
fn sync_feed(portal: &Portal, with_tries: bool) {
    sync_answered(portal);
    sync_landed(portal);
    sync_rebuilt(portal);
    if with_tries {
        sync_chat_tries(portal);
    }
}

fn record(portal: &Portal, lines: Vec<Line>, what: &str) {
    record_checked(portal, lines, Vec::new(), what);
}

/// Keeps each answered question once by id, with its answer and how far it got, so it stays when the inbox drops it.
/// An answer taken back, whose question is open again or ran out or was dismissed, is withdrawn.
fn sync_answered(portal: &Portal) {
    let answered = calls::answered(portal);
    let answered_ids: BTreeSet<&str> = answered.iter().map(|call| call.id.as_str()).collect();
    let mut lines = Vec::new();
    {
        let book = book(portal);
        for call in &answered {
            let answer = call.answer.clone();
            if let Some(old) = book.posts.get(&call.id) {
                let answer = call.answer.clone().or_else(|| old.answer.clone());
                let problem = call.problem.clone();
                let sent_at = if problem.is_some() {
                    None
                } else {
                    call.sent_at.or(old.sent_at)
                };
                // `call.sent_at` is the settled line's `answered_at_ms`: the post moves to it, and never backwards.
                let at = call.sent_at.map_or(old.at, |sent| sent.max(old.at));
                let to = call.to.clone().or_else(|| old.to.clone());
                let reply = call.reply.clone().or_else(|| old.reply.clone());
                let chat = call.chat.clone().or_else(|| old.chat.clone());
                let changed = old.kind != PostKind::Chose
                    || old.at != at
                    || old.answer != answer
                    || old.sent_at != sent_at
                    || old.problem != problem
                    || old.to != to
                    || old.reply != reply
                    || old.chat != chat
                    || old.title != call.title
                    || old.body != call.why
                    || old.who != call.who
                    || old.project != call.project;
                if changed {
                    let mut next = old.clone();
                    next.kind = PostKind::Chose;
                    next.at = at;
                    next.answer = answer;
                    next.sent_at = sent_at;
                    next.problem = problem;
                    next.to = to;
                    next.reply = reply;
                    next.chat = chat;
                    next.title = call.title.clone();
                    next.body = call.why.clone();
                    next.who = call.who.clone();
                    next.project = call.project.clone();
                    lines.push(Line::Post(next));
                }
            } else if !book.seen.contains(&call.id) {
                let mut kept = Kept::plain(
                    call.id.clone(),
                    call.project.clone(),
                    PostKind::Chose,
                    call.who.clone(),
                    call.title.clone(),
                    call.why.clone(),
                    call.at,
                );
                kept.answer = answer;
                kept.sent_at = call.sent_at;
                kept.problem = call.problem.clone();
                kept.to = call.to.clone();
                kept.reply = call.reply.clone();
                kept.chat = call.chat.clone();
                lines.push(Line::Post(kept));
            }
        }
        // A stored answer goes when its question is still in the inbox and not answered, and no answer of it is on its
        // way (those are in `answered`). A question the inbox has pruned keeps its post.
        let state = portal.feed.now();
        if let Some(inbox) = state.as_ref().and_then(|state| state.inbox.as_ref()) {
            for post in book
                .posts
                .values()
                .filter(|post| post.kind == PostKind::Chose)
            {
                let Some(id) = post.id.strip_prefix("q:") else {
                    continue;
                };
                let Some(line) = inbox
                    .items
                    .iter()
                    .chain(&inbox.settled)
                    .find(|line| line.id == id)
                else {
                    continue;
                };
                if line.state != InboxLineState::Answered
                    && !answered_ids.contains(post.id.as_str())
                {
                    lines.push(Line::Withdrawn {
                        id: post.id.clone(),
                    });
                }
            }
        }
    }
    record(portal, lines, "Answers");
}

/// Keeps one post per landing batch, and updates it when its title, body, time or changes differ.
fn sync_landed(portal: &Portal) {
    let landed = today::landed_posts();
    let mut lines = Vec::new();
    let mut current = BTreeSet::new();
    let waiting: Vec<Kept> = {
        let book = book(portal);
        for one in &landed {
            for batch in &one.batches {
                let post = batch_post(&one.project, batch);
                current.insert(post.id.clone());
                let changed = book.posts.get(&post.id).is_none_or(|old| {
                    old.title != post.title
                        || old.body != post.body
                        || old.at != post.at
                        || old.changes != post.changes
                        || old.install != post.install
                        || old.v != 1
                });
                if changed {
                    let mut kept = Kept::plain(
                        post.id,
                        one.project.clone(),
                        PostKind::Landed,
                        "landed".to_owned(),
                        post.title,
                        post.body,
                        post.at,
                    );
                    kept.changes = post.changes;
                    kept.commits = batch.commits.clone();
                    kept.install = post.install;
                    kept.v = 1;
                    lines.push(Line::Post(kept));
                }
            }
        }
        book.posts
            .values()
            .filter(|kept| {
                kept.kind == PostKind::Landed
                    && kept.install.as_ref().is_some_and(|state| !state.installed)
                    && !kept.changes.is_empty()
                    && !current.contains(&kept.id)
            })
            .cloned()
            .collect()
    };
    // A batch may leave today's list before the build that has it is installed.
    let projects = if waiting.is_empty() {
        Vec::new()
    } else {
        shape::projects(portal)
    };
    for mut kept in waiting {
        // A post kept by this build lists its commits; an older one is checked by the commit its lines link to.
        let shas: Vec<String> = if !kept.commits.is_empty() {
            kept.commits.clone()
        } else {
            let linked: Option<Vec<String>> = kept
                .changes
                .iter()
                .map(|change| {
                    let (_, sha) = change.link.as_deref()?.rsplit_once("/commit/")?;
                    (sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| sha.to_owned())
                })
                .collect();
            match linked {
                Some(shas) => shas,
                None => continue,
            }
        };
        if let Some((_, at)) = today::installed_holds(&projects, &kept.project, &shas) {
            kept.install = Some(InstallState {
                installed: true,
                at: Some(at),
            });
            kept.v = 1;
            lines.push(Line::Post(kept));
        }
    }
    record(portal, lines, "Landed changes");
}

/// Rebuilds each stored done or problem post kept before its job's own words were read (`v` 0), from the agent's run,
/// once per agent. The run is read from the archive, else from the live daemon's lane row, which knows
/// a lane the archive has no row for yet. A post whose run cannot be read is left as it is, and a daemon that is down
/// is asked again with the next document.
fn sync_rebuilt(portal: &Portal) {
    let stale: BTreeMap<String, (String, u64)> = {
        let book = book(portal);
        book.posts
            .values()
            .filter(|kept| match kept.kind {
                PostKind::Done | PostKind::Problem => kept.v == 0,
                // A store from before the work card: a try of a job kept alone gets its job's card rebuilt beside it.
                PostKind::Try => kept.agent.as_deref().is_some_and(|lane| {
                    !book.posts.contains_key(&format!("l:{lane}"))
                }),
                _ => false,
            })
            .filter_map(|kept| {
                kept.agent
                    .as_ref()
                    .map(|lane| (lane.clone(), (kept.project.clone(), kept.at)))
            })
            .filter(|(lane, _)| !book.reread.contains(lane))
            .collect()
    };
    let mut lines = Vec::new();
    let mut checked = Vec::new();
    for (lane, (project, old_at)) in stale {
        let run = match work::one_run(portal.agent_dir.as_path(), &lane) {
            Some(run) => run,
            None => {
                let row = match portal.daemon.call(Op::Lanes(Lanes {
                    lane: Some(lane.clone()),
                    running_or_under: None,
                })) {
                    Ok(ServerMsg::Lanes { lanes, .. }) => {
                        lanes.into_iter().find(|row| row.lane == lane)
                    }
                    Ok(_) | Err(Refusal::Bad(_) | Refusal::Missing(_)) => None,
                    // Asked again with the next document.
                    Err(Refusal::Down(_)) => break,
                };
                // An agent that handed in its report while its helpers run has not ended: asked again later.
                if row.as_ref().is_some_and(|row| row.held) {
                    continue;
                }
                let run = row.and_then(|row| {
                    // The live row holds the report's first line only, so the whole report is read from its transcript.
                    let whole = row.transcript.as_deref().and_then(work::full_report);
                    let report = whole.or(row.report);
                    let end = work::end(row.state.as_str(), report.as_deref())?;
                    Some(Run {
                        lane: row.lane,
                        name: row.label,
                        end,
                        at: row.settled_at.unwrap_or(old_at),
                        report: report.unwrap_or_default(),
                        error: row.error,
                        transcript: row.transcript.map(|path| path.display().to_string()),
                        workspace: lane_workspace(portal, &lane)
                            .map(|dir| dir.display().to_string()),
                    })
                });
                // A lane the daemon has no ended row for is definitive: it is not asked again.
                let Some(run) = run else {
                    checked.push(lane);
                    continue;
                };
                run
            }
        };
        lines.extend(posts_of(portal, &project, &run));
        checked.push(lane);
    }
    record_checked(portal, lines, checked, "Older posts");
}

/// Marks a rebuild only after its posts are kept. A lost mark just means another look next time.
fn record_checked(portal: &Portal, lines: Vec<Line>, checked: Vec<String>, what: &str) {
    if lines.is_empty() && checked.is_empty() {
        return;
    }
    let mut book = book(portal);
    if let Err(error) = book.add(lines) {
        book.no_past = Some(format!("{what} could not be kept on this Mac: {error}."));
        drop(book);
        portal.changes.touch(TAB.name);
        return;
    }
    if !checked.is_empty() {
        book.reread.extend(checked);
        if let Ok(bytes) = serde_json::to_vec(&book.reread) {
            let _ = portal.save(REREAD, &bytes);
        }
    }
    drop(book);
    portal.changes.touch(TAB.name);
}

/// Keeps a chat's `Try this:` line once by id so it stays in the feed after the try list lets it go.
fn sync_chat_tries(portal: &Portal) {
    let found = tries::chat_for_store(portal);
    if found.is_empty() {
        return;
    }
    let mut lines = Vec::new();
    {
        let book = book(portal);
        for post in found {
            if book.seen.contains(&post.id) {
                continue;
            }
            let who = if post.who.is_empty() {
                "chat".to_owned()
            } else {
                post.who
            };
            let mut kept = Kept::plain(
                post.id,
                post.project,
                PostKind::Try,
                who,
                post.title,
                post.body,
                post.at,
            );
            kept.link = post.link;
            kept.copy = post.copy;
            lines.push(Line::Post(kept));
        }
    }
    record(portal, lines, "Things to try");
}

/// The names of the jobs that run to a timer.
pub(super) fn scheduled(state: &PanelState) -> BTreeSet<String> {
    let schedules = state.fleet.iter().flat_map(|fleet| &fleet.schedules);
    schedules
        .map(|schedule| {
            schedule
                .label
                .clone()
                .unwrap_or_else(|| schedule.id.clone())
        })
        .collect()
}

/// Reads the past of every project whose past has not been read, once each.
fn read_past(portal: &Portal, projects: &[Project], scheduled: &BTreeSet<String>) {
    let new: Vec<&Project> = {
        let book = book(portal);
        projects
            .iter()
            .filter(|project| {
                project
                    .folders
                    .iter()
                    .any(|folder| !book.folders.contains(folder))
            })
            .collect()
    };
    if new.is_empty() {
        return;
    }
    let mut owner: BTreeMap<String, &str> = BTreeMap::new();
    for project in &new {
        for folder in &project.folders {
            owner.insert(folder.clone(), &project.key);
            owner.insert(work::folder_name(folder), &project.key);
        }
    }
    let owner_of = |one: &work::Listed| {
        let folder = one.folder.as_deref().unwrap_or(&one.workspace);
        owner
            .get(folder)
            .or_else(|| owner.get(&one.workspace))
            .copied()
    };
    let mut failed = None;
    let mut asked: Vec<String> = Vec::new();
    let read = work::past(
        &portal.agent_dir,
        scheduled,
        |one| {
            // An agent that runs on, or one with nothing to read yet, is left to the live document.
            let wanted = one.ended
                && owner_of(one).is_some()
                && book(portal).looked.insert(one.lane.clone());
            if wanted {
                asked.push(one.lane.clone());
            }
            wanted
        },
        |runs| {
            let lines = runs
                .iter()
                .filter_map(|(one, run)| Some(posts_of(portal, owner_of(one)?, run)))
                .flatten()
                .collect();
            if let Err(error) = book(portal).add(lines) {
                failed = Some(error.to_string());
            }
            portal.changes.touch(TAB.name);
        },
    );
    let mut book = book(portal);
    let why = match (read, failed) {
        (Ok(timers), None) => {
            book.timers = timers;
            book.folders.extend(
                new.iter()
                    .flat_map(|project| project.folders.iter().cloned()),
            );
            book.no_past = None;
            return;
        }
        (Ok(_), Some(error)) => format!("Older work could not be kept on this Mac: {error}."),
        (Err(error), _) => format!("Older work can't be read just now: {error}."),
    };
    book.no_past = Some(why);
    // The next document reads it again: only the agents whose posts are kept stay looked at.
    let kept: BTreeSet<String> = book
        .posts
        .values()
        .flat_map(|post| {
            post.agent.iter().cloned().chain(
                post.also
                    .iter()
                    .filter_map(|id| id.strip_prefix("l:").map(str::to_owned)),
            )
        })
        .collect();
    for lane in asked.iter().filter(|lane| !kept.contains(*lane)) {
        book.looked.remove(lane);
    }
}

/// Makes the posts of the agents that ended since the last look, each from the agent's own full report.
fn read_live(
    portal: &Portal,
    state: &PanelState,
    projects: &[Project],
    scheduled: &BTreeSet<String>,
) {
    let mut lines = Vec::new();
    let mut checked = Vec::new();
    // One lock covers the lanes passed by. It is let go before an agent is asked about and its files are read.
    let mut held: Option<MutexGuard<'static, Book>> = None;
    for lane in state.lanes.iter().flatten() {
        let list = held.get_or_insert_with(|| book(portal));
        if let Some(from) = &lane.revived_from {
            let stopped =
                list.posts.contains_key(&format!("l:{from}")) && !list.continued.contains(from);
            if stopped {
                lines.push(Line::Continued {
                    agent: from.clone(),
                });
            }
        }
        let own = lane.parent.is_none()
            && lane.depth == 0
            && !lane.is_peer()
            && !work::is_helper(&lane.seat);
        let named = lane
            .label
            .as_ref()
            .is_some_and(|name| scheduled.contains(name));
        let project = lane
            .project
            .as_deref()
            .and_then(|folder| shape::project_of(projects, folder));
        let (true, false, Some(project), Some(at)) = (own, named, project, lane.settled_ms) else {
            continue;
        };
        // A lane looked at before is passed by, unless its stored post is an old done or problem post (`v` 0) that
        // its run has not rebuilt yet.
        if list.timers.contains(&lane.seat) {
            continue;
        }
        let rebuild = !list.reread.contains(&lane.id)
            && (list
                .posts
                .get(&format!("l:{}", lane.id))
                .is_some_and(|kept| {
                    matches!(kept.kind, PostKind::Done | PostKind::Problem) && kept.v == 0
                })
                || list.posts.contains_key(&format!("t:{}", lane.id))
                    && !list.posts.contains_key(&format!("l:{}", lane.id)));
        if list.looked.contains(&lane.id) && !rebuild {
            continue;
        }
        held = None;
        // The live document holds a report's first bytes only.
        let row = match portal.daemon.call(Op::Lanes(Lanes {
            lane: Some(lane.id.clone()),
            running_or_under: None,
        })) {
            Ok(ServerMsg::Lanes { lanes, .. }) => lanes.into_iter().find(|row| row.lane == lane.id),
            Ok(_) | Err(Refusal::Bad(_) | Refusal::Missing(_)) => None,
            // Asked again with the next document.
            Err(Refusal::Down(_)) => break,
        };
        // An agent that handed in its report while its helpers run has not ended.
        if row.as_ref().is_some_and(|row| row.held) {
            continue;
        }
        book(portal).looked.insert(lane.id.clone());
        if rebuild {
            checked.push(lane.id.clone());
        }
        let Some(row) = row.filter(|row| row.successor.is_none()) else {
            continue;
        };
        // The row holds the report's first line only (`report_clip`), so a `Try this:` line further down the
        // report is missing from it. The whole report is its transcript's, read the way the archive fills
        // `lane_runs.report`; a lane whose transcript cannot be read keeps the row's line.
        let whole = row.transcript.as_deref().and_then(work::full_report);
        let report = whole.or(row.report);
        let Some(end) = work::end(row.state.as_str(), report.as_deref()) else {
            continue;
        };
        let run = Run {
            lane: row.lane,
            name: row.label,
            end,
            at,
            report: report.unwrap_or_default(),
            error: row.error,
            transcript: row.transcript.map(|path| path.display().to_string()),
            workspace: lane_workspace(portal, &lane.id).map(|dir| dir.display().to_string()),
        };
        lines.extend(posts_of(portal, &project.key, &run));
    }
    drop(held);
    record_checked(portal, lines, checked, "New posts");
}

fn posts_of(portal: &Portal, project: &str, run: &Run) -> Vec<Line> {
    let who = run
        .name
        .as_deref()
        .map_or_else(|| "An agent".to_owned(), work::spoken);
    work::pieces(run)
        .into_iter()
        .map(|piece| {
            let web = |link: &String| link.starts_with("https://") || link.starts_with("http://");
            let (link, copy) = if piece.link.as_ref().is_some_and(web) {
                (piece.link, None)
            } else {
                (None, piece.link)
            };
            let (kind, title, body, goal, picture_url, page_url, todos) = match piece.kind {
                "try" => (
                    PostKind::Try,
                    piece.title,
                    piece.body,
                    false,
                    None,
                    None,
                    Vec::new(),
                ),
                other => {
                    let kind = if other == "problem" {
                        PostKind::Problem
                    } else {
                        PostKind::Done
                    };
                    let transcript = run.transcript.as_deref().filter(|path| !path.is_empty());
                    let goal_line = transcript.and_then(|path| agents::goal_of(Path::new(path)));
                    let workspace = run_workspace(portal, run);
                    let checklist = transcript
                        .and_then(session_todos)
                        .unwrap_or_else(|| workspace.as_deref().map(todos_of).unwrap_or_default());
                    let (page, picture) = workspace.as_deref().map_or((None, None), |root| {
                        let files = workspace_files(root);
                        let page =
                            named_file(&run.report, root, &files, |file| file.ends_with(".html"));
                        let picture = named_file(&run.report, root, &files, is_picture);
                        (page, picture)
                    });
                    let (title, body, goal) =
                        job_words(run, goal_line.as_deref(), &piece.title, &piece.body);
                    (
                        kind,
                        title,
                        body,
                        goal,
                        picture.as_deref().map(|file| file_address(&piece.id, file)),
                        page.as_deref().map(|file| file_address(&piece.id, file)),
                        checklist,
                    )
                }
            };
            // The page beats a pull request link, and a picture stands in when there is neither.
            let link = page_url.or(link).or_else(|| picture_url.clone());
            Line::Post(Kept {
                id: piece.id,
                project: project.to_owned(),
                kind,
                who: who.clone(),
                title,
                body,
                at: run.at,
                link,
                copy,
                agent: Some(run.lane.clone()),
                times: 1,
                also: Vec::new(),
                answer: None,
                sent_at: None,
                problem: None,
                to: None,
                reply: None,
                chat: None,
                goal,
                changes: Vec::new(),
                commits: Vec::new(),
                picture: picture_url,
                todos,
                install: None,
                v: 1,
            })
        })
        .collect()
}

/// A finished job's title, body and whether its title is the goal, in the job's own words. The title is the job's name
/// with its goal, else the first sentence of its result, else the piece's title. The body is the first two sentences of
/// the result, else the piece's body. A meta sentence (one about the report itself) is never a title or a result.
fn job_words(
    run: &Run,
    goal_line: Option<&str>,
    piece_title: &str,
    piece_body: &str,
) -> (String, String, bool) {
    let results: Vec<String> = super::words::result_sentences(&run.report, 2)
        .into_iter()
        .filter(|sentence| !super::words::is_meta_sentence(sentence))
        .collect();
    let body = if results.is_empty() {
        unmeta(piece_body)
    } else {
        results.join(" ")
    };
    let name = work::spoken(run.name.as_deref().unwrap_or_default());
    match super::words::job_title(&name, goal_line) {
        Some(title) => (
            super::words::summary(&title, super::words::TITLE),
            body,
            true,
        ),
        None => {
            let first = super::words::result_sentences(&run.report, 1)
                .into_iter()
                .find(|sentence| !super::words::is_meta_sentence(sentence));
            let title = match first {
                Some(first) => {
                    super::words::summary(first.trim_end_matches('.').trim(), super::words::TITLE)
                }
                None => unmeta(piece_title),
            };
            (title, body, false)
        }
    }
}

/// `text`, or nothing when it is a meta sentence.
fn unmeta(text: &str) -> String {
    if super::words::is_meta_sentence(text) {
        String::new()
    } else {
        text.to_owned()
    }
}

/// The workspace a run's job ran in: the run's own folder when it is one, else the lane's.
fn run_workspace(portal: &Portal, run: &Run) -> Option<PathBuf> {
    run.workspace
        .as_deref()
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .or_else(|| lane_workspace(portal, &run.lane))
}

/// The workspace folder of a lane: the archive's folder for it when that is a folder, else `wt` under the lane's folder
/// in `lanes.workspaceDir` (`lanes` under the agent folder when that is empty). `None` when neither is a folder.
fn lane_workspace(portal: &Portal, lane: &str) -> Option<PathBuf> {
    let archived = work::workspace_for_lane(portal.agent_dir.as_path(), lane)
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir());
    archived.or_else(|| {
        let folder = portal.settings.lanes_dir.as_str();
        let root = if folder.is_empty() {
            portal.agent_dir.join("lanes")
        } else {
            portal.agent_dir.join(folder)
        };
        let dir = root.join(lane).join("wt");
        dir.is_dir().then_some(dir)
    })
}

/// The files under `root` as `/`-joined paths relative to it, sorted. Hidden entries, `node_modules` and symlinks are
/// skipped.
fn workspace_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') || name == "node_modules" {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file()
                && let Ok(relative) = path.strip_prefix(root)
            {
                found.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

/// Whether a file name is a picture the portal shows: png, jpg, jpeg, webp or gif.
fn is_picture(file: &str) -> bool {
    file.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif"
        )
    })
}

/// The first workspace file of this kind the report names. `files` holds sorted paths relative to the workspace.
fn named_file(
    report: &str,
    root: &Path,
    files: &[String],
    kind: impl Fn(&str) -> bool,
) -> Option<String> {
    report
        .split(|c: char| c.is_whitespace() || "()<>[]:\"'`,;".contains(c))
        .map(|word| word.trim_end_matches('.'))
        .filter(|word| kind(word))
        .find_map(|word| {
            let relative = match Path::new(word).strip_prefix(root) {
                Ok(inside) => inside.to_string_lossy().into_owned(),
                Err(_) => word.strip_prefix("./").unwrap_or(word).to_owned(),
            };
            files.binary_search(&relative).ok().map(|_| relative)
        })
}

#[derive(Deserialize)]
struct Phase {
    tasks: Vec<Task>,
}

#[derive(Deserialize)]
struct Task {
    content: String,
    status: String,
    blocker: Option<String>,
}

/// The last checklist the job saved, even if its workspace has since been cleared or used again.
/// An empty checklist is its own answer, not a reason to look in the workspace.
fn session_todos(path: &str) -> Option<Vec<TodoLine>> {
    let mut reader = BufReader::new(fs::File::open(path).ok()?);
    let mut line = Vec::new();
    let mut last = None;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        if !std::str::from_utf8(&line).is_ok_and(|text| text.contains(r#""toolName":"todo""#)) {
            continue;
        }
        let Ok(mut entry) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let message = &entry["message"];
        if entry["type"] == "message"
            && message["role"] == "toolResult"
            && message["toolName"] == "todo"
            && message["isError"].as_bool() != Some(true)
            && message["details"]["phases"].is_array()
        {
            last = Some(entry["message"]["details"]["phases"].take());
        }
    }
    Some(todo_lines(serde_json::from_value(last?).ok()?))
}

/// The checklist in a workspace's `.frank/todo.json` when the session has none.
fn todos_of(root: &Path) -> Vec<TodoLine> {
    #[derive(Deserialize)]
    struct File {
        version: u32,
        phases: Vec<Phase>,
    }
    let Ok(bytes) = fs::read(root.join(".frank").join("todo.json")) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_slice::<File>(&bytes) else {
        return Vec::new();
    };
    if file.version != 1 {
        return Vec::new();
    }
    todo_lines(file.phases)
}

/// A post shows failed tasks first, then left, done and dropped.
fn todo_lines(phases: Vec<Phase>) -> Vec<TodoLine> {
    let mut lines: Vec<TodoLine> = phases
        .into_iter()
        .flat_map(|phase| phase.tasks)
        .filter_map(|task| {
            let text = super::words::summary(&task.content, 160);
            if text.is_empty() {
                return None;
            }
            let (state, blocker) = match task.status.as_str() {
                "blocked" => (
                    "failed",
                    task.blocker
                        .map(|blocker| super::words::summary(&blocker, 160))
                        .filter(|blocker| !blocker.is_empty()),
                ),
                "pending" | "in_progress" => ("left", None),
                "completed" => ("done", None),
                "abandoned" => ("dropped", None),
                _ => return None,
            };
            Some(TodoLine {
                text,
                state: state.to_owned(),
                blocker,
            })
        })
        .collect();
    lines.sort_by_key(|line| match line.state.as_str() {
        "failed" => 0,
        "left" => 1,
        "done" => 2,
        _ => 3,
    });
    lines
}

/// `GET /api/posts/<id>/<file>`: a file of the workspace a finished job's post names, so its page can load its own
/// pictures and styles. Only a stored done or problem post of a lane (`l:<lane>`) serves files, and only a regular file
/// inside the lane's workspace, named by a relative path with no hidden part, `..`, root or link.
fn lane_file(portal: &Portal, id: &str, relative: &str) -> Result<Reply, Refusal> {
    let job = book(portal)
        .posts
        .get(id)
        .is_some_and(|kept| matches!(kept.kind, PostKind::Done | PostKind::Problem));
    let lane = id
        .strip_prefix("l:")
        .filter(|_| job)
        .ok_or_else(not_a_file)?;
    let workspace = lane_workspace(portal, lane).ok_or_else(not_a_file)?;
    let plain = !relative.is_empty()
        && Path::new(relative)
            .components()
            .all(|part| matches!(part, Component::Normal(name) if !name.to_string_lossy().starts_with('.')));
    if !plain {
        return Err(not_a_file());
    }
    let path = workspace.join(relative);
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Err(not_a_file());
    }
    let root = fs::canonicalize(&workspace)
        .map_err(|error| Refusal::Down(format!("That folder cannot be read: {error}")))?;
    let inside = fs::canonicalize(&path)
        .map_err(|error| Refusal::Down(format!("That file cannot be read: {error}")))?;
    if !inside.starts_with(&root) {
        return Err(not_a_file());
    }
    let data = fs::read(&inside)
        .map_err(|error| Refusal::Down(format!("That file cannot be read: {error}")))?;
    Ok(Reply::Bytes {
        kind: file_kind(&inside),
        data,
    })
}

fn not_a_file() -> Refusal {
    Refusal::Missing("That file is not one to open from here.".to_owned())
}

/// A served file's content type: the research reader's types, and the web fonts it does not name.
fn file_kind(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        _ => frank_panel_tabs::portal::research::content_type(path),
    }
}

/// The address of one of a finished job's files: `/api/posts/<id>/<relative>`.
fn file_address(id: &str, relative: &str) -> String {
    format!("/api/posts/{}/{}", encode(id), encode(relative))
}

/// `text` with each byte outside the unreserved set percent-encoded; `/` stays as the separator of path segments.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
