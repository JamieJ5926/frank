//! The research tab: the notes of the research folder, the knowledge folder and each project's own notes folder, as posts.
//! The index is built by `frank-panel-tabs`; this file serves it and keeps it current in the background.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use frank_panel_tabs::portal::posts as work;
use frank_panel_tabs::portal::research::{self as tabs, Index, Known, Layout, Piece};
use serde::Serialize;
use serde_json::{Value, json};

use super::shape::{self, Post, PostKind, Project, Votes};
use super::{Ask, Hit, Portal, Refusal, Reply, Tab, thread, votes};

/// How often the index is refreshed in the background.
const REFRESH_SECS: u64 = 15;

/// How many other pieces on the same subject a piece's column lists.
const RELATED_SHOWN: usize = 8;
/// How many links a piece's column lists.
const LINKS_SHOWN: usize = 12;

/// What a read is told while the daemon's document has not arrived.
const NOT_CONNECTED: &str = "Frank is not connected.";

/// One vote is worth this much in the useful order: more than any count of comments.
const VOTE_WEIGHT: i64 = 1000;

pub const TAB: Tab = Tab {
    name: "research",
    read: Some(read),
    acts: &[],
    rows: None,
    line: Some(line),
    find: Some(find),
    start: Some(start),
};

/// The index the pages read, with the projects it was built for. A read clones the handle and never waits for a
/// refresh that walks the disk.
#[derive(Clone)]
struct Built {
    index: Arc<Index>,
    known: Vec<Known>,
}

static STATE: Mutex<Option<Built>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<Built>> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The Markdown files opened by path this run, by id. A file that is no indexed piece is served, commented on and
/// threaded from here.
static OPENED: Mutex<BTreeMap<String, Piece>> = Mutex::new(BTreeMap::new());

fn opened_map() -> MutexGuard<'static, BTreeMap<String, Piece>> {
    OPENED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn opened_piece(id: &str) -> Option<Piece> {
    opened_map().get(id).cloned()
}

/// The index as it stands, built when it is not there yet and brought up to date when the project list changed.
fn current(portal: &Portal) -> Result<Arc<Index>, Refusal> {
    current_for(portal, &shape::projects(portal))
}

/// The index `current` gives, for a caller that already has the projects.
pub(super) fn current_for(portal: &Portal, projects: &[Project]) -> Result<Arc<Index>, Refusal> {
    if portal.feed.now().is_none() {
        return Err(Refusal::Down(NOT_CONNECTED.to_owned()));
    }
    let known = known(projects);
    if let Some(built) = state().clone() {
        if built.known == known {
            return Ok(built.index);
        }
    }
    refresh(portal)?;
    state()
        .clone()
        .map(|built| built.index)
        .ok_or_else(|| Refusal::Down("The research notes cannot be read yet.".to_owned()))
}

/// Rebuilds the layout, brings the index up to date and stores it with the projects it was built for. The walk of the
/// disk runs on a copy, so only the swap holds the lock. Refuses while the daemon's document has not arrived: an
/// index built without its projects would have no shared root and stay empty. Returns whether anything changed.
fn refresh(portal: &Portal) -> Result<bool, Refusal> {
    if portal.feed.now().is_none() {
        return Err(Refusal::Down(NOT_CONNECTED.to_owned()));
    }
    let known = known(&shape::projects(portal));
    let layout = Layout::load(&portal.agent_dir, known.clone()).map_err(|error| {
        Refusal::Down(format!("The research settings cannot be read: {error:#}"))
    })?;
    let mut next = state()
        .clone()
        .map_or_else(Index::default, |built| Index::clone(&built.index));
    let refresh = next.refresh(&layout);
    for problem in &refresh.problems {
        eprintln!("frank-panel: research: {problem}");
    }
    *state() = Some(Built {
        index: Arc::new(next),
        known,
    });
    Ok(refresh.changed)
}

/// The projects as the pieces need them.
fn known(projects: &[Project]) -> Vec<Known> {
    projects
        .iter()
        .map(|project| Known {
            key: project.key.clone(),
            name: project.name.clone(),
            folders: project.folders.iter().map(PathBuf::from).collect(),
            notes: project.notes.as_ref().map(PathBuf::from),
        })
        .collect()
}

/// Builds the index at once, then refreshes it every 15 seconds whatever the open pages show, so search and Home read
/// an index that follows new files and a changed project list. Tells the open pages when a piece changed.
fn start(portal: &Arc<Portal>) {
    let portal = Arc::clone(portal);
    std::thread::spawn(move || {
        loop {
            if portal.feed.now().is_some() {
                report(&portal, refresh(&portal));
            }
            std::thread::sleep(Duration::from_secs(REFRESH_SECS));
        }
    });
}

fn report(portal: &Portal, outcome: Result<bool, Refusal>) {
    match outcome {
        Ok(true) => portal.changes.touch("research"),
        Ok(false) => {}
        Err(Refusal::Bad(text) | Refusal::Missing(text) | Refusal::Down(text)) => {
            eprintln!("frank-panel: research: {text}")
        }
    }
}

