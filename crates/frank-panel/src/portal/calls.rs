//! The questions that wait for him, and his answers to them.
//!
//! What waits for him is the inbox's own word: an item whose line says `person`, one item per question.
//! An answer is kept in `sending.json` for `panel.undoSecs`, then sent once. The daemon takes one answer per
//! item, so an answer sent again after a restart is refused there and never reaches the chat twice.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use frank_panel_tabs::portal::research::content_type;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::inbox::{Inbox, InboxCall};
use frank_rpc::panel::wire::{InboxFrom, InboxLine, InboxLineState, PanelState};
use frank_rpc::protocol::ServerMsg;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::research;
use super::shape::{self, Call, CallOption, CallState, Project};
use super::{Ask, Portal, Refusal, Reply, Say, Tab, chat};

pub const TAB: Tab = Tab {
    name: "calls",
    read: Some(read),
    acts: &[("answer", act_answer), ("undo", act_undo)],
    rows: Some(rows),
    line: None,
    find: None,
    start: Some(start),
};

/// The store file: his answers by inbox item id.
const FILE: &str = "sending.json";
/// What a question's id on the page starts with, before the inbox item's id.
const PREFIX: &str = "q:";
/// The pictures the page shows, by file ending.
const PICTURES: [(&str, &str); 6] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
];
/// The one plain line shown in place of a picture the page cannot show.
const PICTURE_PROBLEM: &str = "Frank can’t show this picture.";

/// Where an answer given on the page stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "stage",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Stage {
    /// Can still be undone; sent at this time.
    Held { sends_at: u64 },
    /// On its way to the chat that asked. Too late to undo.
    Sending,
    /// The chat has it. Kept to say who answered.
    Sent,
    /// The inbox recorded it and closed the question, but the chat could not take it.
    Saved { why: String },
    /// It did not get there; the question is open again with this reason.
    Failed { why: String },
}

/// One answer he gave on the page.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Answer {
    /// His own words beside the ticks, or the one answer when the question has no ticks.
    text: String,
    /// The labels he ticked, in tick order. Absent in files written before ticks existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    selected: Vec<String>,
    /// The device he answered on.
    by: String,
    #[serde(flatten)]
    stage: Stage,
}

/// What an answer reads as on the page: the ticked labels in tick order, then his own words, joined with `, `.
fn shown(answer: &Answer) -> String {
    answer
        .selected
        .iter()
        .map(String::as_str)
        .chain([answer.text.as_str()])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

type Answers = BTreeMap<String, Answer>;

/// The answers as `sending.json` holds them, or why they can't be used. Only `start` reads the file.
static ANSWERS: Mutex<Result<Answers, Cow<'static, str>>> = Mutex::new(Err(Cow::Borrowed(
    "The page is still starting. Try again in a moment.",
)));
/// Wakes the sender when an answer is added.
static ADDED: Condvar = Condvar::new();

/// The part of an item the live document cuts short or leaves out. An item's text never changes, so each is
/// asked for once.
#[derive(Clone)]
struct Detail {
    body: String,
    picture: Option<PathBuf>,
    caption: Option<String>,
    /// Why an attached picture cannot be shown, absent when there is none or it shows.
    picture_problem: Option<String>,
    /// The file the question asks him to read, gated, and its caption.
    read: Option<PathBuf>,
    read_caption: Option<String>,
}

static DETAILS: Mutex<BTreeMap<String, Detail>> = Mutex::new(BTreeMap::new());

/// The ids of the questions `noticed` last saw waiting.
static WAITING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The questions still on the page, in the inbox's order: open ones, and answered ones not yet sent.
pub fn open(portal: &Portal) -> Vec<Call> {
    let calls = portal
        .feed
        .now()
        .map_or_else(Vec::new, |state| open_in(portal, &state));
    with_counts(portal, calls)
}

/// The questions he answered, newest first. `at` is when he answered.
pub fn answered(portal: &Portal) -> Vec<Call> {
    answered_with(portal, None)
}

