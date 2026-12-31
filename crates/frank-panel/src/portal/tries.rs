//! The things to try: finished mock-ups of the research index, `Try this:` lines of finished agents' reports and
//! of a chat's own final message. Home shows the newest few; Posts lists all of them. Each thing is shown once,
//! only while it is under seven days old, and one he marked as tried leaves the list for good.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use frank_panel_tabs::portal::research::{self as tabs, Folders, Index, Piece, content_type};
use frank_rpc::panel::wire::PanelState;
use serde_json::{Value, json};

use super::chat_lines::{End, lines_of};
use super::shape::{self, Post, PostKind, Project, Votes};
use super::{Ask, Portal, Refusal, Reply, Tab, posts, research};

/// How many Home shows comfortably in its side column; the rest are in Posts.
pub const HOME_SHOWN: usize = 6;
/// A try older than this is left out.
const MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Characters of a try's title and of its short second line.
const TITLE: usize = 140;
const SUB: usize = 90;
/// The words a report or a chat line opens the offer with.
const TRY: &str = "Try this:";
/// The words a second line falls back to when the report or message has no sentence of its own.
const OPENS: &str = "Opens in the browser";
const PICTURE: &str = "Picture";
const RUNS: &str = "Run in a terminal";
const FILE_OF_PROJECT: &str = "A file of the project";

pub const TAB: Tab = Tab {
    name: "tries",
    read: Some(read),
    acts: &[],
    rows: None,
    line: None,
    find: None,
    start: None,
};

/// What the tries of one answer are looked up in, read once for all of them. It is made for each answer and dropped with
/// it, so every answer sees the projects and the disk as they are then.
struct Places<'a> {
    portal: &'a Portal,
    /// The live document, read before the projects.
    state: Option<Arc<PanelState>>,
    projects: Vec<Project>,
    index: OnceCell<Option<Arc<Index>>>,
    /// The folders whose Markdown files open in the reader.
    reader: OnceCell<Option<Folders>>,
    /// Each folder searched so far, resolved. `None` for one that does not resolve.
    roots: HashMap<OsString, Option<PathBuf>>,
    /// What each path text looked up so far names, by project key and text.
    named: HashMap<(String, String), Option<Named>>,
}

impl<'a> Places<'a> {
    fn new(portal: &'a Portal) -> Self {
        let state = portal.feed.now();
        Self {
            portal,
            state,
            projects: shape::projects(portal),
            index: OnceCell::new(),
            reader: OnceCell::new(),
            roots: HashMap::new(),
            named: HashMap::new(),
        }
    }

    /// The research index, `None` while it cannot be read.
    fn index(&self) -> Option<Arc<Index>> {
        self.index
            .get_or_init(|| research::current_for(self.portal, &self.projects).ok())
            .clone()
    }

    /// Whether a file opens in the reader: a Markdown file of a research root, which the research tab serves by its
    /// path.
    fn opens_in_reader(&self, path: &Path) -> bool {
        self.reader
            .get_or_init(|| self.index().map(|index| index.folders()))
            .as_ref()
            .is_some_and(|folders| folders.opens(path))
    }
}

/// Every try worth showing now, newest first: untried, under seven days old, each thing once.
pub fn all(portal: &Portal) -> Vec<Post> {
    all_in(&mut Places::new(portal))
}

