//! Replies under a post: the one store for every kind of post, and the way there and back.
//!
//! A thread is a file of lines that is only ever added to: a comment, or a later state of one.
//! His reply is written down before it is sent, as `failed`, and becomes `waiting` once the chat
//! has it. So a stop at any moment leaves a reply he can see and send again, never a lost one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use frank_rpc::panel::create_dir_all_private;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::shape::{self, Comment, CommentState, Thread};
use super::{Ask, Portal, Refusal, Reply, Say, Tab, calls, chat, posts, research};

pub const TAB: Tab = Tab {
    name: "thread",
    read: Some(open),
    acts: &[("reply", reply)],
    rows: None,
    line: None,
    find: None,
    start: None,
};

/// His own name on a comment.
const YOU: &str = "you";

/// One line of a thread's file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Line {
    Comment(Comment),
    State { id: String, state: CommentState },
}

/// What only this process knows. Holding the lock also keeps two writers off one file.
struct Desk {
    /// His replies on their way to a chat right now, shown as `sent`.
    sending: BTreeSet<String>,
    /// The number in the newest comment id.
    last: u128,
}

static DESK: Mutex<Desk> = Mutex::new(Desk {
    sending: BTreeSet::new(),
    last: 0,
});

fn desk() -> MutexGuard<'static, Desk> {
    DESK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a reply is about, in the words the chat is given.
struct Subject {
    project: String,
    title: String,
    /// The question, while it still waits for his answer.
    call: Option<Value>,
    /// The post, or the question once it is answered.
    post: Option<Value>,
}

/// `GET /api/thread?id=<post id>`: the post or question and its replies as a tree.
fn open(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let asked_id = ask
        .id
        .ok_or_else(|| Refusal::Bad("Which post? The address has no id.".to_owned()))?;
    let id = kept_id(portal, &asked_id);
    let subject = subject(portal, &id)?;
    let comments = load(portal, &id)?;
    let name = shape::projects(portal)
        .into_iter()
        .find(|project| project.key == subject.project)
        .map(|project| project.name);
    Ok(Reply::Json(json!({
        "id": id,
        "project": subject.project,
        "projectName": name,
        "call": subject.call,
        "post": subject.post,
        "count": comments.len(),
        "comments": tree(&comments),
    })))
}