/// Settled answers since the last Home visit, including the cutoff.
pub fn answered_since(portal: &Portal, since: u64) -> Vec<Call> {
    answered_with(portal, Some(since))
}

fn answered_with(portal: &Portal, since: Option<u64>) -> Vec<Call> {
    let Some(state) = portal.feed.now() else {
        return Vec::new();
    };
    let Some(inbox) = &state.inbox else {
        return Vec::new();
    };
    let projects = shape::projects(portal);
    let given = lock(&ANSWERS).as_ref().cloned().unwrap_or_default();
    let main = shape::main_chat(portal);
    let answered = |line: &InboxLine| {
        let short = call(portal, &state, &projects, line);
        let session = chat_session(&state, &projects, &main, line);
        let undelivered = line.undelivered.clone();
        let sent_at = if undelivered.is_some() {
            None
        } else {
            line.answered_at_ms
        };
        let reply = sent_at
            .zip(session.as_deref())
            .and_then(|(at, session)| chat::said_after(session, at));
        let answering = sent_at.is_some()
            && reply.is_none()
            && session
                .as_deref()
                .is_some_and(|session| chat::busy(portal, session));
        let to = projects
            .iter()
            .find(|project| project.key == short.project)
            .map_or_else(|| "main".to_owned(), |project| project.name.clone());
        Call {
            state: CallState::Answered,
            answer: match given.get(&line.id) {
                Some(answer) => Some(shown(answer)),
                None => line.answer.clone(),
            },
            at: line.answered_at_ms.unwrap_or(line.created_ms),
            by: given
                .get(&line.id)
                .map(|answer| answer.by.clone())
                .or_else(|| line.closed_by.clone()),
            problem: undelivered,
            sent_at,
            to: Some(to),
            reply,
            answering,
            chat: session,
            ..short
        }
    };
    let mut calls: Vec<Call> = inbox
        .settled
        .iter()
        .filter(|line| line.person && line.state == InboxLineState::Answered)
        .filter(|line| since.is_none_or(|at| line.answered_at_ms.is_some_and(|when| when >= at)))
        .map(answered)
        .collect();
    // An answer on its way (held, sending, or sent while the inbox still lists the question open) is the answered
    // post already; a sent answer the inbox has settled is too. A sent answer the inbox still holds open is open.
    if since.is_none() {
        for line in inbox.items.iter().filter(|line| line.person) {
            let on_its_way = match given.get(&line.id).map(|answer| &answer.stage) {
                Some(Stage::Held { .. } | Stage::Sending) => true,
                Some(Stage::Sent | Stage::Saved { .. }) => !is_open(portal, &line.id),
                _ => false,
            };
            if on_its_way {
                calls.push(answered(line));
            }
        }
    }
    with_counts(portal, calls)
}

/// Fills each question's reply count and his vote, from the votes and replies kept in memory.
fn with_counts(portal: &Portal, mut calls: Vec<Call>) -> Vec<Call> {
    if calls.is_empty() {
        return calls;
    }
    let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
    let replies = super::feed_posts::reply_counts(portal, &ids);
    let mine = super::votes::mine(portal, &ids);
    for call in &mut calls {
        call.replies = replies.get(&call.id).copied().unwrap_or(0);
        call.votes.mine = match mine.get(&call.id) {
            Some(&"up") => Some(shape::Vote::Up),
            Some(&"down") => Some(shape::Vote::Down),
            _ => None,
        };
    }
    calls
}

/// The chat session that asked a question, or that answers for its project: the asking session, else the
/// project's own chat, else the main chat.
fn chat_session(
    state: &PanelState,
    projects: &[Project],
    main: &Option<String>,
    line: &InboxLine,
) -> Option<String> {
    match line.from_kind {
        InboxFrom::Session => line.from_id.clone(),
        InboxFrom::Lane | InboxFrom::Root => shape::folder_of(state, line)
            .and_then(|folder| shape::project_of(projects, folder))
            .and_then(|project| project.chat.clone())
            .or_else(|| main.clone()),
    }
}