fn line(portal: &Portal, project: &Project) -> String {
    match current(portal) {
        Ok(index) => index
            .pieces()
            .iter()
            .filter(|piece| piece.project == project.key)
            .count()
            .to_string(),
        Err(_) => String::new(),
    }
}

fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let index = current(portal)?;
    if let Some(path) = ask.query.get("path").filter(|path| !path.is_empty()) {
        let piece = index.opened(Path::new(path)).ok_or_else(|| {
            Refusal::Missing("That file is not one to open from here.".to_owned())
        })?;
        opened_map().insert(piece.id.clone(), piece.clone());
        return detail(portal, &index, &piece).map(Reply::Json);
    }
    let layout = index
        .layout()
        .ok_or_else(|| Refusal::Down("The research notes cannot be read yet.".to_owned()))?;
    if layout.off() {
        return Ok(Reply::Json(json!({ "off": true })));
    }
    if let Some(id) = ask.id {
        let piece = index
            .get(id)
            .cloned()
            .or_else(|| opened_piece(id))
            .ok_or_else(|| Refusal::Missing("That research piece is not there.".to_owned()))?;
        if let Some(relative) = ask.query.get("file") {
            return file_reply(&piece, relative);
        }
        return detail(portal, &index, &piece).map(Reply::Json);
    }
    list(portal, &index, ask).map(Reply::Json)
}