fn all_in(places: &mut Places<'_>) -> Vec<Post> {
    let portal = places.portal;
    let tried = posts::tried_now(portal);
    let since = now_ms().saturating_sub(MAX_AGE_MS);
    let mut found: Vec<Post> = Vec::new();
    // (a) A finished mock-up of the research index, opening its HTML page when it has one (`index.html` first),
    // else the page's own reader. A piece whose folder is gone is not in the index, so it is not here either.
    let index = places.index();
    let mockups: Vec<&Piece> = index
        .iter()
        .flat_map(|index| index.pieces())
        .filter(|piece| {
            piece.kind == tabs::Kind::Mockup && piece.at >= since && !tried.contains_key(&piece.id)
        })
        .collect();
    // The reader shows no piece while the comments folders cannot be listed, so no page is offered then either.
    let shown = !mockups.is_empty()
        && index
            .as_ref()
            .is_some_and(|index| index.comment_ids().is_ok());
    for piece in mockups {
        let mut post = research::post(piece);
        let words = post.answer.clone().unwrap_or_default();
        if shown && let Some(page) = page_address(piece) {
            post.link = Some(page);
        }
        // It is a thing to try in the try list and in Posts; a thumbnail would turn its button from Open into Look.
        post.kind = PostKind::Try;
        post.picture = None;
        post.title = super::words::markdown(&post.title, TITLE);
        post.body = second_line(&words, "Mock-up");
        found.push(post);
    }
    // (b) `Try this:` lines of finished agents' reports, made as try posts already. A web address opens; a file
    // inside the project, its notes or the shared research folder opens (a picture with Look); anything else is a
    // command to copy.
    for mut post in posts::try_posts(portal) {
        if post.tried.is_some() || post.at < since {
            continue;
        }
        let words = post.body.clone();
        let otherwise = if post.link.is_some() {
            OPENS
        } else if let Some(copy) = post.copy.clone() {
            if let Some(candidate) = path_candidate(&copy) {
                match resolve_path(places, &post.project, &post.id, &candidate) {
                    Some(how) => {
                        post.copy = None;
                        post.link = how.link;
                        post.picture = how.picture;
                        if let Some(owner) = how.project {
                            post.project = owner;
                        }
                        how.otherwise
                    }
                    None => {
                        let raw = copy.trim();
                        let was_path = raw.starts_with('/') || looks_like_file(raw);
                        if was_path { FILE_OF_PROJECT } else { RUNS }
                    }
                }
            } else {
                RUNS
            }
        } else {
            continue;
        };
        post.title = super::words::markdown(&post.title, TITLE);
        post.body = second_line(&words, otherwise);
        found.push(post);
    }
    // (b) `Try this:` lines of a chat's own final message.
    found.extend(chat_tries(places, &tried, since, true));
    sort_and_dedupe(found)
}

/// The chat `Try this:` lines as `posts.jsonl` keeps them: the offer's own words, before they are made plain for
/// display. The chat's lines are stored once and shown from there after the try list lets them go.
pub(super) fn chat_for_store(portal: &Portal) -> Vec<Post> {
    let tried = posts::tried_now(portal);
    let since = now_ms().saturating_sub(MAX_AGE_MS);
    sort_and_dedupe(chat_tries(&mut Places::new(portal), &tried, since, false))
}

/// The tries Home shows: the newest few, the rest being in Posts.
pub fn home(portal: &Portal) -> Vec<Post> {
    all(portal).into_iter().take(HOME_SHOWN).collect()
}

/// `GET /api/tries/<id>/<path>`: the local file a try names, opened in a new tab or shown as a picture. The address
/// names the path inside that folder, which may hold spaces. Only a file inside the project's folders, its notes folder
/// or the shared research folder is served, and only while the try is on the list.
fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let id = ask.id.unwrap_or_default();
    let relative = ask
        .query
        .get("file")
        .map(String::as_str)
        .unwrap_or_default();
    let mut places = Places::new(portal);
    let post = all_in(&mut places)
        .into_iter()
        .find(|post| post.id == id)
        .ok_or_else(|| Refusal::Missing("That thing to try is gone.".to_owned()))?;
    let located = locate_relative(&mut places, &post.project, relative)
        .ok_or_else(|| Refusal::Missing("That file is not one to open from here.".to_owned()))?;
    let path = located.root.join(&located.relative);
    let data = std::fs::read(&path)
        .map_err(|error| Refusal::Down(format!("That file cannot be read: {error}")))?;
    Ok(Reply::Bytes {
        kind: content_type(&path),
        data,
    })
}