/// How many replies each post has. A post with none is left out. The research pieces' comment files are all found
/// from one read of the research index.
pub fn counts(portal: &Portal, ids: &[&str]) -> BTreeMap<String, usize> {
    let (research_ids, shared_ids): (Vec<&str>, Vec<&str>) =
        ids.iter().copied().partition(|id| id.starts_with("r:"));
    let mut files: BTreeMap<PathBuf, BTreeSet<&str>> = BTreeMap::new();
    for (id, file) in research::comments_files(portal, &research_ids) {
        files.entry(file).or_default().insert(id);
    }
    if !shared_ids.is_empty() {
        files
            .entry(portal.store.join("replies.jsonl"))
            .or_default()
            .extend(shared_ids);
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (file, wanted) in files {
        for comment in read(&file).unwrap_or_default() {
            if wanted.contains(comment.post.as_str()) {
                *counts.entry(comment.post).or_default() += 1;
            }
        }
    }
    counts
}

/// The replies under a post, oldest first. A file that cannot be read gives none here; opening the
/// thread or replying in it says why.
pub fn list(portal: &Portal, post: &str) -> Vec<Comment> {
    load(portal, post).unwrap_or_default()
}

/// The replies under any of `posts`, oldest first, read from their file once and with each in its newest
/// state. A file that cannot be read gives none here.
pub fn list_many(portal: &Portal, posts: &[&str]) -> Vec<Comment> {
    let Some(first) = posts.first() else {
        return Vec::new();
    };
    let Ok(path) = file(portal, first) else {
        return Vec::new();
    };
    let Ok(mut comments) = read(&path) else {
        return Vec::new();
    };
    let desk = desk();
    let wanted: BTreeSet<&str> = posts.iter().copied().collect();
    comments.retain(|c| wanted.contains(c.post.as_str()));
    for comment in &mut comments {
        if desk.sending.contains(&comment.id) {
            comment.state = CommentState::Sent;
        }
    }
    comments
}

/// Put a comment under a post without sending it to anyone.
pub fn add(
    portal: &Portal,
    post: &str,
    parent: Option<&str>,
    part: Option<&str>,
    who: &str,
    text: &str,
) -> Result<Comment, Refusal> {
    let thread = Thread {
        post: post.to_owned(),
        parent: parent.map(str::to_owned),
        part: part.map(str::to_owned),
    };
    let comment = write(portal, &mut desk(), &thread, who, text, CommentState::Sent)?;
    changed(portal, post);
    Ok(comment)
}

/// Keep his answer on a step until a chat is started to take it, without sending it yet.
pub fn hold(portal: &Portal, post: &str, text: &str) -> Result<Comment, Refusal> {
    let thread = Thread {
        post: post.to_owned(),
        parent: None,
        part: None,
    };
    let comment = write(portal, &mut desk(), &thread, YOU, text, CommentState::Held)?;
    changed(portal, post);
    Ok(comment)
}

/// A held answer has been sent to the chat, so it no longer waits for one.
pub fn release(portal: &Portal, post: &str, id: &str) -> Result<(), Refusal> {
    let done = mark(portal, post, id, CommentState::Sent);
    changed(portal, post);
    done
}

/// The chat's answer to a line sent with `chat::ask`: it goes under the reply that asked. The chat
/// may bring the same answer twice after a restart; the second one changes nothing.
pub fn answered(portal: &Portal, back: &Thread, who: &str, text: &str) -> Result<(), Refusal> {
    {
        let mut desk = desk();
        let here = load_with(portal, &desk, &back.post)?;
        let known = back.parent.is_some()
            && here
                .iter()
                .any(|c| c.parent == back.parent && c.who == who && c.text == text);
        if !known {
            write(portal, &mut desk, back, who, text, CommentState::Sent)?;
        }
        if let Some(asked) = &back.parent {
            mark(portal, &back.post, asked, CommentState::Answered)?;
        }
    }
    changed(portal, &back.post);
    Ok(())
}

/// The turn that took his reply ended with no answer, so he can send it again.
pub fn failed(portal: &Portal, back: &Thread) -> Result<(), Refusal> {
    if let Some(asked) = &back.parent {
        let desk = desk();
        // `waiting` is about to be written and would hide this; the chat tries again.
        if desk.sending.contains(asked) {
            return Err(Refusal::Down("This reply is still being sent.".to_owned()));
        }
        mark(portal, &back.post, asked, CommentState::Failed)?;
    }
    changed(portal, &back.post);
    Ok(())
}

/// What the page posts with `reply`.
#[derive(Deserialize)]
struct Said {
    post: String,
    parent: Option<String>,
    part: Option<String>,
    text: String,
}

/// Keep his reply, show it, send it to the project's chat. The same words in the same place as a
/// reply that failed send that one again.
fn reply(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let said = Said::deserialize(say.body).map_err(|error| {
        Refusal::Bad(format!("The page sent a reply Frank can’t read: {error}."))
    })?;
    let post = kept_id(portal, &said.post);
    let (post, parent) = (post.as_str(), said.parent.as_deref());
    let text = said.text.trim();
    if text.is_empty() {
        return Err(Refusal::Bad("Write something first.".to_owned()));
    }
    let subject = subject(portal, post)?;

    let (comment, above) = {
        let mut desk = desk();
        let here = load_with(portal, &desk, post)?;
        let above = match parent {
            Some(id) => Some(here.iter().find(|c| c.id == id).cloned().ok_or_else(|| {
                Refusal::Missing("The reply you are answering is no longer there.".to_owned())
            })?),
            None => None,
        };
        // Everything under a comment on a paragraph belongs to that paragraph.
        let part = match &above {
            Some(above) => above.part.clone(),
            None => said.part.clone(),
        };
        let again = here.into_iter().find(|c| {
            c.who == YOU
                && c.state == CommentState::Failed
                && c.parent.as_deref() == parent
                && c.part == part
                && c.text == text
        });
        let comment = match again {
            Some(comment) => comment,
            None => {
                let thread = Thread {
                    post: post.to_owned(),
                    parent: said.parent.clone(),
                    part,
                };
                write(portal, &mut desk, &thread, YOU, text, CommentState::Failed)?
            }
        };
        desk.sending.insert(comment.id.clone());
        (comment, above)
    };
    changed(portal, post);

    let paragraph = comment
        .part
        .as_deref()
        .and_then(|part| research::paragraph(portal, post, part));
    let line = line(&subject, paragraph.as_deref(), above.as_ref(), text);
    let back = Thread {
        post: post.to_owned(),
        parent: Some(comment.id.clone()),
        part: comment.part,
    };
    let sent = chat::ask(portal, &subject.project, &line, back);

    let kept = {
        let mut desk = desk();
        desk.sending.remove(&comment.id);
        match &sent {
            Ok(()) => mark(portal, post, &comment.id, CommentState::Waiting),
            Err(_) => Ok(()),
        }
    };
    changed(portal, post);
    kept?;
    // It is kept either way, so this is no refusal: the page shows it with "Send again".
    Ok(match sent {
        Ok(()) => json!({"id": comment.id, "sent": true}),
        Err(Refusal::Bad(why) | Refusal::Missing(why) | Refusal::Down(why)) => {
            let offer = chat::offer(&why);
            json!({"id": comment.id, "sent": false, "why": why, "offer": offer})
        }
    })
}

/// The line the chat reads: what he is replying to, then his words.
fn line(subject: &Subject, paragraph: Option<&str>, above: Option<&Comment>, text: &str) -> String {
    let mut line = format!("On “{}”", subject.title);
    if let Some(paragraph) = paragraph {
        line.push_str(&format!(", the paragraph “{paragraph}”"));
    }
    if let Some(above) = above {
        let who = if above.who == YOU {
            "my own comment"
        } else {
            above.who.as_str()
        };
        line.push_str(&format!(", replying to {who} (“{}”)", above.text));
    }
    line.push_str(": ");
    line.push_str(text);
    if subject.call.is_some() {
        line.push_str("\n\n(This is not my answer to that question. It stays open.)");
    }
    line
}

/// The thread's post id: a job's `l:<lane>` id becomes the id of the post `posts::job` finds for it.
fn kept_id(portal: &Portal, id: &str) -> String {
    if let Some(lane) = id.strip_prefix("l:")
        && let Some(post) = posts::job(portal, lane)
    {
        return post.id;
    }
    id.to_owned()
}

fn subject(portal: &Portal, id: &str) -> Result<Subject, Refusal> {
    if id.starts_with("q:") {
        let call = calls::open(portal)
            .into_iter()
            .chain(calls::answered(portal))
            .find(|call| call.id == id);
        if let Some(call) = call {
            let mut item = json!(call);
            let answered = item["state"] == "answered";
            if answered {
                item["kind"] = json!("chose");
                item["body"] = item["why"].take();
            }
            let (call_item, post) = if answered {
                (None, Some(item))
            } else {
                (Some(item), None)
            };
            return Ok(Subject {
                project: call.project,
                title: call.title,
                call: call_item,
                post,
            });
        }
    }
    let found = if id.starts_with("r:") {
        research::pieces(portal, None)
            .into_iter()
            .find(|post| post.id == id)
            .or_else(|| research::opened_post(id))
    } else if let Some(lane) = id.strip_prefix("l:") {
        posts::job(portal, lane)
    } else {
        posts::all(portal, None)
            .into_iter()
            .find(|post| post.id == id)
    };
    let post = found.ok_or_else(|| Refusal::Missing("This post is no longer there.".to_owned()))?;
    Ok(Subject {
        call: None,
        post: Some(json!(post)),
        project: post.project,
        title: post.title,
    })
}

/// Tell the open pages: the thread itself, and the tab that shows how many replies it has.
fn changed(portal: &Portal, post: &str) {
    portal.changes.touch("thread");
    portal.changes.touch(match post.split_once(':') {
        Some(("r", _)) => "research",
        Some(("s", _)) => "plan",
        _ => "posts",
    });
}

/// Replies nested under what they answer, in the order they were written. One whose parent cannot
/// be read stands at the top, so nothing is hidden.
fn tree(comments: &[Comment]) -> Vec<Value> {
    let ids: BTreeSet<&str> = comments.iter().map(|c| c.id.as_str()).collect();
    let mut under: BTreeMap<Option<&str>, Vec<&Comment>> = BTreeMap::new();
    for comment in comments {
        let parent = comment.parent.as_deref().filter(|id| ids.contains(id));
        under.entry(parent).or_default().push(comment);
    }
    branch(&under, None)
}

fn branch(under: &BTreeMap<Option<&str>, Vec<&Comment>>, parent: Option<&str>) -> Vec<Value> {
    let Some(comments) = under.get(&parent) else {
        return Vec::new();
    };
    comments
        .iter()
        .map(|comment| {
            let mut value = json!(comment);
            value["replies"] = Value::Array(branch(under, Some(&comment.id)));
            value
        })
        .collect()
}

/// A piece of research keeps its comments beside the notes; every other post shares one file.
fn file(portal: &Portal, post: &str) -> Result<PathBuf, Refusal> {
    if post.starts_with("r:") {
        research::comments_file(portal, post)
    } else {
        Ok(portal.store.join("replies.jsonl"))
    }
}

fn load(portal: &Portal, post: &str) -> Result<Vec<Comment>, Refusal> {
    load_with(portal, &desk(), post)
}

/// The comments of one post, each in its newest state.
fn load_with(portal: &Portal, desk: &Desk, post: &str) -> Result<Vec<Comment>, Refusal> {
    let mut comments = read(&file(portal, post)?)
        .map_err(|error| Refusal::Down(format!("The replies can’t be read: {error}.")))?;
    comments.retain(|c| c.post == post);
    for comment in &mut comments {
        if desk.sending.contains(&comment.id) {
            comment.state = CommentState::Sent;
        }
    }
    Ok(comments)
}

/// Every comment in a file, oldest first. A line cut short by a crash is passed over. An answer
/// can arrive before `waiting` is written, so `answered` is never taken back.
fn read(path: &Path) -> io::Result<Vec<Comment>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut comments: Vec<Comment> = Vec::new();
    let mut places = BTreeMap::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        match serde_json::from_slice(line) {
            Ok(Line::Comment(comment)) => {
                places.insert(comment.id.clone(), comments.len());
                comments.push(comment);
            }
            Ok(Line::State { id, state }) => {
                if let Some(place) = places.get(&id)
                    && comments[*place].state != CommentState::Answered
                {
                    comments[*place].state = state;
                }
            }
            Err(_) => {}
        }
    }
    Ok(comments)
}