fn file_reply(piece: &Piece, relative: &str) -> Result<Reply, Refusal> {
    let path = tabs::file(piece, relative)
        .ok_or_else(|| Refusal::Missing("That file is not in the research folder.".to_owned()))?;
    let data = fs::read(&path)
        .map_err(|error| Refusal::Down(format!("That file cannot be read: {error}")))?;
    Ok(Reply::Bytes {
        kind: tabs::content_type(&path),
        data,
    })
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

/// The address prefix a piece's file names are appended to.
fn base(id: &str) -> String {
    format!("/api/research/{}/", encode(id))
}

/// The address one file of a piece is served at.
pub(super) fn file_address(piece: &Piece, name: &str) -> String {
    format!("{}{}", base(&piece.id), encode(name))
}

fn picture_address(piece: &Piece) -> Option<String> {
    piece.picture.as_ref().map(|name| file_address(piece, name))
}

/// A piece as the page's post row: the post's fields, the kind as the piece has it, and its answer, effective title
/// and topic, audience and date.
fn row(
    piece: &Piece,
    replies: u64,
    mine: Option<&str>,
    title: &str,
    topic: Option<&str>,
) -> Value {
    let audience = audience_of(piece, title);
    json!({
        "id": piece.id,
        "project": piece.project,
        "kind": piece.kind.label(),
        "who": "",
        "title": super::words::summary(title, super::words::TITLE),
        "body": null,
        "at": piece.at,
        "picture": picture_address(piece),
        "link": format!("#research/{}", piece.id),
        "about": piece.about,
        "replies": replies,
        "votes": { "mine": mine },
        "tried": null,
        "answer": super::words::summary(&piece.answer, super::words::ANSWER),
        "topic": topic,
        "date": piece.date,
        "audience": audience.key(),
        "audienceLabel": audience.label(),
    })
}

/// A piece as a post of the shared shape. Its kind is the piece's own kind (research, mock-up or note); `replies` is 0
/// and `votes.mine` is null, because the other modules' counts are not read here.
pub(super) fn post(piece: &Piece) -> Post {
    Post {
        id: piece.id.clone(),
        project: piece.project.clone(),
        kind: match piece.kind {
            tabs::Kind::Research => PostKind::Research,
            tabs::Kind::Mockup => PostKind::Mockup,
            tabs::Kind::Note => PostKind::Note,
        },
        who: String::new(),
        title: piece.title.clone(),
        body: String::new(),
        copy: None,
        answer: (!piece.answer.is_empty()).then(|| piece.answer.clone()),
        details: None,
        at: piece.at,
        picture: picture_address(piece),
        link: Some(format!("#research/{}", piece.id)),
        replies: 0,
        votes: Votes { mine: None },
        tried: None,
        times: 1,
        taken_up: false,
        sent_at: None,
        problem: None,
        to: None,
        reply: None,
        answering: false,
        changes: Vec::new(),
        todos: Vec::new(),
        install: None,
    }
}

/// The pieces as posts, newest first; `project` narrows them to one project.
pub fn pieces(portal: &Portal, project: Option<&str>) -> Vec<Post> {
    collect(portal, project, |_| true)
}

/// The pieces the feed shows, newest first: mock-ups, and finished reports (main file `report.md`) whose answer is prose,
/// not a table row, and whose title reads as a real title: not a numbered section heading, and not a fragment.
pub(super) fn reports(portal: &Portal, project: Option<&str>) -> Vec<Post> {
    collect(portal, project, kept)
}

/// Whether a piece belongs in the For you / Home and Posts reports set.
fn kept(piece: &Piece) -> bool {
    kept_with(piece, &piece.title)
}

/// Whether `piece` belongs in the reports set when its displayed title is `title`.
fn kept_with(piece: &Piece, title: &str) -> bool {
    let kept = piece.kind == tabs::Kind::Mockup
        || (piece
            .main
            .file_name()
            .is_some_and(|name| name == "report.md")
            && !piece.answer.trim().is_empty()
            && !piece.answer.trim_start().starts_with('|')
            && !numbered_heading(title)
            && real_title(title));
    kept && !excluded(piece, title)
}

/// Prior-art and prior-research notes, titles that are only the folder slug, and helper-job reports (review,
/// diagnosis, audit, check) stay on the Research tab, whether read from the raw title, the displayed title or the slug.
fn excluded(piece: &Piece, title: &str) -> bool {
    let slug = piece.id.rsplit('.').next().unwrap_or("");
    super::words::helper_job(slug)
        || [piece.title.as_str(), title].iter().any(|text| {
            super::words::prior_note(text, slug)
                || super::words::slug_title(text, slug)
                || (piece.kind != tabs::Kind::Mockup && super::words::helper_job(text))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Audience {
    You,
    Helper,
    Notes,
}

impl Audience {
    fn key(self) -> &'static str {
        match self {
            Audience::You => "you",
            Audience::Helper => "helper",
            Audience::Notes => "notes",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Audience::You => "For you",
            Audience::Helper => "Helper",
            Audience::Notes => "Working note",
        }
    }
}

fn audience_of(piece: &Piece, title: &str) -> Audience {
    let slug = piece.id.rsplit('.').next().unwrap_or("");
    if (piece.kind == tabs::Kind::Mockup && !super::words::prior_note(&piece.title, slug))
        || kept_with(piece, title)
    {
        Audience::You
    } else if super::words::helper_job(slug)
        || super::words::helper_job(&piece.title)
        || super::words::prior_note(&piece.title, slug)
        || super::words::helper_job(title)
        || super::words::prior_note(title, slug)
    {
        Audience::Helper
    } else {
        Audience::Notes
    }
}

/// The job a piece's front-matter lane belongs to, for title and topic fallback.
#[derive(Clone, Serialize)]
struct Job {
    lane: String,
    name: String,
    goal: Option<String>,
    link: Option<String>,
}

/// Whether `lane` is a safe lane name to look up (`lane-` followed by lower-case letters, digits and dashes).
fn valid_lane(lane: &str) -> bool {
    lane.starts_with("lane-")
        && lane
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn piece_job(portal: &Portal, piece: &Piece) -> Option<Job> {
    let lane = piece.lane.as_deref().filter(|lane| valid_lane(lane))?;
    job_for(portal, lane)
}

/// Looks up a lane's newest ended run through `one_run` and reads its goal from the transcript, caching found jobs
/// by lane because `goal_of` reads a file. A lane with no ended run yet is not cached, so a later read finds it.
fn job_for(portal: &Portal, lane: &str) -> Option<Job> {
    static JOBS: OnceLock<Mutex<HashMap<String, Job>>> = OnceLock::new();
    let cache = JOBS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(job) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(lane)
    {
        return Some(job.clone());
    }
    let job = work::one_run(&portal.agent_dir, lane).map(|run| {
        let goal = run
            .transcript
            .as_deref()
            .filter(|transcript| !transcript.is_empty())
            .and_then(|transcript| super::agents::goal_of(Path::new(transcript)));
        let link = super::posts::job(portal, lane)
            .map(|_| format!("#post/{}", encode(&format!("l:{lane}"))));
        Job {
            lane: lane.to_owned(),
            name: run.name.unwrap_or_default(),
            goal,
            link,
        }
    });
    if let Some(job) = &job {
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(lane.to_owned(), job.clone());
    }
    job
}

/// The title a piece shows: the linked job's title or goal when the piece's own title is generic and the job has
/// a non-empty goal, else the piece's readable fallback title when it has one, else the piece's own title.
fn effective_title(piece: &Piece, job: Option<&Job>) -> String {
    if tabs::generic(&piece.title) {
        if let Some(job) = job {
            if let Some(goal) = job.goal.as_deref().filter(|goal| !goal.trim().is_empty()) {
                return super::words::job_title(&job.name, Some(goal))
                    .unwrap_or_else(|| goal.to_owned());
            }
        }
        if let Some(fallback) = &piece.fallback {
            return fallback.clone();
        }
    }
    piece.title.clone()
}

/// The topic a piece shows: its own topic, else the map's topic for the linked job's name and goal.
fn effective_topic(index: &Index, piece: &Piece, job: Option<&Job>) -> Option<String> {
    piece.topic.clone().or_else(|| {
        let job = job?;
        let goal = job.goal.as_deref()?;
        index.topic_of(&format!("{} {}", job.name, goal))
    })
}

/// Whether `title` is a numbered section heading such as `1. Prior research hits` or `1.2 Scope`: a number of
/// digits and dots that ends at a space or the title's end, so `2.5x faster builds` is no heading.
fn numbered_heading(title: &str) -> bool {
    let title = title.trim_start();
    let number = title
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map_or(title, |end| &title[..end]);
    number.starts_with(|c: char| c.is_ascii_digit())
        && number.contains('.')
        && title[number.len()..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
}

/// Whether `title` reads as a real title: sentence-cased start, four words or more, no code punctuation or spelling of an
/// identifier. Digits are allowed, so `What changed in Frank in the night of 28 December` is a title.
fn real_title(title: &str) -> bool {
    let title = title.trim();
    if !title.starts_with(char::is_uppercase) {
        return false;
    }
    if title.contains(|c: char| "`:/\\<>{}[]=#|*_→()".contains(c)) {
        return false;
    }
    if title.split_whitespace().count() < 4 {
        return false;
    }
    title.split_whitespace().all(|word| {
        let core = word.trim_matches(|c: char| !c.is_alphanumeric());
        if core.is_empty() {
            return true;
        }
        if core.chars().count() == 1 && !matches!(core, "a" | "A" | "I") {
            return false;
        }
        let shouted = core.len() >= 2
            && core.chars().all(|c| c.is_ascii_alphabetic())
            && core.chars().all(char::is_uppercase);
        let camel = core
            .chars()
            .zip(core.chars().skip(1))
            .any(|(first, second)| first.is_lowercase() && second.is_uppercase());
        !shouted && !camel
    })
}

fn collect(portal: &Portal, project: Option<&str>, keep: impl Fn(&Piece) -> bool) -> Vec<Post> {
    let Ok(index) = current(portal) else {
        return Vec::new();
    };
    index
        .pieces()
        .iter()
        .filter(|piece| project.is_none_or(|key| piece.project == key))
        .filter(|piece| keep(piece))
        .map(post)
        .collect()
}

/// The ids of `pieces` whose comment file exists, in their order.
fn with_comments<'a>(pieces: &[&'a Piece], comments: &BTreeSet<String>) -> Vec<&'a str> {
    pieces
        .iter()
        .filter(|piece| comments.contains(&piece.id))
        .map(|piece| piece.id.as_str())
        .collect()
}

fn list(portal: &Portal, index: &Index, ask: &Ask) -> Result<Value, Refusal> {
    let query = ask.query;
    let text = query.get("q").map_or("", String::as_str);
    let topic = query
        .get("topic")
        .map(String::as_str)
        .filter(|topic| !topic.is_empty());
    let useful = query.get("sort").is_some_and(|sort| sort == "useful");
    let for_you = query.get("scope").is_some_and(|scope| scope == "for-you");
    let count = match query.get("count") {
        Some(count) => Some(
            count
                .parse::<usize>()
                .map_err(|_| Refusal::Bad("The count must be a whole number.".to_owned()))?,
        ),
        None => None,
    };
    let layout = index
        .layout()
        .ok_or_else(|| Refusal::Down("The research notes cannot be read yet.".to_owned()))?;
    let scoped: Vec<&Piece> = index
        .pieces()
        .iter()
        .filter(|piece| ask.project.is_none_or(|key| piece.project == key))
        .collect();
    let jobs_of: HashMap<&str, Option<Job>> = scoped
        .iter()
        .filter(|piece| {
            piece.lane.is_some() && (tabs::generic(&piece.title) || piece.topic.is_none())
        })
        .map(|piece| (piece.id.as_str(), piece_job(portal, piece)))
        .collect();
    let topics_of: HashMap<&str, Option<String>> = scoped
        .iter()
        .map(|piece| {
            let job = jobs_of.get(piece.id.as_str()).and_then(|job| job.as_ref());
            (piece.id.as_str(), effective_topic(index, piece, job))
        })
        .collect();
    let titles_of: HashMap<&str, String> = scoped
        .iter()
        .map(|piece| {
            let job = jobs_of.get(piece.id.as_str()).and_then(|job| job.as_ref());
            (piece.id.as_str(), effective_title(piece, job))
        })
        .collect();
    let topics: BTreeSet<String> = topics_of.values().flatten().cloned().collect();
    let projects: BTreeSet<&str> = index
        .pieces()
        .iter()
        .map(|piece| piece.project.as_str())
        .filter(|project| !project.is_empty())
        .collect();
    let comments = index
        .comment_ids()
        .map_err(|error| Refusal::Down(format!("The research comments cannot be read: {error}")))?;
    let mut candidates: Vec<&Piece> = scoped
        .iter()
        .copied()
        .filter(|piece| {
            !for_you || audience_of(piece, &titles_of[piece.id.as_str()]) == Audience::You
        })
        .filter(|piece| {
            topic.is_none_or(|topic| {
                topics_of
                    .get(piece.id.as_str())
                    .and_then(|topic| topic.as_deref())
                    == Some(topic)
            })
        })
        .collect();
    if useful {
        let ids: Vec<&str> = candidates.iter().map(|piece| piece.id.as_str()).collect();
        let mine = votes::mine(portal, &ids);
        let replies = thread::counts(portal, &with_comments(&candidates, &comments));
        let mut scored: Vec<(i64, u64, &Piece)> = candidates
            .iter()
            .map(|piece| {
                let vote = match mine.get(&piece.id).copied() {
                    Some("up") => VOTE_WEIGHT,
                    Some("down") => -VOTE_WEIGHT,
                    _ => 0,
                };
                let comments = replies.get(&piece.id).copied().unwrap_or(0);
                let comments = i64::try_from(comments).unwrap_or(i64::MAX);
                (vote + comments, piece.at, *piece)
            })
            .collect();
        scored.sort_by_key(|&(score, at, _)| (Reverse(score), Reverse(at)));
        candidates = scored.into_iter().map(|(_, _, piece)| piece).collect();
    }
    let matched: Vec<&Piece> = if text.trim().is_empty() {
        candidates
    } else {
        let docs = match tabs::document_paths(layout, text) {
            Ok(docs) => docs,
            Err(error) => {
                eprintln!("frank-panel: research: the archive cannot be searched: {error:#}");
                Vec::new()
            }
        };
        let extra: HashMap<&str, (String, Option<String>)> = candidates
            .iter()
            .filter_map(|piece| {
                let title = titles_of[piece.id.as_str()].clone();
                let topic = topics_of.get(piece.id.as_str()).cloned().flatten();
                (title != piece.title || topic != piece.topic)
                    .then_some((piece.id.as_str(), (title, topic)))
            })
            .collect();
        tabs::search_with(candidates, text, &docs, &extra)
    };
    let found = matched.len();
    let (mut research, notes): (Vec<&Piece>, Vec<&Piece>) =
        matched.into_iter().partition(|piece| !piece.about);
    research.extend(notes);
    let rows_of: Vec<&Piece> = research
        .into_iter()
        .take(count.unwrap_or(usize::MAX))
        .collect();
    let ids: Vec<&str> = rows_of.iter().map(|piece| piece.id.as_str()).collect();
    let mine = votes::mine(portal, &ids);
    let replies = thread::counts(portal, &with_comments(&rows_of, &comments));
    let rows: Vec<Value> = rows_of
        .iter()
        .map(|piece| {
            let replies = replies.get(&piece.id).copied().unwrap_or(0);
            let title = &titles_of[piece.id.as_str()];
            row(
                piece,
                u64::try_from(replies).unwrap_or(u64::MAX),
                mine.get(&piece.id).copied(),
                title,
                topics_of
                    .get(piece.id.as_str())
                    .and_then(|topic| topic.as_deref()),
            )
        })
        .collect();
    let total = scoped.len();
    Ok(json!({
        "off": false,
        "total": total,
        "found": found,
        "topics": topics.into_iter().collect::<Vec<String>>(),
        "projects": projects.into_iter().collect::<Vec<_>>(),
        "pieces": rows,
    }))
}

/// One piece with its pictures, its files, the address prefix of those and its text.
fn detail(portal: &Portal, index: &Index, piece: &Piece) -> Result<Value, Refusal> {
    let page = tabs::page(piece).map_err(|error| {
        Refusal::Down(format!(
            "The files of this research cannot be read: {error}"
        ))
    })?;
    let text = tabs::text(piece).map_err(|error| {
        Refusal::Down(format!("The text of this research cannot be read: {error}"))
    })?;
    let comments = index
        .comment_ids()
        .map_err(|error| Refusal::Down(format!("The research comments cannot be read: {error}")))?;
    let ids: Vec<&str> = vec![piece.id.as_str()];
    let (replies, mine) = if comments.contains(&piece.id) {
        let replies = thread::counts(portal, &ids);
        let mine = votes::mine(portal, &ids);
        (
            replies.get(&piece.id).copied().unwrap_or(0),
            mine.get(&piece.id).copied(),
        )
    } else {
        (0, None)
    };
    let base = base(&piece.id);
    let job = piece_job(portal, piece);
    let title = effective_title(piece, job.as_ref());
    let topic = effective_topic(index, piece, job.as_ref());
    let mut value = row(
        piece,
        u64::try_from(replies).unwrap_or(u64::MAX),
        mine,
        &title,
        topic.as_deref(),
    );
    value["job"] = json!(job);
    value["pictures"] = json!(
        page.pictures
            .iter()
            .map(|name| json!({ "name": name, "src": format!("{base}{}", encode(name)) }))
            .collect::<Vec<_>>()
    );
    value["files"] = json!(
        page.files
            .iter()
            .map(|name| json!({ "name": name, "href": format!("{base}{}", encode(name)) }))
            .collect::<Vec<_>>()
    );
    value["base"] = json!(base);
    value["text"] = json!(text);
    value["headings"] = json!(text.as_deref().map_or_else(Vec::new, headings));
    value["related"] = json!(related(portal, index, piece, topic.as_deref()));
    value["links"] = json!(
        text.as_deref()
            .map_or_else(Vec::new, |text| links(piece, index, text))
    );
    Ok(value)
}

/// The research pieces and web pages a piece's text links to, in the order they appear, the piece itself and local
/// files that are no piece left out.
fn links(piece: &Piece, index: &Index, text: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut add = |link: Value| {
        if out.len() >= LINKS_SHOWN {
            return;
        }
        let Some(href) = link.get("href").and_then(Value::as_str) else {
            return;
        };
        if seen.insert(href.to_owned()) {
            out.push(link);
        }
    };
    // [label](url), not the picture form ![alt](url)
    let mut at = 0;
    while let Some(found) = text[at..].find("](") {
        let close = at + found;
        at = close + 2;
        let Some(open) = text[..close].rfind('[') else {
            continue;
        };
        if text[..open].ends_with('!') {
            continue;
        }
        let Some(end) = text[at..].find(')') else {
            continue;
        };
        let url = text[at..at + end].trim();
        let label = text[open + 1..close].trim();
        at += end + 1;
        if url.is_empty() || url.starts_with('#') {
            continue;
        }
        if let Some(link) = follow(piece, index, label, url) {
            add(link);
        }
    }
    // A bare http(s) address, as the page draws it, not inside a markdown link's or picture's target or a longer
    // word or path.
    let mut at = 0;
    while let Some(found) = text[at..].find("http") {
        let start = at + found;
        at = start + 4;
        let before = text[..start].chars().next_back();
        if before.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.')) {
            continue;
        }
        if text[..start].ends_with("](") {
            continue;
        }
        let rest = &text[start..];
        let scheme = if rest.starts_with("https://") {
            8
        } else if rest.starts_with("http://") {
            7
        } else {
            continue;
        };
        let end = rest[scheme..]
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '<' | '>'))
            .map_or(rest.len(), |i| scheme + i);
        if end <= scheme {
            continue;
        }
        at = start + end;
        if let Some(link) = follow(piece, index, "", &rest[..end]) {
            add(link);
        }
    }
    // [[note]] or [[note|label]]
    let mut at = 0;
    while let Some(found) = text[at..].find("[[") {
        let open = at + found;
        let Some(end) = text[open + 2..].find("]]") else {
            break;
        };
        let inner = &text[open + 2..open + 2 + end];
        at = open + 2 + end + 2;
        let (target, label) = inner.split_once('|').unwrap_or((inner, ""));
        let target = target.split('#').next().unwrap_or("").trim();
        if target.is_empty() {
            continue;
        }
        if let Some(link) = piece_named(piece, index, target, label.trim()) {
            add(link);
        }
    }
    out
}