/// Tells the open pages when a question was asked or settled anywhere else, such as in the terminal.
pub fn noticed(portal: &Portal, state: &PanelState) {
    let waiting: Vec<String> = state
        .inbox
        .iter()
        .flat_map(|inbox| &inbox.items)
        .filter(|line| line.person)
        .map(|line| line.id.clone())
        .collect();
    let changed = {
        let mut last = lock(&WAITING);
        let changed = *last != waiting;
        *last = waiting;
        changed
    };
    if changed {
        portal.changes.touch(TAB.name);
    }
}

fn open_in(portal: &Portal, state: &PanelState) -> Vec<Call> {
    let Some(inbox) = &state.inbox else {
        return Vec::new();
    };
    let projects = shape::projects(portal);
    let given = lock(&ANSWERS).as_ref().cloned().unwrap_or_default();
    inbox
        .items
        .iter()
        .filter(|line| line.person)
        .filter_map(|line| {
            let mut call = call(portal, state, &projects, line);
            let Some(answer) = given.get(&line.id) else {
                return Some(call);
            };
            match &answer.stage {
                Stage::Held { sends_at } => {
                    call.state = CallState::Sending;
                    call.sends_at = Some(*sends_at);
                }
                Stage::Sending => call.state = CallState::Sending,
                // The question is open again: the box keeps what he typed.
                Stage::Failed { why } => {
                    call.problem = Some(why.clone());
                    call.answer = Some(answer.text.clone());
                    call.by = Some(answer.by.clone());
                    return Some(call);
                }
                // Reopened before the deadline: the live inbox is open again, so show its controls.
                Stage::Saved { .. } if is_open(portal, &line.id) => return Some(call),
                // Recorded and closed, but the chat could not take it: never shown as sent.
                Stage::Saved { why } => {
                    call.state = CallState::Answered;
                    call.answer = Some(shown(answer));
                    call.by = Some(answer.by.clone());
                    call.problem = Some(why.clone());
                    call.sent_at = None;
                    return Some(call);
                }
                // The document is older than the answer, or somebody opened the question again.
                Stage::Sent if !is_open(portal, &line.id) => return None,
                Stage::Sent => {}
            }
            call.answer = Some(shown(answer));
            call.by = Some(answer.by.clone());
            Some(call)
        })
        .collect()
}

/// An inbox line as an open question.
fn call(portal: &Portal, state: &PanelState, projects: &[Project], line: &InboxLine) -> Call {
    let project = project_of(state, projects, line);
    let Detail {
        body,
        picture,
        caption,
        picture_problem,
        read,
        read_caption,
    } = detail(portal, line, project);
    let has_picture = picture.is_some();
    let picture_link = picture.as_deref().and_then(research::mockup_link);
    let has_read = read.is_some();
    let read_name = read
        .as_deref()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned());
    let read_kind = read.as_deref().map(read_kind).map(str::to_owned);
    Call {
        id: format!("{PREFIX}{}", line.id),
        project: project.map_or_else(String::new, |project| project.key.clone()),
        who: who_asks(state, project, line),
        title: line.title.clone(),
        why: body,
        options: line
            .options
            .iter()
            .enumerate()
            .map(|(at, label)| CallOption {
                label: label.clone(),
                note: line.option_notes.get(at).cloned().flatten(),
            })
            .collect(),
        suggested: line.default_option.clone(),
        at: line.created_ms,
        picture: has_picture.then(|| format!("/api/calls?id={PREFIX}{}&picture=1", line.id)),
        picture_caption: if has_picture { caption } else { None },
        picture_link,
        picture_problem,
        read: has_read.then(|| format!("/api/calls?id={PREFIX}{}&read=1", line.id)),
        read_name,
        read_caption: if has_read { read_caption } else { None },
        read_kind,
        state: CallState::Open,
        answer: None,
        sends_at: None,
        problem: None,
        by: None,
        sent_at: None,
        to: None,
        reply: None,
        answering: false,
        chat: None,
        replies: 0,
        votes: shape::Votes::default(),
        multi: line.multi,
    }
}