/// The address a try's local file is opened at, inside the folder that holds it.
fn try_address(id: &str, relative: &str) -> String {
    format!("/api/tries/{}/{}", encode(id), encode(relative))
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

/// The HTML page of a mock-up's folder, at the address the research reader serves it: `index.html` first, else any other
/// HTML page. `None` when the folder has none, or when the reader cannot show the piece because its files or its text
/// cannot be read.
fn page_address(piece: &Piece) -> Option<String> {
    let files = tabs::page(piece).ok()?.files;
    let page = files
        .iter()
        .find(|name| name.eq_ignore_ascii_case("index.html"))
        .or_else(|| files.iter().find(|name| is_html(name)))?;
    tabs::text(piece).ok()?;
    Some(research::file_address(piece, page))
}

/// Where a local path was found: the folder it lies in (canonical), its path inside that folder, and the project whose
/// notes folder holds it when that is another project's notes folder. `None` for the offering project's own folders and
/// notes, and for the shared folder.
#[derive(Clone)]
struct Located {
    root: PathBuf,
    relative: String,
    project: Option<String>,
}

/// What a path text names: where the file was found, and the reader's address when it opens there.
#[derive(Clone)]
struct Named {
    located: Located,
    reader: Option<String>,
}

/// The path of `file` inside `root`, both canonical. A path that is no regular file under the root, or walks through a
/// hidden name or the comments store, is refused.
pub(super) fn within(root: &Path, file: &Path) -> Option<String> {
    let inside = file.strip_prefix(root).ok()?;
    if hidden(inside) || !file.is_file() {
        return None;
    }
    Some(inside.to_string_lossy().into_owned())
}

/// The file a local path names, when it lies in the project's folders, its notes folder or the shared research folder,
/// or else in the notes folder of another project (the deepest such folder that holds it wins). A path outside them, a
/// hidden file and the comments store are refused. A text several tries of a project name is looked up once.
fn locate(places: &mut Places<'_>, project_key: &str, raw: &str) -> Option<Named> {
    let raw = raw.trim();
    // A relative value with a space is a command, not a file; an absolute one may hold spaces.
    if raw.is_empty() || (!raw.starts_with('/') && raw.contains(char::is_whitespace)) {
        return None;
    }
    let key = (project_key.to_owned(), raw.to_owned());
    if let Some(named) = places.named.get(&key) {
        return named.clone();
    }
    let named = locate_in(places, project_key, Path::new(raw)).map(|located| {
        let path = located.root.join(&located.relative);
        let reader = (is_markdown(&located.relative) && places.opens_in_reader(&path))
            .then(|| format!("#read/{}", read_address(&path)));
        Named { located, reader }
    });
    places.named.insert(key, named.clone());
    named
}

/// The file a try's served address names: a path already known to be relative inside one of the folders `locate_in`
/// searches, which may hold spaces. `locate_in` still canonicalizes it, and `within` refuses symlink escapes, non-files
/// and hidden names.
fn locate_relative(places: &mut Places<'_>, project_key: &str, relative: &str) -> Option<Located> {
    if relative.is_empty() || relative.starts_with('/') {
        return None;
    }
    locate_in(places, project_key, Path::new(relative))
}

/// The root search of `locate` and `locate_relative`: the offering project's folders and notes, then the kb folder,
/// then other projects' notes folders (the deepest one that holds the file wins). `given` is taken from each root when it
/// is relative; an absolute path names one file whatever the root, so it is resolved once.
fn locate_in(places: &mut Places<'_>, project_key: &str, given: &Path) -> Option<Located> {
    let Places {
        portal,
        projects,
        roots,
        ..
    } = places;
    let absolute = if given.is_absolute() {
        Some(std::fs::canonicalize(given).ok()?)
    } else {
        None
    };
    let mut find = |root: &OsStr| -> Option<(PathBuf, String)> {
        let root = roots
            .entry(root.to_owned())
            .or_insert_with(|| std::fs::canonicalize(root).ok())
            .as_deref()?;
        let relative = match &absolute {
            Some(file) => within(root, file)?,
            None => within(root, &std::fs::canonicalize(root.join(given)).ok()?)?,
        };
        Some((root.to_path_buf(), relative))
    };
    let own = projects
        .iter()
        .filter(|project| project.key == project_key)
        .flat_map(|project| project.folders.iter().chain(&project.notes))
        .map(OsStr::new)
        .chain(portal.settings.kb_dir.as_deref().map(Path::as_os_str));
    for root in own {
        if let Some((root, relative)) = find(root) {
            return Some(Located {
                root,
                relative,
                project: None,
            });
        }
    }
    let mut found: Option<Located> = None;
    for project in projects.iter().filter(|project| project.key != project_key) {
        let Some(notes) = &project.notes else {
            continue;
        };
        let Some((root, relative)) = find(OsStr::new(notes)) else {
            continue;
        };
        if found
            .as_ref()
            .is_none_or(|held| root.components().count() > held.root.components().count())
        {
            found = Some(Located {
                root,
                relative,
                project: Some(project.key.clone()),
            });
        }
    }
    found
}

/// Whether a path walks through a hidden name or the comments store.
fn hidden(path: &Path) -> bool {
    path.components().any(|part| match part {
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            name.starts_with('.') || name == "comments"
        }
        _ => false,
    })
}