/// The link one markdown target is: a web page, or a research piece when the path names one.
fn follow(piece: &Piece, index: &Index, label: &str, url: &str) -> Option<Value> {
    if url.starts_with("http://") || url.starts_with("https://") {
        let title = if label.is_empty() { url } else { label };
        return Some(json!({
            "kind": "page",
            "title": super::words::summary(title, super::words::TITLE),
            "href": url,
            "sub": host(url),
        }));
    }
    if url.starts_with("file:") || url.contains("://") {
        return None;
    }
    let path = url.split('#').next().unwrap_or("");
    let path = strip_line(path);
    if path.is_empty() {
        return None;
    }
    let path = Path::new(path);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        piece.folder.join(path)
    };
    let target = normalize(&joined);
    let best = index
        .pieces()
        .iter()
        .filter(|other| other.id != piece.id)
        .filter_map(|other| {
            if other.main == target || (!other.single && other.folder == target) {
                return Some((usize::MAX, other));
            }
            if !other.single && target.starts_with(&other.folder) {
                return Some((other.folder.components().count(), other));
            }
            None
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, other)| other)?;
    Some(piece_link(best, label))
}

/// A wiki link's piece, by its title or its name.
fn piece_named(piece: &Piece, index: &Index, target: &str, label: &str) -> Option<Value> {
    let found = index.pieces().iter().find(|other| {
        other.id != piece.id
            && (other.title.eq_ignore_ascii_case(target)
                || other
                    .main
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.eq_ignore_ascii_case(target)
                            || name.eq_ignore_ascii_case(&format!("{target}.md"))
                    })
                || other
                    .folder
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case(target)))
    })?;
    Some(piece_link(found, label))
}