/// The project whose folder holds the asking chat's or agent's folder; the deepest one when several do.
fn project_of<'a>(
    state: &PanelState,
    projects: &'a [Project],
    line: &InboxLine,
) -> Option<&'a Project> {
    shape::project_of(projects, shape::folder_of(state, line)?)
}

fn who_asks(state: &PanelState, project: Option<&Project>, line: &InboxLine) -> String {
    match (line.from_kind, project) {
        (InboxFrom::Lane, _) => {
            let label = line.from_label.clone().or_else(|| {
                state
                    .lanes
                    .iter()
                    .flatten()
                    .find(|lane| Some(lane.id.as_str()) == line.from_id.as_deref())
                    .and_then(|lane| lane.label.clone())
            });
            label.unwrap_or_else(|| "an agent".to_owned())
        }
        (InboxFrom::Session, Some(project)) => format!("the {} chat", project.name),
        (InboxFrom::Session, None) | (InboxFrom::Root, _) => "the Main chat".to_owned(),
    }
}

/// The question's whole text, its picture when it lies in an allowed folder after following links, and the
/// picture's caption. An agent's stopped work keeps the document's short text: its whole story is on the agent's
/// own page. When Frank can't be asked, the short text stands in until it can.
fn detail(portal: &Portal, line: &InboxLine, project: Option<&Project>) -> Detail {
    let short = || Detail {
        body: line.body.clone(),
        picture: None,
        caption: None,
        picture_problem: None,
        read: None,
        read_caption: None,
    };
    if line.unit.is_some() {
        return short();
    }
    if let Some(detail) = lock(&DETAILS).get(&line.id) {
        return detail.clone();
    }
    let Ok(ServerMsg::Inbox { items, .. }) = show(portal, &line.id) else {
        return short();
    };
    let Some(item) = items.into_iter().next() else {
        return short();
    };
    let attachments = item.attachments;
    // The kinds are read by their wire values (`image`, `file`), since this crate has no edge to frank-types.
    let picture_at = attachments.iter().position(|attachment| {
        serde_json::to_value(attachment.kind).is_ok_and(|kind| kind == "image")
            && picture_kind(Path::new(&attachment.path)).is_some()
    });
    let image_at = attachments.iter().position(|attachment| {
        serde_json::to_value(attachment.kind).is_ok_and(|kind| kind == "image")
    });
    // The read file is the first plain file that is not the picture.
    let read_at = attachments.iter().enumerate().position(|(at, attachment)| {
        Some(at) != picture_at
            && serde_json::to_value(attachment.kind).is_ok_and(|kind| kind == "file")
    });
    let picture = picture_at.and_then(|at| {
        let attachment = &attachments[at];
        match shown_file(portal, project, &attachment.path, true) {
            Some(path) if std::fs::File::open(&path).is_ok() => {
                Some((path, attachment.caption.clone()))
            }
            Some(path) => {
                eprintln!(
                    "frank-panel: calls: picture {} cannot be read",
                    path.display()
                );
                None
            }
            None => {
                eprintln!(
                    "frank-panel: calls: picture {} is outside the question's folders",
                    attachment.path
                );
                None
            }
        }
    });
    let picture_problem =
        (picture.is_none() && image_at.is_some()).then(|| PICTURE_PROBLEM.to_owned());
    let read = read_at.and_then(|at| {
        let attachment = &attachments[at];
        match shown_file(portal, project, &attachment.path, true) {
            Some(path) => Some((
                path,
                attachment
                    .caption
                    .clone()
                    .filter(|caption| !caption.trim().is_empty()),
            )),
            None => {
                eprintln!(
                    "frank-panel: calls: file {} is outside the question's folders",
                    attachment.path
                );
                None
            }
        }
    });
    let detail = Detail {
        body: item.body,
        picture: picture.as_ref().map(|(path, _)| path.clone()),
        caption: picture.and_then(|(_, caption)| caption),
        picture_problem,
        read: read.as_ref().map(|(path, _)| path.clone()),
        read_caption: read.as_ref().and_then(|(_, caption)| caption.clone()),
    };
    lock(&DETAILS).insert(line.id.clone(), detail.clone());
    detail
}