fn write(
    portal: &Portal,
    desk: &mut Desk,
    thread: &Thread,
    who: &str,
    text: &str,
    state: CommentState,
) -> Result<Comment, Refusal> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    desk.last = now.as_micros().max(desk.last + 1);
    let comment = Comment {
        id: format!("c:{}", desk.last),
        post: thread.post.clone(),
        parent: thread.parent.clone(),
        part: thread.part.clone(),
        who: who.to_owned(),
        text: text.to_owned(),
        at: now.as_millis() as u64,
        state,
    };
    append(portal, &thread.post, &Line::Comment(comment.clone()))?;
    Ok(comment)
}

/// Call with the desk locked.
fn mark(portal: &Portal, post: &str, id: &str, state: CommentState) -> Result<(), Refusal> {
    let id = id.to_owned();
    append(portal, post, &Line::State { id, state })
}

fn append(portal: &Portal, post: &str, line: &Line) -> Result<(), Refusal> {
    append_line(&file(portal, post)?, line)
        .map_err(|error| Refusal::Down(format!("The reply can’t be saved: {error}.")))
}

fn append_line(path: &Path, line: &Line) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_dir_all_private(dir)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let mut bytes = Vec::new();
    if !ends_a_line(&mut file)? {
        bytes.push(b'\n');
    }
    serde_json::to_writer(&mut bytes, line)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    file.sync_data()
}

/// Whether the file is empty or ends in a newline, so the next line starts on its own.
fn ends_a_line(file: &mut File) -> io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}