fn piece_link(piece: &Piece, label: &str) -> Value {
    let title = if label.is_empty() {
        piece.title.as_str()
    } else {
        label
    };
    json!({
        "kind": "research",
        "id": piece.id,
        "title": super::words::summary(title, super::words::TITLE),
        "href": format!("#research/{}", piece.id),
        "sub": piece.date,
    })
}

/// The host of a web address, as written between its scheme and its path.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// `path` without a trailing `:line` or `:line-line` suffix.
fn strip_line(path: &str) -> &str {
    let Some((head, tail)) = path.rsplit_once(':') else {
        return path;
    };
    let digits = tail
        .split('-')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    if digits { head } else { path }
}

/// `path` with `.` and `..` parts resolved, without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The top-level markdown headings of a piece's text, in order, as the page draws them: `h0`, `h1` and so on, with
/// the number of `#` marks and the heading as written. Lines inside a code fence and headings inside a quote are not
/// headings of the page.
fn headings(text: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut fence: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = &fence {
            if trimmed.starts_with(marker.as_str()) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let mark = trimmed.chars().next().unwrap_or('`');
            fence = Some(trimmed.chars().take_while(|&c| c == mark).collect());
            continue;
        }
        let hashes = line.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
            let text = line[hashes + 1..].trim();
            if !text.is_empty() {
                out.push(json!({
                    "id": format!("h{}", out.len()),
                    "level": hashes,
                    "text": text,
                }));
            }
        }
    }
    out
}