/// `path` as a regular file inside one of the question's project folders, the project's notes folder or the shared
/// research folder (`kb.dir`), with every link along the way resolved. With `shared`, it may also lie in another
/// project's notes folder.
fn shown_file(
    portal: &Portal,
    project: Option<&Project>,
    path: &str,
    shared: bool,
) -> Option<PathBuf> {
    let path = Path::new(path);
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let real = std::fs::canonicalize(path).ok()?;
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(project) = project {
        roots.extend(
            project
                .folders
                .iter()
                .map(|folder| PathBuf::from(folder.as_str())),
        );
        if let Some(notes) = &project.notes {
            roots.push(PathBuf::from(notes.as_str()));
        }
    }
    if let Some(kb) = &portal.settings.kb_dir {
        let kb = if kb.is_absolute() {
            kb.clone()
        } else {
            portal.agent_dir.join(kb)
        };
        roots.push(kb);
    }
    if shared {
        for other in shape::projects(portal) {
            if project.is_some_and(|own| own.key == other.key) {
                continue;
            }
            if let Some(notes) = other.notes {
                roots.push(PathBuf::from(notes));
            }
        }
    }
    let inside = roots.iter().any(|root| {
        std::fs::canonicalize(root).is_ok_and(|root| root.is_dir() && real.starts_with(&root))
    });
    if !inside {
        return None;
    }
    Some(real)
}

/// The kind a question's read file shows as on the page, by its ending.
fn read_kind(path: &Path) -> &'static str {
    let ending = path
        .extension()
        .and_then(|ending| ending.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ending.as_str() {
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "pdf" => "pdf",
        _ if picture_kind(path).is_some() => "image",
        _ => "file",
    }
}

fn picture_kind(path: &Path) -> Option<&'static str> {
    let ending = path.extension()?.to_str()?;
    PICTURES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(ending))
        .map(|(_, kind)| *kind)
}

fn ask_inbox(portal: &Portal, call: InboxCall) -> Result<ServerMsg, Refusal> {
    portal.daemon.call(Op::Inbox(Inbox { call }))
}

fn show(portal: &Portal, id: &str) -> Result<ServerMsg, Refusal> {
    ask_inbox(
        portal,
        InboxCall::Show {
            item: id.to_owned(),
        },
    )
}

/// Whether the inbox itself, not the live document, says the item is open.
fn is_open(portal: &Portal, id: &str) -> bool {
    match show(portal, id) {
        Ok(ServerMsg::Inbox { items, .. }) => items.first().is_some_and(|item| item.is_open()),
        _ => false,
    }
}

fn rows(portal: &Portal, state: &PanelState) -> Vec<(String, Value)> {
    open_in(portal, state)
        .into_iter()
        .map(|mut call| {
            shown_call(&mut call);
            (call.id.clone(), json!(call))
        })
        .collect()
}

/// One question as a list row shows it: its title, reason and answer in plain words. An opened question keeps the
/// words it was asked in.
pub(super) fn shown_call(call: &mut Call) {
    call.title = super::words::summary(&call.title, super::words::TITLE);
    call.why = super::words::summary(&call.why, super::words::BODY);
    call.answer = call
        .answer
        .as_deref()
        .map(|answer| super::words::summary(answer, super::words::ANSWER));
}

/// `{calls}`, all or one project's; with `id` and `picture`, that question's picture; with `id` and `read`, the file
/// it asks him to read.
fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    if ask.query.contains_key("picture") {
        return picture(portal, ask.id.unwrap_or_default());
    }
    if ask.query.contains_key("read") {
        return file(portal, ask.id.unwrap_or_default());
    }
    let mut calls = open(portal);
    if let Some(project) = ask.project {
        calls.retain(|call| call.project == project);
    }
    for call in &mut calls {
        shown_call(call);
    }
    Ok(Reply::Json(json!({ "calls": calls })))
}

