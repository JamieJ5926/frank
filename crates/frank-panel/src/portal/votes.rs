//! His votes on posts: one press up or down, kept so the project's chat can read them.
//!
//! `votes.jsonl` is only ever added to, one line for each press, and the newest line for a post
//! counts. The file is read once; after that the memory follows each line this process writes.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::shape::{self, Post};
use super::{Portal, Refusal, Say, Tab, calls, posts, research};

pub const TAB: Tab = Tab {
    name: "votes",
    read: None,
    acts: &[("vote", vote)],
    rows: None,
    line: None,
    find: None,
    start: None,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Way {
    Up,
    Down,
    /// Taken back.
    None,
}

/// One line of the file. The project and title are there for whoever reads the file by itself.
#[derive(Serialize, Deserialize)]
struct Line {
    post: String,
    project: String,
    title: String,
    way: Way,
    /// Epoch milliseconds.
    at: u64,
    device: String,
}

/// What the file says now.
struct Memory {
    /// The posts with a vote that stands.
    votes: BTreeMap<String, &'static str>,
    /// The file ends in a line cut short, so the next one has to start on a new line.
    torn: bool,
}

impl Memory {
    fn set(&mut self, post: String, way: Way) {
        match way {
            Way::Up => self.votes.insert(post, "up"),
            Way::Down => self.votes.insert(post, "down"),
            Way::None => self.votes.remove(&post),
        };
    }
}

/// `None` until the file is read, and again after a write that failed part-way. Holding the lock
/// also keeps two presses from writing at once.
static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

fn memory() -> MutexGuard<'static, Option<Memory>> {
    MEMORY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// His vote on each of these posts, `up` or `down`. A post without one is left out. A file that
/// cannot be read gives none here; the next press says why.
pub fn mine(portal: &Portal, ids: &[&str]) -> BTreeMap<String, &'static str> {
    let mut slot = memory();
    let Ok(memory) = known(portal, &mut slot) else {
        return BTreeMap::new();
    };
    ids.iter()
        .filter_map(|id| Some(((*id).to_owned(), *memory.votes.get(*id)?)))
        .collect()
}

/// What the page posts with `vote`.
#[derive(Deserialize)]
struct Pressed {
    post: String,
    way: Way,
}

/// Keep the vote and tell the open pages. Nothing is sent to a chat.
fn vote(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let pressed = Pressed::deserialize(say.body).map_err(|error| {
        Refusal::Bad(format!("The page sent a vote Frank can’t read: {error}."))
    })?;
    // Before the lock: the list of posts asks `mine` for its votes.
    let post = find(portal, &pressed.post)?;
    let line = Line {
        post: post.id,
        project: post.project,
        title: post.title,
        way: pressed.way,
        at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        device: say.device.to_owned(),
    };
    {
        let mut slot = memory();
        let memory = known(portal, &mut slot)?;
        match append(&file(portal), memory.torn, &line) {
            Ok(()) => {
                memory.torn = false;
                memory.set(line.post, line.way);
            }
            Err(error) => {
                *slot = None;
                return Err(Refusal::Down(format!("The vote can’t be saved: {error}.")));
            }
        }
    }
    portal.changes.touch("posts");
    // The post's own page, and the research list, show the vote too.
    portal.changes.touch("thread");
    if pressed.post.starts_with("r:") {
        portal.changes.touch("research");
    }
    Ok(json!({"post": pressed.post, "way": pressed.way}))
}

fn find(portal: &Portal, id: &str) -> Result<Post, Refusal> {
    if id.starts_with("q:") {
        let call = calls::open(portal)
            .into_iter()
            .chain(calls::answered(portal))
            .find(|call| call.id == id)
            .ok_or_else(|| Refusal::Missing("This question is no longer there.".to_owned()))?;
        let kind = if call.state == shape::CallState::Answered {
            shape::PostKind::Chose
        } else {
            shape::PostKind::Call
        };
        return Ok(Post {
            id: call.id,
            project: call.project,
            kind,
            who: call.who,
            title: call.title,
            body: call.why,
            copy: None,
            answer: call.answer,
            details: None,
            at: call.at,
            picture: call.picture,
            link: None,
            replies: 0,
            votes: shape::Votes { mine: None },
            tried: None,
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
        });
    }
    let all = if id.starts_with("r:") {
        research::pieces(portal, None)
    } else {
        posts::all(portal, None)
    };
    all.into_iter()
        .find(|post| post.id == id)
        .ok_or_else(|| Refusal::Missing("This post is no longer there.".to_owned()))
}

fn file(portal: &Portal) -> PathBuf {
    portal.store.join("votes.jsonl")
}

/// The memory, read from the file the first time.
fn known<'a>(portal: &Portal, slot: &'a mut Option<Memory>) -> Result<&'a mut Memory, Refusal> {
    let memory = match slot.take() {
        Some(memory) => memory,
        None => read(&file(portal))
            .map_err(|error| Refusal::Down(format!("The votes can’t be read: {error}.")))?,
    };
    Ok(slot.insert(memory))
}

/// A line cut short by a crash is passed over.
fn read(path: &Path) -> io::Result<Memory> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let mut memory = Memory {
        votes: BTreeMap::new(),
        torn: bytes.last().is_some_and(|last| *last != b'\n'),
    };
    for line in bytes.split(|byte| *byte == b'\n') {
        if let Ok(line) = serde_json::from_slice::<Line>(line) {
            memory.set(line.post, line.way);
        }
    }
    Ok(memory)
}

fn append(path: &Path, torn: bool, line: &Line) -> io::Result<()> {
    let mut bytes = Vec::new();
    if torn {
        bytes.push(b'\n');
    }
    serde_json::to_writer(&mut bytes, line)?;
    bytes.push(b'\n');
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&bytes)?;
    file.sync_data()
}