/// Other pieces on the piece's subject: those with its topic, newest first, the project's own notes and the piece
/// itself left out.
fn related(portal: &Portal, index: &Index, piece: &Piece, topic: Option<&str>) -> Vec<Value> {
    let Some(topic) = topic else {
        return Vec::new();
    };
    index
        .pieces()
        .iter()
        .filter(|other| other.id != piece.id && !other.about)
        .filter_map(|other| {
            let job = if other.lane.is_some()
                && (other.topic.is_none() || tabs::generic(&other.title))
            {
                piece_job(portal, other)
            } else {
                None
            };
            (effective_topic(index, other, job.as_ref()).as_deref() == Some(topic)).then(|| {
                json!({
                    "id": other.id,
                    "title": super::words::summary(
                        &effective_title(other, job.as_ref()),
                        super::words::TITLE,
                    ),
                    "project": other.project,
                    "kind": other.kind.label(),
                    "date": other.date,
                })
            })
        })
        .take(RELATED_SHOWN)
        .collect()
}

/// Most bytes of a project's README read for its one line about.
const README_BYTES: u64 = 64 * 1024;

/// One line about each project: the first plain sentence of its folder's `README.md` after the title. A project with no
/// README, or none that reads as a plain sentence, has no line. Vault notes and plan files say nothing here.
pub fn abouts(portal: &Portal) -> BTreeMap<String, String> {
    shape::projects(portal)
        .into_iter()
        .filter_map(|project| readme_about(&project).map(|about| (project.key, about)))
        .collect()
}