/// Only a picture an inbox item carries is served, so the address can't name any other file.
fn picture(portal: &Portal, id: &str) -> Result<Reply, Refusal> {
    let gone = || Refusal::Missing("This picture is gone.".to_owned());
    let id = id.strip_prefix(PREFIX).ok_or_else(gone)?;
    let state = portal.feed.now().ok_or_else(gone)?;
    let line = asked_line(&state, id).ok_or_else(gone)?;
    let projects = shape::projects(portal);
    let project = project_of(&state, &projects, line);
    let path = detail(portal, line, project).picture.ok_or_else(gone)?;
    let kind = picture_kind(&path).ok_or_else(gone)?;
    let data = std::fs::read(&path).map_err(|_| gone())?;
    Ok(Reply::Bytes { kind, data })
}

/// Only a file an inbox item carries is served, so the address can't name any other file.
fn file(portal: &Portal, id: &str) -> Result<Reply, Refusal> {
    let gone = || Refusal::Missing("This file is gone.".to_owned());
    let id = id.strip_prefix(PREFIX).ok_or_else(gone)?;
    let state = portal.feed.now().ok_or_else(gone)?;
    let line = asked_line(&state, id).ok_or_else(gone)?;
    let projects = shape::projects(portal);
    let project = project_of(&state, &projects, line);
    let path = detail(portal, line, project).read.ok_or_else(gone)?;
    let data = std::fs::read(&path).map_err(|_| gone())?;
    Ok(Reply::Bytes {
        kind: content_type(&path),
        data,
    })
}

/// The person's inbox line a page's question id names, open or settled.
fn asked_line<'a>(state: &'a PanelState, id: &str) -> Option<&'a InboxLine> {
    state
        .inbox
        .iter()
        .flat_map(|inbox| inbox.items.iter().chain(&inbox.settled))
        .find(|line| line.person && line.id == id)
}

fn word<'a>(say: &Say<'a>, name: &str) -> Result<&'a str, Refusal> {
    say.body
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Refusal::Bad("There is nothing to send.".to_owned()))
}

/// The labels ticked on a multi-select question, in tick order. None when the page sent none.
fn picked(say: &Say) -> Result<Vec<String>, Refusal> {
    let Some(value) = say.body.get("selected") else {
        return Ok(Vec::new());
    };
    serde_json::from_value(value.clone())
        .map_err(|error| Refusal::Bad(format!("The ticked answers can't be read: {error}.")))
}

/// The inbox item behind a question's id on the page.
fn item_id<'a>(say: &Say<'a>) -> Result<&'a str, Refusal> {
    word(say, "id")?.strip_prefix(PREFIX).ok_or_else(gone)
}

fn gone() -> Refusal {
    Refusal::Missing("This question is gone.".to_owned())
}

/// The answers, or the refusal he sees while the store can't be read.
fn usable<'a>(
    answers: &'a mut Result<Answers, Cow<'static, str>>,
) -> Result<&'a mut Answers, Refusal> {
    answers
        .as_mut()
        .map_err(|why| Refusal::Down(why.to_string()))
}

fn save(portal: &Portal, answers: &Answers) -> Result<(), Refusal> {
    let bytes = serde_json::to_vec(answers)
        .map_err(|error| Refusal::Down(format!("Your answer could not be kept: {error}.")))?;
    portal.save(FILE, &bytes)
}