/// Newest first, and a thing named twice (by title or by what it opens, runs or shows) once.
fn sort_and_dedupe(mut found: Vec<Post>) -> Vec<Post> {
    found.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut things: BTreeSet<String> = BTreeSet::new();
    let mut kept = Vec::new();
    for post in found {
        if !ids.insert(post.id.clone()) {
            continue;
        }
        let mut keys: Vec<String> = Vec::new();
        if let Some(link) = &post.link {
            keys.push(format!("link:{}", link.trim()));
        }
        if let Some(copy) = &post.copy {
            keys.push(format!("copy:{}", copy.trim()));
        }
        if let Some(picture) = &post.picture {
            keys.push(format!("picture:{}", picture.trim()));
        }
        let title = normal(&post.title);
        if !title.is_empty() {
            keys.push(format!("title:{title}"));
        }
        if keys.iter().any(|key| things.contains(key)) {
            continue;
        }
        things.extend(keys);
        kept.push(post);
    }
    kept
}

/// `text` in lower case with every run of characters that is not a letter or digit as one space.
fn normal(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The short second line: the first sentence of the words that describe the thing, else what the thing is. A
/// sentence that is only a file or branch is left out.
fn second_line(words: &str, otherwise: &str) -> String {
    let sentence = first_sentence(words);
    let summary = super::words::markdown(&sentence, SUB);
    if !sentence.trim().is_empty() && !has_words(&summary) {
        return String::new();
    }
    if summary.is_empty() {
        super::words::markdown(otherwise, SUB)
    } else {
        summary
    }
}

/// Whether `text` still says something after a file or branch was taken out.
fn has_words(text: &str) -> bool {
    text.split_whitespace().any(|word| {
        let word = word
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        !word.is_empty()
            && !matches!(
                word.as_str(),
                "a" | "an"
                    | "the"
                    | "is"
                    | "are"
                    | "was"
                    | "were"
                    | "be"
                    | "been"
                    | "on"
                    | "in"
                    | "at"
                    | "of"
                    | "to"
                    | "from"
                    | "by"
                    | "for"
                    | "with"
                    | "and"
                    | "or"
                    | "as"
                    | "it"
                    | "this"
                    | "that"
                    | "into"
                    | "onto"
                    | "about"
            )
    })
}

/// The local path a `how` or `copy` line names, when it names one: the path after a macOS `open` command, or the
/// whole line when it is an absolute path or one word naming a file. Quotes around the path are taken off. `None` for
/// a command (`cargo test -- foo`, `echo /x`) and for anything else.
fn path_candidate(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(rest) = text
        .strip_prefix("open")
        .filter(|rest| rest.starts_with(char::is_whitespace))
    {
        let candidate = unquote(rest);
        return candidate.starts_with('/').then(|| candidate.to_owned());
    }
    let candidate = unquote(text);
    (candidate.starts_with('/') || looks_like_file(candidate)).then(|| candidate.to_owned())
}

/// `text` without one pair of matching double or single quotes around it.
fn unquote(text: &str) -> &str {
    let text = text.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.trim();
        }
    }
    text
}