/// The first plain sentence of a project's `README.md`, read from its folder.
fn readme_about(project: &Project) -> Option<String> {
    let mut bytes = Vec::new();
    fs::File::open(Path::new(&project.folder).join("README.md"))
        .ok()?
        .take(README_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    body_paragraphs(&String::from_utf8_lossy(&bytes))
        .iter()
        .filter(|paragraph| is_sentence_paragraph(paragraph))
        .find_map(|paragraph| plain_sentence(paragraph))
}

/// Whether a plan paragraph reads as prose: it has a full stop, `!` or `?`, and none of its first three words is a
/// label ending in `:`, so `Date: 27 December 2026` or `States: built, not shown` is no about line.
fn is_sentence_paragraph(paragraph: &str) -> bool {
    paragraph.contains(['.', '!', '?'])
        && !paragraph
            .split_whitespace()
            .take(3)
            .any(|word| word.ends_with(':'))
}

/// The paragraphs of a markdown text after its front matter: a paragraph is a run of lines between blank lines, headings
/// or HTML lines, joined with spaces. A `<p>` block is skipped up to the line holding its `</p>`, and an HTML comment up
/// to the line holding its `-->`. Only the text after a leading `# ` title counts, or the text before the first heading when
/// there is no title, and it ends at the next heading of any level.
fn body_paragraphs(text: &str) -> Vec<String> {
    let body = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.find("\n---").map(|end| &rest[end + "\n---".len()..]))
        .unwrap_or(text);
    let mut out = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    let mut fenced = false;
    let mut html = false;
    let mut comment = false;
    let mut titled = false;
    for line in body.lines().map(str::trim) {
        if html {
            html = !line.contains("</p>");
            continue;
        }
        if comment {
            comment = !line.contains("-->");
            continue;
        }
        if line.starts_with("```") {
            fenced = !fenced;
        }
        if !fenced && (line.starts_with("<p>") || line.starts_with("<p ")) && !line.contains("</p>")
        {
            html = true;
        }
        if !fenced && line.starts_with("<!--") && !line.contains("-->") {
            comment = true;
        }
        if !fenced && line.starts_with('#') {
            if titled || !line.starts_with("# ") {
                break;
            }
            // The title: nothing before it is part of the first section.
            titled = true;
            out.clear();
            lines.clear();
            continue;
        }
        if fenced
            || line.starts_with("```")
            || line.is_empty()
            || line.starts_with('#')
            || line.starts_with('<')
        {
            if !lines.is_empty() {
                out.push(lines.join(" "));
                lines.clear();
            }
        } else {
            lines.push(line);
        }
    }
    if !lines.is_empty() {
        out.push(lines.join(" "));
    }
    out
}