/// Keeps his answer until its time to be sent. Nothing leaves the page's program here.
fn act_answer(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let id = item_id(say)?;
    let text = say
        .body
        .get("text")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let selected = picked(say)?;
    if text.is_empty() && selected.is_empty() {
        return Err(Refusal::Bad("There is nothing to send.".to_owned()));
    }
    let ServerMsg::Inbox { items, .. } = show(portal, id).map_err(|refusal| match refusal {
        Refusal::Down(why) => Refusal::Down(why),
        Refusal::Bad(_) | Refusal::Missing(_) => gone(),
    })?
    else {
        return Err(gone());
    };
    let item = items.into_iter().next().ok_or_else(gone)?;

    let sends_at = {
        let mut held = lock(&ANSWERS);
        let answers = usable(&mut held)?;
        let before = answers.get(id).cloned();
        match &before {
            // Two devices: the first answer stands, and this one is told whose it is.
            Some(answer) if matches!(answer.stage, Stage::Held { .. } | Stage::Sending) => {
                return Err(already(answer));
            }
            Some(answer)
                if !item.is_open()
                    && matches!(answer.stage, Stage::Sent | Stage::Saved { .. }) =>
            {
                return Err(already(answer));
            }
            _ if !item.is_open() => {
                return Err(Refusal::Bad(
                    "This question is settled: it was answered in the terminal, or its time ran out."
                        .to_owned(),
                ));
            }
            _ => {}
        }
        // Ticked labels are the answer, so only a typed one is judged by the item's options.
        if selected.is_empty() && item.check_answer(text).is_err() {
            return Err(Refusal::Bad(
                "This one takes only the answers on its buttons.".to_owned(),
            ));
        }
        let sends_at = now_ms().saturating_add(portal.settings.undo_secs.saturating_mul(1000));
        answers.insert(
            id.to_owned(),
            Answer {
                text: text.to_owned(),
                selected,
                by: say.device.to_owned(),
                stage: Stage::Held { sends_at },
            },
        );
        if let Err(refusal) = save(portal, answers) {
            put_back(answers, id, before);
            return Err(refusal);
        }
        sends_at
    };
    ADDED.notify_all();
    portal.changes.touch(TAB.name);
    Ok(json!({ "sendsAt": sends_at }))
}

/// The refusal of a second answer, saying who gave the first.
fn already(first: &Answer) -> Refusal {
    Refusal::Bad(format!(
        "Already answered on {}: “{}”.",
        first.by,
        shown(first)
    ))
}

fn put_back(answers: &mut Answers, id: &str, before: Option<Answer>) {
    match before {
        Some(answer) => answers.insert(id.to_owned(), answer),
        None => answers.remove(id),
    };
}

/// Takes an answer back while it is still held here.
fn act_undo(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let id = item_id(say)?;
    {
        let mut held = lock(&ANSWERS);
        let answers = usable(&mut held)?;
        let Some(answer) = answers
            .get(id)
            .filter(|answer| matches!(answer.stage, Stage::Held { .. }))
            .cloned()
        else {
            return Err(Refusal::Bad(
                "Too late to undo: there is no answer waiting to be sent.".to_owned(),
            ));
        };
        answers.remove(id);
        if let Err(refusal) = save(portal, answers) {
            put_back(answers, id, Some(answer));
            return Err(refusal);
        }
    }
    portal.changes.touch(TAB.name);
    Ok(json!({}))
}

/// Reads the answers a stopped program left, then sends each at its time from one thread.
fn start(portal: &Arc<Portal>) {
    *lock(&ANSWERS) = load(&portal.store.join(FILE)).map_err(Cow::Owned);
    let portal = Arc::clone(portal);
    std::thread::spawn(move || {
        loop {
            let (id, answer) = next_due();
            portal.changes.touch(TAB.name);
            let stage = deliver(&portal, &id, &answer);
            settle(&portal, &id, stage);
            portal.changes.touch(TAB.name);
        }
    });
}

fn load(path: &Path) -> Result<Answers, String> {
    let read = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Answers::new()),
        Err(error) => Err(error.to_string()),
    };
    let mut answers = read.map_err(|error| {
        eprintln!("frank-panel: {}: {error}", path.display());
        "Your saved answers can't be read, so nothing can be answered here. Answer in the terminal."
            .to_owned()
    })?;
    // One was on its way when the program stopped: nobody knows whether it arrived, so it is sent again.
    for answer in answers.values_mut() {
        if answer.stage == Stage::Sending {
            answer.stage = Stage::Held { sends_at: 0 };
        }
    }
    Ok(answers)
}