/// Whether `text` names a file rather than a command: one word, no flag, whose name has an extension after a dot.
fn looks_like_file(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) || text.starts_with('-') {
        return false;
    }
    if text.starts_with("~/") {
        return false;
    }
    let name = text.rsplit('/').next().unwrap_or(text);
    match name.rsplit_once('.') {
        Some((stem, end)) => {
            !stem.is_empty()
                && !end.is_empty()
                && end.len() <= 6
                && end.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

/// The extension of a file name in lower case, empty when it has none.
fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map_or_else(String::new, |(_, ext)| ext.to_ascii_lowercase())
}

/// Whether a file name is a picture, the same endings the research index shows.
fn is_picture(name: &str) -> bool {
    matches!(
        extension(name).as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "avif"
    )
}

/// Whether a file name is a Markdown file.
fn is_markdown(name: &str) -> bool {
    matches!(extension(name).as_str(), "md" | "markdown")
}

/// Whether a file name is an HTML page.
fn is_html(name: &str) -> bool {
    matches!(extension(name).as_str(), "html" | "htm")
}

/// The first sentence of `text` on one line, without the full stop at its end.
fn first_sentence(text: &str) -> String {
    let mut flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(at) = flat.find(". ") {
        flat.truncate(at);
    }
    flat.trim().trim_end_matches('.').trim().to_owned()
}

// ---------- a chat's own final message ----------

/// One `Try this:` line a chat's final message offers, and the words of that message without its offer lines.
#[derive(Clone)]
struct Offer {
    at: u64,
    title: String,
    /// What follows the bar: a web address, a local path or a command.
    how: String,
    words: String,
}

/// What one chat's final message last said. The stamp is the session row's last event time, so a chat is only
/// attached to again when something happened in it.
#[derive(Clone)]
struct Said {
    stamp: u64,
    offers: Vec<Offer>,
}

static SAID: Mutex<BTreeMap<String, Said>> = Mutex::new(BTreeMap::new());

fn said() -> MutexGuard<'static, BTreeMap<String, Said>> {
    SAID.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How a chat's offer is tried: what it opens, shows or copies, and what it is when it has no words of its own.
struct How {
    link: Option<String>,
    copy: Option<String>,
    picture: Option<String>,
    otherwise: &'static str,
    /// The project the try stands under when its file lies in another project's notes folder.
    project: Option<String>,
}

/// A local path a try names, turned into what the try shows: the reader's address when it is a Markdown file that
/// opens in the reader, else the address the file is served at (a picture with Look). `project` is the project the try
/// stands under when the file lies in another project's notes folder. `None` when no file of those folders is the path.
fn resolve_path(places: &mut Places<'_>, project: &str, id: &str, how: &str) -> Option<How> {
    let Named { located, reader } = locate(places, project, how)?;
    if reader.is_some() {
        return Some(How {
            link: reader,
            copy: None,
            picture: None,
            otherwise: OPENS,
            project: located.project,
        });
    }
    let address = try_address(id, &located.relative);
    if is_picture(&located.relative) {
        Some(How {
            link: None,
            copy: None,
            picture: Some(address),
            otherwise: PICTURE,
            project: located.project,
        })
    } else {
        Some(How {
            link: Some(address),
            copy: None,
            picture: None,
            otherwise: OPENS,
            project: located.project,
        })
    }
}

/// A file's path as the reader's address: every byte outside `A-Za-z0-9._-~` percent-encoded, so the whole path is one
/// value.
fn read_address(path: &Path) -> String {
    let mut out = String::new();
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Reads what follows a chat's bar: a web address opens; a local path (see `path_candidate`) is resolved by
/// `resolve_path`; anything else is a command to copy. A path candidate outside those folders is not offered when it
/// read as a path before (`None`); a command such as `open <path>` that is outside them stays a command to copy.
fn how_to_try(places: &mut Places<'_>, project: &str, id: &str, how: &str) -> Option<How> {
    if is_web(how) {
        return Some(How {
            link: Some(how.to_owned()),
            copy: None,
            picture: None,
            otherwise: OPENS,
            project: None,
        });
    }
    if let Some(candidate) = path_candidate(how) {
        if let Some(found) = resolve_path(places, project, id, &candidate) {
            return Some(found);
        }
        let raw = how.trim();
        let was_path = raw.starts_with('/') || looks_like_file(raw);
        if was_path {
            return None;
        }
    }
    Some(How {
        link: None,
        copy: Some(how.to_owned()),
        picture: None,
        otherwise: RUNS,
        project: None,
    })
}

/// The `Try this:` lines of each chat's own final message, as tries.
fn chat_tries(
    places: &mut Places<'_>,
    tried: &BTreeMap<String, String>,
    since: u64,
    plain: bool,
) -> Vec<Post> {
    let portal = places.portal;
    let Some(state) = places.state.clone() else {
        return Vec::new();
    };
    // Every chat there is: the main one, then each project's own chat.
    let mut chats: Vec<(String, String)> = Vec::new();
    if let Some(main) = shape::main_chat(portal) {
        let folder = state
            .sessions
            .iter()
            .flatten()
            .find(|row| row.id.as_str() == main.as_str())
            .map(|row| row.project.clone())
            .unwrap_or_default();
        let key = shape::project_of(&places.projects, &folder)
            .map(|project| project.key.clone())
            .unwrap_or_default();
        chats.push((main, key));
    }
    for project in &places.projects {
        if let Some(session) = &project.chat {
            if !chats.iter().any(|(have, _)| have == session) {
                chats.push((session.clone(), project.key.clone()));
            }
        }
    }
    let live: BTreeSet<String> = chats.iter().map(|(session, _)| session.clone()).collect();
    let mut found = Vec::new();
    for (session, project) in &chats {
        let Some(row) = state
            .sessions
            .iter()
            .flatten()
            .find(|row| row.id.as_str() == session.as_str())
        else {
            continue;
        };
        let stamp = row.last_event_ms;
        let held = {
            let cache = said();
            cache
                .get(session)
                .filter(|held| held.stamp == stamp)
                .map(|held| held.offers.clone())
        };
        let offers = match held {
            Some(offers) => offers,
            None => match portal.daemon.attach(session, None) {
                Ok((snapshot, _)) => {
                    let read = match serde_json::to_value(&snapshot.messages) {
                        Ok(messages) => final_offers(&messages, snapshot.window.round),
                        Err(_) => Vec::new(),
                    };
                    said().insert(
                        session.clone(),
                        Said {
                            stamp,
                            offers: read.clone(),
                        },
                    );
                    read
                }
                // The last thing the chat said still stands when it cannot be read again now.
                Err(_) => said()
                    .get(session)
                    .map(|held| held.offers.clone())
                    .unwrap_or_default(),
            },
        };
        for (at, offer) in offers.iter().enumerate() {
            let id = format!("t:chat.{session}.{}.{}", offer.at, at + 1);
            if offer.at < since || tried.contains_key(&id) {
                continue;
            }
            let Some(how) = how_to_try(places, project, &id, &offer.how) else {
                continue;
            };
            let title = if plain {
                super::words::markdown(&offer.title, TITLE)
            } else {
                offer.title.clone()
            };
            let body = if plain {
                second_line(&offer.words, how.otherwise)
            } else if offer.words.trim().is_empty() {
                how.otherwise.to_owned()
            } else {
                offer.words.clone()
            };
            let owner = how.project.unwrap_or_else(|| project.clone());
            found.push(Post {
                id,
                project: owner,
                kind: PostKind::Try,
                who: String::new(),
                title,
                body,
                copy: how.copy,
                answer: None,
                details: None,
                at: offer.at,
                picture: how.picture,
                link: how.link,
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
            });
        }
    }
    // Forget chats that are no longer there.
    said().retain(|session, _| live.contains(session));
    found
}

/// The offers in the last final message a chat wrote: the last assistant message that ended its turn with words in
/// it. `round` says whether `messages` start inside a round.
fn final_offers(messages: &Value, round: bool) -> Vec<Offer> {
    let lines = lines_of(messages, round);
    let Some(line) = lines
        .iter()
        .rev()
        .find(|line| line.end == End::Finished && !line.text.is_empty())
    else {
        return Vec::new();
    };
    let words = first_sentence(&without_offers(&line.plain()));
    offers(&line.text)
        .into_iter()
        .map(|(title, how)| Offer {
            at: line.at,
            title,
            how,
            words: words.clone(),
        })
        .collect()
}

/// Whether a line of a chat's message is a `Try this:` offer, which is a try post of its own.
pub(super) fn is_offer_line(line: &str) -> bool {
    let line = line.replace("**", "");
    line.trim_start_matches([' ', '-', '*', '#', '>'])
        .starts_with(TRY)
}

/// `text` without its offer lines, joined into one paragraph.
fn without_offers(text: &str) -> String {
    text.lines()
        .filter(|line| !is_offer_line(line))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a chat's message offers to try: each line of exactly `Try this: <what it is> | <link or command>`, as the
/// title before the first bar and what follows it.
fn offers(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_start_matches([' ', '-', '*', '#', '>']);
            if !line.replace("**", "").starts_with(TRY) {
                return None;
            }
            let colon = line.find(':')?;
            let offer = line[colon + 1..].trim_start();
            let offer = offer.strip_prefix("**").unwrap_or(offer).trim();
            let (what, how) = offer.split_once(" | ")?;
            let how = how
                .trim()
                .trim_matches('`')
                .trim_start_matches("**")
                .trim_end_matches("**")
                .trim()
                .trim_matches('`')
                .trim();
            (!what.trim().is_empty() && !how.is_empty())
                .then(|| (what.trim().to_owned(), how.to_owned()))
        })
        .collect()
}

/// One reply's `Try this:` lines as the chat page draws them, and the reply without them: each is `what` it
/// is with the address it opens (`link`), or the command it copies (`copy`), or the picture it shows
/// (`picture`). The id is the one the try list gives the same offer, so an Open on a local page reads the file
/// it names. Empty `tries` and the text unchanged when the reply has no offer.
pub(super) fn reply_tries(
    portal: &Portal,
    session: &str,
    at: u64,
    text: &str,
) -> (String, Vec<Value>) {
    let offers = offers(text);
    if offers.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let mut places = Places::new(portal);
    let project = places
        .state
        .as_ref()
        .and_then(|state| {
            let folder = state
                .sessions
                .iter()
                .flatten()
                .find(|row| row.id.as_str() == session)
                .map(|row| row.project.clone())?;
            shape::project_of(&places.projects, &folder).map(|project| project.key.clone())
        })
        .unwrap_or_default();
    let tries = offers
        .iter()
        .enumerate()
        .filter_map(|(n, (what, how))| {
            let id = format!("t:chat.{session}.{at}.{}", n + 1);
            let how = how_to_try(&mut places, &project, &id, how)?;
            Some(json!({
                "what": super::words::summary(&what.replace("**", ""), TITLE),
                "link": how.link,
                "copy": how.copy,
                "picture": how.picture,
            }))
        })
        .collect();
    let words = text
        .lines()
        .filter(|line| !is_offer_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    (words.trim().to_owned(), tries)
}

/// Whether `text` is a web address, which opens rather than copies.
fn is_web(text: &str) -> bool {
    text.starts_with("https://") || text.starts_with("http://")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}