/// `text`'s first sentence as an about line, or None when it is not a plain sentence about the project: it opens with a
/// quote, a digit, a bracket, `<`, `>`, `/`, a table or list mark; it has fewer than four words; most of its words are
/// paths or code; it is a status line (`Updated`, `Read with`, `This page`); or it names a product version (a hyphenated
/// word followed by digits, like `frank-v1`).
fn plain_sentence(text: &str) -> Option<String> {
    let raw = first_sentence(text);
    let sentence = super::words::summary(&raw, super::words::ANSWER);
    if sentence.starts_with(|c: char| {
        c.is_ascii_digit()
            || matches!(
                c,
                '"' | '\'' | '“' | '‘' | '«' | '<' | '>' | '/' | '[' | '|' | '-' | '*' | '#'
            )
    }) {
        return None;
    }
    let words: Vec<&str> = sentence.split_whitespace().collect();
    if words.len() < 4 {
        return None;
    }
    let raw_words: Vec<&str> = raw.split_whitespace().collect();
    let noise = raw_words
        .iter()
        .filter(|word| word.contains(['/', '\\', '`']))
        .count();
    if noise * 2 >= raw_words.len()
        || ["Updated", "Read with", "This page"]
            .iter()
            .any(|status| sentence.starts_with(*status))
        || words.iter().any(|word| version_word(word))
    {
        return None;
    }
    Some(sentence)
}

/// Whether `word` names a product version: a hyphenated word whose part after the hyphen is a digit, or `v` and a digit.
fn version_word(word: &str) -> bool {
    word.rsplit_once('-').is_some_and(|(head, tail)| {
        !head.is_empty()
            && tail
                .trim_start_matches(['v', 'V'])
                .starts_with(|c: char| c.is_ascii_digit())
    })
}

/// `text` on one line, cut after its first sentence and without the full stop.
fn first_sentence(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.find(". ") {
        Some(at) => flat[..at].trim().to_owned(),
        None => flat.trim().trim_end_matches('.').trim().to_owned(),
    }
}

/// The search hits for `text` in title, answer and topic, from the index as it stands, built when it is not there yet
/// and brought up to date when the project list changed. It reads no archive.
fn find(portal: &Portal, text: &str) -> Vec<Hit> {
    let Ok(index) = current(portal) else {
        return Vec::new();
    };
    let names: HashMap<String, String> = shape::projects(portal)
        .into_iter()
        .map(|project| (project.key, project.name))
        .collect();
    tabs::search(index.pieces(), text, &[])
        .into_iter()
        .map(|piece| Hit {
            kind: "research",
            title: super::words::summary(&piece.title, super::words::TITLE),
            sub: names
                .get(&piece.project)
                .cloned()
                .unwrap_or_else(|| piece.project.clone()),
            link: format!("#research/{}", piece.id),
        })
        .collect()
}

/// The `#research/<id>` address of the mock-up whose folder holds `picture`, a canonical path; `None` when no mock-up
/// does. Reads the index as it stands, without a refresh.
pub(super) fn mockup_link(picture: &Path) -> Option<String> {
    let guard = state();
    let built = guard.as_ref()?;
    built
        .index
        .pieces()
        .iter()
        .find(|piece| {
            piece.kind == tabs::Kind::Mockup
                && fs::canonicalize(&piece.folder).is_ok_and(|folder| picture.starts_with(folder))
        })
        .map(|piece| format!("#research/{}", piece.id))
}

/// The research piece with `id`: the indexed one, else one opened by path this run.
pub fn lookup(portal: &Portal, id: &str) -> Option<Piece> {
    current(portal)
        .ok()
        .and_then(|index| index.get(id).cloned())
        .or_else(|| opened_piece(id))
}

/// A piece opened by path this run, as a post of the shared shape.
pub fn opened_post(id: &str) -> Option<Post> {
    opened_piece(id).as_ref().map(post)
}

/// The comment file of a research piece: `<research folder>/comments/<id without r:>.jsonl` in the piece's root.
pub fn comments_file(portal: &Portal, id: &str) -> Result<PathBuf, Refusal> {
    let index = current(portal)?;
    comments_in(&index, id).ok_or_else(|| {
        Refusal::Missing("That research piece is no longer in the notes.".to_owned())
    })
}

/// The comment files of the research pieces among `ids`, each with its id, found in one read of the index. An id that
/// is no piece is left out, as `comments_file` refuses it. The index is not read for no ids.
pub fn comments_files<'a>(portal: &Portal, ids: &[&'a str]) -> Vec<(&'a str, PathBuf)> {
    if ids.is_empty() {
        return Vec::new();
    }
    let Ok(index) = current(portal) else {
        return Vec::new();
    };
    ids.iter()
        .filter_map(|id| comments_in(&index, id).map(|file| (*id, file)))
        .collect()
}

/// The comment file of the piece `id` in `index`, or of a piece opened by path this run: the piece `lookup` finds.
fn comments_in(index: &Index, id: &str) -> Option<PathBuf> {
    index
        .get(id)
        .map(tabs::comments_path)
        .or_else(|| opened_piece(id).as_ref().map(tabs::comments_path))
}

/// The paragraph of a research piece that `part` names; see `frank_panel_tabs::portal::research::paragraph`.
pub fn paragraph(portal: &Portal, id: &str, part: &str) -> Option<String> {
    let piece = lookup(portal, id)?;
    tabs::paragraph(&piece, part)
}