/// Waits for the next answer whose time to undo is over and marks it on its way. The mark needs no save: a
/// program that stops now sends the answer when it starts again, whether the file says held or on its way.
fn next_due() -> (String, Answer) {
    let mut held = lock(&ANSWERS);
    loop {
        let next = held
            .iter()
            .flatten()
            .filter_map(|(id, answer)| match answer.stage {
                Stage::Held { sends_at } => Some((sends_at, id.clone())),
                _ => None,
            })
            .min();
        let Some((sends_at, id)) = next else {
            held = ADDED.wait(held).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let left = sends_at.saturating_sub(now_ms());
        if left > 0 {
            held = ADDED
                .wait_timeout(held, Duration::from_millis(left))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        if let Ok(answers) = held.as_mut()
            && let Some(answer) = answers.get_mut(&id)
        {
            answer.stage = Stage::Sending;
            return (id, answer.clone());
        }
    }
}

/// Sends one answer. A refusal of a question that is settled by now means it needs no answer any more: this
/// answer arrived before a restart, or the terminal was first.
fn deliver(portal: &Portal, id: &str, answer: &Answer) -> Option<Stage> {
    let text = answer.text.as_str();
    let sent = ask_inbox(
        portal,
        InboxCall::Answer {
            item: id.to_owned(),
            answer: text.to_owned(),
            selected: answer.selected.clone(),
            by: Some(answer.by.clone()),
        },
    );
    let refusal = match sent {
        Ok(_) => return Some(Stage::Sent),
        Err(refusal) => refusal,
    };
    if let Ok(ServerMsg::Inbox { items, .. }) = show(portal, id)
        && let Some(item) = items.first()
        && !item.is_open()
    {
        let value = json!(item);
        let answerer = value.get("closedBy").and_then(Value::as_str);
        let mine = value.get("answer").and_then(Value::as_str) == Some(text)
            && answerer.is_none_or(|who| who == answer.by);
        if mine {
            return Some(match value.get("undelivered").and_then(Value::as_str) {
                Some(why) => Stage::Saved {
                    why: why.to_owned(),
                },
                None => Stage::Sent,
            });
        }
        // Another answer already settled the question: drop this losing draft.
        return None;
    }
    let why = match refusal {
        Refusal::Down(why) => why,
        Refusal::Bad(why) | Refusal::Missing(why) => {
            eprintln!("frank-panel: the answer to {id} was refused: {why}");
            "The one who asked could not take your answer; it may have stopped. Send it again, or ask in the chat."
                .to_owned()
        }
    };
    Some(Stage::Failed { why })
}

/// Records what became of an answer, and forgets the answers to questions the inbox no longer lists.
fn settle(portal: &Portal, id: &str, stage: Option<Stage>) {
    let state = portal.feed.now();
    let mut held = lock(&ANSWERS);
    let Ok(answers) = held.as_mut() else {
        return;
    };
    match stage {
        Some(stage) => {
            if let Some(answer) = answers.get_mut(id) {
                answer.stage = stage;
            }
        }
        None => {
            answers.remove(id);
        }
    }
    if let Some(inbox) = state.as_ref().and_then(|state| state.inbox.as_ref()) {
        answers.retain(|kept, answer| {
            kept == id
                || matches!(answer.stage, Stage::Held { .. } | Stage::Sending)
                || inbox
                    .items
                    .iter()
                    .chain(&inbox.settled)
                    .any(|line| line.id == *kept)
        });
    }
    // An answer left as held on disk is sent again after a restart, and refused there as already given.
    if let Err(refusal) = save(portal, answers) {
        let (Refusal::Bad(why) | Refusal::Missing(why) | Refusal::Down(why)) = refusal;
        eprintln!("frank-panel: {FILE} was not saved after an answer was sent: {why}");
    }
}
