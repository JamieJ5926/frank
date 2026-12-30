//! The chat tab: read a project's chat or the main chat, type into it, and watch the reply come.
//!
//! The chats live in the daemon. A line goes in as `Op::Msg`, which starts a turn in an idle chat
//! and steers a running one. The text comes out of an observer attach, one thread per chat, and
//! only for a chat an open page shows or that still owes an answer to `ask`. An observer is
//! never sent a question: the chat keeps the question open in the inbox and waits for the answer
//! there, as a chat with no client attached does.
//!
//! `asked.json` holds the lines whose answer is still to come. The transcript says which reply
//! belongs to which line, so a restart of this program or of the daemon loses no answer.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_rpc::commands::entries::Op;
use frank_rpc::commands::start_chat::StartChatRequest;
use frank_rpc::commands::{cancel::Cancel, msg::Msg};
use frank_rpc::panel::handover::RoundRun;
use frank_rpc::panel::wire::{PanelState, SessionPhase, SessionRowView};
use frank_rpc::panel::{create_dir_all_private, durable_write_private};
use frank_rpc::protocol::{LiveState, ServerMsg, SessionSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::chat_lines::{
    End, Line, cut, line_of, lines_of, lines_of_with, see, take_ask, text_of, typed,
};
use super::shape::{self, Project, Thread, Turn};
use super::{Ask, Hit, Portal, Refusal, Reply, Say, Tab, plan, thread};

pub const TAB: Tab = Tab {
    name: "chat",
    read: Some(open),
    acts: &[
        ("say", act_say),
        ("startChat", act_start_chat),
        ("openTab", act_open_tab),
        ("stopTurn", act_stop_turn),
    ],
    rows: Some(rows),
    line: Some(line),
    find: Some(find),
    start: Some(start),
};

/// The key of the chat that belongs to no project, as in `#chat/main`.
const MAIN: &str = "main";
/// Why a project line has nowhere to go when neither it nor Frank has a chat.
pub const NO_PROJECT_CHAT: &str =
    "This project has no chat yet, and there is no main chat to take its messages.";
const YOU: &str = "you";
const FRANK: &str = "frank";
const ASKED_FILE: &str = "asked.json";
const LOOK_AGAIN_SECS: u64 = 1;
const LOOK_AGAIN_MAX_SECS: u64 = 30;
const STEP_MS: u64 = 200;
const TAB_FAILS_WITHIN_SECS: u64 = 2;
/// How long a reader waits before it looks again at whether anyone still needs it, and before it
/// joins a chat again after losing it.
const LOOK_AGAIN: Duration = Duration::from_secs(LOOK_AGAIN_SECS);
/// The longest wait between two attaches that keep failing. A chat whose model is switched off
/// fails every attach, and each one re-reads the transcript; the wait doubles up to this.
const LOOK_AGAIN_MAX: Duration = Duration::from_secs(LOOK_AGAIN_MAX_SECS);
/// The time between two updates of a reply that is being written.
const STEP: Duration = Duration::from_millis(STEP_MS);
/// How long the terminal program gets to say it failed before the page is told it started.
const TAB_FAILS_WITHIN: Duration = Duration::from_secs(TAB_FAILS_WITHIN_SECS);
/// Characters of a chat reply kept on an answered question's receipt.
const REPLY_CHARS: usize = 240;
/// The chats the feed keeps read, so their first words after an answer are known without asking in a request.
static WANTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

// ---------- which chat ----------

/// One chat of the page's list.
struct Chat {
    key: String,
    title: String,
    colour: Option<String>,
    waiting: u64,
    row: SessionRowView,
}

fn session_row<'a>(state: &'a PanelState, session: &str) -> Option<&'a SessionRowView> {
    state
        .sessions
        .iter()
        .flatten()
        .find(|row| row.id == session)
}

/// Every chat there is: the main one first, then the projects that have their own.
fn chats(portal: &Portal, state: &PanelState) -> Vec<Chat> {
    let main = shape::main_chat(portal)
        .and_then(|session| session_row(state, &session).cloned())
        .map(|row| Chat {
            key: MAIN.to_owned(),
            title: "Main chat".to_owned(),
            colour: None,
            waiting: 0,
            row,
        });
    let own = shape::projects(portal).into_iter().filter_map(|project| {
        let row = session_row(state, project.chat.as_deref()?)?.clone();
        Some(Chat {
            key: project.key,
            title: project.name,
            colour: project.colour,
            waiting: project.waiting,
            row,
        })
    });
    main.into_iter().chain(own).collect()
}

pub(super) fn link_for_session(
    portal: &Portal,
    state: &PanelState,
    session: Option<&str>,
) -> Option<String> {
    let session = session.filter(|id| !id.is_empty())?;
    chats(portal, state)
        .into_iter()
        .find(|chat| chat.row.id == session)
        .map(|chat| format!("#chat/{}", chat.key))
}

fn state(portal: &Portal) -> Result<Arc<PanelState>, Refusal> {
    portal
        .feed
        .now()
        .ok_or_else(|| Refusal::Down("Frank is not running.".to_owned()))
}

/// The chat a project's lines go to: its own, or the main chat when it has none. An empty key is
/// the main chat.
fn find_chat(portal: &Portal, state: &PanelState, project: &str) -> Result<Chat, Refusal> {
    let mut all = chats(portal, state);
    if let Some(at) = all.iter().position(|chat| chat.key == project) {
        return Ok(all.swap_remove(at));
    }
    let main = project.is_empty() || project == MAIN;
    if !main && !shape::projects(portal).iter().any(|p| p.key == project) {
        return Err(Refusal::Missing("There is no such project.".to_owned()));
    }
    match all.into_iter().next() {
        Some(chat) if chat.key == MAIN => Ok(chat),
        _ if main => Err(Refusal::Missing("There is no main chat yet.".to_owned())),
        _ => Err(Refusal::Missing(NO_PROJECT_CHAT.to_owned())),
    }
}

/// The one-click way out of a refusal, when the page can offer one.
pub fn offer(why: &str) -> Option<&'static str> {
    (why == NO_PROJECT_CHAT).then_some("startChat")
}

fn is_busy(row: &SessionRowView) -> bool {
    matches!(
        row.state,
        SessionPhase::Reading
            | SessionPhase::Generating
            | SessionPhase::Running
            | SessionPhase::Queued
            | SessionPhase::AwaitingApproval
            | SessionPhase::WaitingOnAsk
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// What this program knows of one chat it follows.
#[derive(Default)]
struct Talk {
    /// The project keys the open pages show this chat under.
    keys: BTreeSet<String>,
    lines: Vec<Line>,
    /// The asks read from the transcript's tool results, by call id.
    asks: BTreeMap<String, Vec<(String, String)>>,
    /// Where `lines` starts in the transcript.
    first: usize,
    /// Whether the newest replies answer a round Frank started.
    run: RoundRun,
    /// The reply being written, and when it began.
    live: Option<(String, u64)>,
    /// His lines the running turn has not taken yet.
    queued: Vec<String>,
    busy: bool,
    generation: u64,
}

impl Talk {
    fn read(&mut self, snapshot: &SessionSnapshot) {
        let messages = json!(snapshot.messages);
        for message in messages.as_array().into_iter().flatten() {
            take_ask(message, &mut self.asks);
        }
        self.run = RoundRun::starting(snapshot.window.round);
        self.lines = lines_of_with(&messages, &self.asks, &mut self.run);
        self.first = snapshot.window.first_index;
        self.live = snapshot.partial.as_ref().map(|partial| {
            let partial = json!(partial);
            let at = partial["timestamp"].as_u64().unwrap_or_default();
            (text_of(&partial["content"]), at)
        });
        self.queued = [&snapshot.steers[..], &snapshot.follow_ups[..]].concat();
        self.busy = is_running(&snapshot.status);
        self.generation = snapshot.status.generation;
    }

    /// Takes in what the daemon says about the chat.
    fn hear(&mut self, message: ServerMsg) -> Heard {
        match message {
            ServerMsg::Event { event } => return self.hear_event(&json!(event)),
            ServerMsg::TurnStarted => self.busy = true,
            ServerMsg::TurnEnded { .. } => self.live = None,
            ServerMsg::Status { status, .. } => {
                if status.generation != self.generation {
                    return Heard::Stale;
                }
                self.busy = is_running(&status);
            }
            ServerMsg::Queue { steers, follow_ups } => {
                self.queued = [steers, follow_ups].concat();
            }
            ServerMsg::Resync { .. } => return Heard::Stale,
            _ => return Heard::Nothing,
        }
        Heard::Changed
    }

    fn hear_event(&mut self, event: &Value) -> Heard {
        let message = &event["message"];
        match event["type"].as_str() {
            Some("message_start") if message["role"] == "assistant" => {
                let at = message["timestamp"].as_u64().unwrap_or_default();
                self.live = Some((text_of(&message["content"]), at));
            }
            Some("message_update") => {
                let update = &event["event"];
                let Some((text, _)) = &mut self.live else {
                    return Heard::Nothing;
                };
                match update["type"].as_str() {
                    Some("text_start") if !text.is_empty() => text.push_str("\n\n"),
                    Some("text_delta") => {
                        text.push_str(update["delta"].as_str().unwrap_or_default());
                        return Heard::Writing;
                    }
                    _ => return Heard::Nothing,
                }
            }
            Some("message_end") => {
                see(&mut self.run, message);
                if message["role"] == "toolResult" {
                    take_ask(message, &mut self.asks);
                    return Heard::Nothing;
                }
                let Some(line) = line_of(message, &self.asks, self.run.open()) else {
                    return Heard::Nothing;
                };
                if line.end == End::Said {
                    let taken = self.queued.iter().position(|q| q.trim() == line.text);
                    if let Some(at) = taken {
                        self.queued.remove(at);
                    }
                } else {
                    self.live = None;
                }
                self.lines.push(line);
            }
            _ => return Heard::Nothing,
        }
        Heard::Changed
    }

    /// The chat as the page draws it, oldest first, under the project key it is shown for. The last
    /// row is not a turn: it says what the chat is doing.
    fn rows(&self, portal: &Portal, session: &str, key: &str) -> Vec<(String, Value)> {
        let mut rows = turns(portal, session, key, &self.lines);
        if let Some((text, at)) = &self.live {
            let (text, parts) = if self.run.open() {
                cut(text, true)
            } else {
                (text.clone(), Vec::new())
            };
            if !text.trim().is_empty() || !parts.is_empty() {
                let mut live = row(format!("{key}/live"), FRANK, &text, None, *at, true);
                if !parts.is_empty() {
                    live.1["parts"] = json!(parts);
                }
                rows.push(live);
            }
        }
        for (n, text) in self.queued.iter().enumerate().filter(|(_, q)| typed(q)) {
            rows.push(row(format!("{key}/queued-{n}"), YOU, text, None, 0, true));
        }
        let broke = !self.busy && self.lines.last().is_some_and(|line| line.end == End::Broke);
        let id = format!("{key}/state");
        let state = json!({"id": id, "busy": self.busy, "broke": broke});
        rows.push((id, state));
        rows
    }
}

/// What a message from the daemon means for the chat's reader.
enum Heard {
    Nothing,
    Changed,
    /// A few more letters of the reply.
    Writing,
    /// The lines read so far no longer hold: read the chat again.
    Stale,
}

fn is_running(status: &frank_rpc::protocol::SessionStatus) -> bool {
    status.turn.is_some() || status.state != LiveState::Idle
}

fn row(
    id: String,
    who: &str,
    text: &str,
    question: Option<&str>,
    at: u64,
    live: bool,
) -> (String, Value) {
    let turn = Turn {
        id: id.clone(),
        who: who.to_owned(),
        text: text.to_owned(),
        at,
        live,
    };
    let mut row = json!(turn);
    if let Some(question) = question {
        row["question"] = json!(question);
    }
    (id, row)
}

/// The lines with text in them, in transcript order. A turn's id is who said it and when, so it is
/// the same however far back the page reads; lines taken in the same millisecond are numbered. A
/// time before the chat began (the first line) cannot be right, so it is left out as 0.
fn turns(portal: &Portal, session: &str, key: &str, lines: &[Line]) -> Vec<(String, Value)> {
    let began = lines.first().map(|line| line.at).unwrap_or_default();
    let mut rows: Vec<(String, Value)> = Vec::new();
    let mut last = (String::new(), 0);
    for line in lines.iter().filter(|line| !line.text.is_empty()) {
        let who = if line.end == End::Said { YOU } else { FRANK };
        let mut id = format!("{key}/{who}-{}", line.at);
        if last.0 == id {
            last.1 += 1;
            id = format!("{id}-{}", last.1);
        } else {
            last = (id.clone(), 0);
        }
        let (mut text, question, tries) = match &line.answer {
            Some(answer) => (answer.said.clone(), answer.question.clone(), Vec::new()),
            None if line.end == End::Said || line.round.is_some() => {
                (line.text.clone(), None, Vec::new())
            }
            None => {
                let (text, tries) = super::tries::reply_tries(portal, session, line.at, &line.text);
                (text, None, tries)
            }
        };
        let mut parts = Vec::new();
        if line.in_round {
            (text, parts) = cut(&text, false);
        }
        let at = if line.at > 0 && line.at >= began {
            line.at
        } else {
            0
        };
        let mut built = row(id, who, &text, question.as_deref(), at, false);
        if !tries.is_empty() {
            built.1["tries"] = json!(tries);
        }
        if !parts.is_empty() {
            built.1["parts"] = json!(parts);
        }
        if let Some(round) = &line.round {
            built.1["round"] = json!(round);
        }
        rows.push(built);
    }
    rows
}

/// The lines before `before`, reading back until `enough` says so or the chat's beginning. Gives
/// where they start.
fn older(
    portal: &Portal,
    session: &str,
    mut before: usize,
    enough: impl Fn(&[Line]) -> bool,
) -> Result<(Vec<Line>, usize), Refusal> {
    let (_, mut chat) = portal.daemon.attach(session, None)?;
    let mut lines: Vec<Line> = Vec::new();
    while before > 0 && !enough(&lines) {
        let command = json!({"type": "get_messages", "beforeIndex": before}).to_string();
        let page = chat.rpc(&command)?;
        let first = page["window"]["firstIndex"].as_u64().unwrap_or_default() as usize;
        let round = page["window"]["round"].as_bool().unwrap_or_default();
        let mut read = lines_of(&page["messages"], round);
        read.append(&mut lines);
        lines = read;
        // A page always holds at least one message, so the reading goes back.
        before = first.min(before - 1);
    }
    Ok((lines, before))
}

fn has_his_line(lines: &[Line]) -> bool {
    lines.iter().any(|line| line.end == End::Said)
}

// ---------- following a chat ----------

/// The portal, kept so that a reader's thread can hold it.
static PORTAL: OnceLock<Arc<Portal>> = OnceLock::new();

/// The chats being read, by session. A session is in here exactly while its thread runs.
static TALKS: Mutex<BTreeMap<String, Talk>> = Mutex::new(BTreeMap::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn start(portal: &Arc<Portal>) {
    const FOLLOW_FEED_SECS: u64 = 3;
    let _ = PORTAL.set(Arc::clone(portal));
    // A file that cannot be read is told to him when he sends something: see `asked`.
    let sessions: BTreeSet<String> = asked(portal)
        .map(|list| list.iter().flatten().map(|a| a.session.clone()).collect())
        .unwrap_or_default();
    for session in sessions {
        follow(&session, None);
    }
    // The feed reads every project chat and the main chat: keep them followed even with no chat page open.
    let portal = Arc::clone(portal);
    std::thread::spawn(move || {
        loop {
            if portal.feed.now().is_some() {
                follow_feed(&portal);
            }
            std::thread::sleep(Duration::from_secs(FOLLOW_FEED_SECS));
        }
    });
}

/// Every chat the feed needs read: the main chat and each project's own.
fn follow_feed(portal: &Portal) {
    let mut wanted = BTreeSet::new();
    if let Some(main) = shape::main_chat(portal) {
        wanted.insert(main);
    }
    for project in shape::projects(portal) {
        if let Some(chat) = project.chat {
            wanted.insert(chat);
        }
    }
    {
        let mut held = lock(&WANTED);
        *held = wanted.clone();
    }
    for session in wanted {
        follow(&session, None);
    }
}

/// Makes sure a thread reads this chat, and shows it under `key`.
fn follow(session: &str, key: Option<&str>) {
    let Some(portal) = PORTAL.get() else {
        return;
    };
    let mut talks = lock(&TALKS);
    let new = !talks.contains_key(session);
    let talk = talks.entry(session.to_owned()).or_default();
    talk.keys.extend(key.map(str::to_owned));
    if new {
        let (portal, session) = (Arc::clone(portal), session.to_owned());
        std::thread::spawn(move || read_along(&portal, &session));
    }
}

/// Takes the chat off the list when no open page shows it and no answer is owed.
fn let_go(portal: &Portal, session: &str) -> bool {
    let shown = portal.shown("chat");
    let feed = lock(&WANTED).contains(session);
    let mut talks = lock(&TALKS);
    let wanted = feed
        || !waiting(session).is_empty()
        || talks
            .get(session)
            .is_some_and(|talk| shown.iter().any(|key| talk.keys.contains(key)));
    if !wanted {
        talks.remove(session);
    }
    !wanted
}

/// A reader's thread: joins the chat, and joins it again whenever the connection or what it has
/// read is no longer good.
fn read_along(portal: &Portal, session: &str) {
    let mut retry = LOOK_AGAIN;
    while !let_go(portal, session) {
        // Taken before the snapshot, so the snapshot can say what became of each of them.
        let owed = waiting(session);
        let Ok((snapshot, mut chat)) = portal.daemon.attach(session, None) else {
            std::thread::sleep(retry);
            retry = (retry * 2).min(LOOK_AGAIN_MAX);
            continue;
        };
        retry = LOOK_AGAIN;
        if let Some(talk) = lock(&TALKS).get_mut(session) {
            talk.read(&snapshot);
        }
        read_back(portal, session, &owed);
        portal.changes.rows();
        settle(portal, session, &owed, true);

        let mut shown = Instant::now();
        let mut unshown = false;
        loop {
            let wait = if unshown { STEP } else { LOOK_AGAIN };
            let heard = match chat.next(wait) {
                Err(_) => break,
                Ok(None) => {
                    if unshown {
                        portal.changes.rows();
                        (unshown, shown) = (false, Instant::now());
                        continue;
                    }
                    if let_go(portal, session) {
                        return;
                    }
                    let owed = waiting(session);
                    settle(portal, session, &owed, false);
                    let idle = lock(&TALKS).get(session).is_some_and(|talk| !talk.busy);
                    if idle && !waiting(session).is_empty() {
                        // It rests and still owes an answer: only a fresh look can tell why.
                        break;
                    }
                    continue;
                }
                Ok(Some(message)) => match lock(&TALKS).get_mut(session) {
                    Some(talk) => talk.hear(message),
                    None => return,
                },
            };
            match heard {
                Heard::Nothing => {}
                Heard::Stale => break,
                Heard::Writing if shown.elapsed() < STEP => unshown = true,
                Heard::Writing => {
                    portal.changes.rows();
                    (unshown, shown) = (false, Instant::now());
                }
                Heard::Changed => {
                    portal.changes.rows();
                    (unshown, shown) = (false, Instant::now());
                    settle(portal, session, &waiting(session), false);
                }
            }
        }
    }
}

/// Reads back to the oldest line that is still owed an answer, when the snapshot starts after it.
fn read_back(portal: &Portal, session: &str, owed: &[Asked]) {
    let Some(oldest) = owed.iter().map(|asked| asked.at).min() else {
        return;
    };
    let reaches = |lines: &[Line]| lines.first().is_some_and(|line| line.at < oldest);
    let first = match lock(&TALKS).get(session) {
        Some(talk) if !reaches(&talk.lines) => talk.first,
        _ => return,
    };
    if let Ok((mut lines, first)) = older(portal, session, first, reaches)
        && let Some(talk) = lock(&TALKS).get_mut(session)
    {
        lines.append(&mut talk.lines);
        talk.lines = lines;
        talk.first = first;
    }
}

// ---------- lines that wait for an answer ----------

/// A line sent with `ask`, kept until its answer is brought back.
#[derive(Clone, Serialize, Deserialize)]
struct Asked {
    id: u64,
    session: String,
    text: String,
    at: u64,
    back: Thread,
    /// The daemon has not said yet whether it took the line. Not kept: after a restart the
    /// transcript tells.
    #[serde(skip)]
    sending: bool,
}

/// The file's contents, `None` until it was read. This program is its only writer, under this lock.
static ASKED: Mutex<Option<Vec<Asked>>> = Mutex::new(None);
static LAST_ID: AtomicU64 = AtomicU64::new(0);

/// The waiting lines, read from disk the first time. A file that cannot be read is an error and
/// stays as it is.
fn asked(portal: &Portal) -> Result<MutexGuard<'static, Option<Vec<Asked>>>, Refusal> {
    let mut list = lock(&ASKED);
    if list.is_none() {
        let read = match fs::read(portal.store.join(ASKED_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::from),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        };
        *list = Some(read.map_err(|error| {
            Refusal::Down(format!(
                "The list of messages waiting for an answer can’t be read: {error}."
            ))
        })?);
    }
    Ok(list)
}

/// The lines this chat owes an answer to, oldest first.
fn waiting(session: &str) -> Vec<Asked> {
    lock(&ASKED)
        .iter()
        .flatten()
        .filter(|asked| asked.session == session)
        .cloned()
        .collect()
}

/// Changes the list and writes it down; the change is taken back when it cannot be written.
fn change(portal: &Portal, edit: impl FnOnce(&mut Vec<Asked>)) -> Result<(), Refusal> {
    let mut list = asked(portal)?;
    let mut next = list.clone().unwrap_or_default();
    edit(&mut next);
    serde_json::to_vec(&next)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| {
            create_dir_all_private(&portal.store)?;
            durable_write_private(&portal.store.join(ASKED_FILE), &bytes)
        })
        .map_err(|error| {
            Refusal::Down(format!(
                "The list of messages waiting for an answer can’t be saved: {error}."
            ))
        })?;
    *list = Some(next);
    Ok(())
}

/// What became of a line.
enum Fate {
    Waits,
    Answered(String),
    /// The chat rests, and the line has no answer in it.
    Unanswered,
}

/// Whether `text` is all of `said`, or whole lines of it: lines sent while the chat compacts its
/// history arrive joined in one message.
fn holds(said: &str, text: &str) -> bool {
    format!("\n{}\n", said.trim()).contains(&format!("\n{text}\n"))
}

/// The first reply that finishes after the line answers it. `taken` holds what was already matched
/// where, so the same words sent twice get an answer each. Only a snapshot read after the line was sent
/// (`fresh`) can say there is no answer.
fn fate<'a>(
    talk: &Talk,
    asked: &'a Asked,
    taken: &mut BTreeSet<(usize, &'a str)>,
    fresh: bool,
) -> Fate {
    let said = talk.lines.iter().enumerate().position(|(at, line)| {
        line.end == End::Said
            && line.at >= asked.at
            && holds(&line.text, &asked.text)
            && !taken.contains(&(at, asked.text.as_str()))
    });
    if let Some(said) = said {
        taken.insert((said, asked.text.as_str()));
        let mut text = "";
        for line in &talk.lines[said + 1..] {
            if line.end != End::Said && line.round.is_none() && !line.text.is_empty() {
                text = &line.text;
            }
            if line.end == End::Finished && !text.is_empty() {
                return Fate::Answered(text.to_owned());
            }
        }
    }
    let queued = talk.queued.iter().any(|q| holds(q, &asked.text));
    if fresh && !talk.busy && !queued && !asked.sending {
        Fate::Unanswered
    } else {
        Fate::Waits
    }
}

/// Brings back every answer that is there. One that its thread cannot take now stays on the list
/// and is brought again.
fn settle(portal: &Portal, session: &str, owed: &[Asked], fresh: bool) {
    if owed.is_empty() {
        return;
    }
    let mut taken = BTreeSet::new();
    let fates: Vec<(&Asked, Fate)> = match lock(&TALKS).get(session) {
        Some(talk) => owed
            .iter()
            .map(|asked| (asked, fate(talk, asked, &mut taken, fresh)))
            .collect(),
        None => return,
    };
    for (asked, fate) in fates {
        let brought = match fate {
            Fate::Waits => continue,
            Fate::Answered(text) => thread::answered(portal, &asked.back, FRANK, &text),
            Fate::Unanswered => thread::failed(portal, &asked.back),
        };
        let done =
            brought.and_then(|()| change(portal, |list| list.retain(|kept| kept.id != asked.id)));
        if let Err(Refusal::Bad(why) | Refusal::Missing(why) | Refusal::Down(why)) = done {
            eprintln!("frank-panel: an answer of chat {session} was not brought back: {why}");
        }
    }
}

// ---------- sending ----------

/// Sends a line to the project's chat, or to the main chat when it has none, and brings the answer
/// back to `back` with `thread::answered`, or says with `thread::failed` that there is none. `Ok`
/// means the chat has the line.
pub fn ask(portal: &Portal, project: &str, text: &str, back: Thread) -> Result<(), Refusal> {
    let text = words(text)?;
    let chat = find_chat(portal, state(portal)?.as_ref(), project)?;
    let at = now_ms();
    // Ids go up within one run and past the ones of an earlier run.
    LAST_ID.fetch_max(at, Ordering::Relaxed);
    let id = LAST_ID.fetch_add(1, Ordering::Relaxed);
    let session = chat.row.id;
    let entry = Asked {
        id,
        session: session.clone(),
        text: text.to_owned(),
        at,
        back,
        sending: true,
    };
    change(portal, |list| list.push(entry))?;
    if let Err(refusal) = send(portal, &session, text) {
        change(portal, |list| list.retain(|kept| kept.id != id))?;
        return Err(refusal);
    }
    for asked in lock(&ASKED).iter_mut().flatten() {
        if asked.id == id {
            asked.sending = false;
        }
    }
    follow(&session, None);
    Ok(())
}

/// The same without an answer to bring back.
pub fn say(portal: &Portal, project: &str, text: &str) -> Result<(), Refusal> {
    let text = words(text)?;
    let chat = find_chat(portal, state(portal)?.as_ref(), project)?;
    send(portal, &chat.row.id, text)
}

fn words(text: &str) -> Result<&str, Refusal> {
    match text.trim() {
        "" => Err(Refusal::Bad("Write something first.".to_owned())),
        text => Ok(text),
    }
}

fn send(portal: &Portal, session: &str, text: &str) -> Result<(), Refusal> {
    let reply = portal.daemon.call(Op::Msg(Msg {
        to: session.to_owned(),
        text: text.to_owned(),
        urgent: false,
        lane: None,
        cwd: None,
    }))?;
    let ServerMsg::Receipts { receipts, .. } = reply else {
        return Err(Refusal::Down(
            "Frank did not say whether the chat got it.".to_owned(),
        ));
    };
    match receipts.into_iter().next() {
        Some(receipt) if receipt.delivered => Ok(()),
        receipt => Err(Refusal::Down(match receipt.and_then(|r| r.reason) {
            Some(reason) => format!("The chat did not take it: {reason}."),
            None => "The chat did not take it.".to_owned(),
        })),
    }
}

/// The `project` of an action. None is the main chat.
fn project_of<'a>(say: &'a Say) -> &'a str {
    say.body["project"].as_str().unwrap_or_default()
}

fn act_say(portal: &Portal, body: &Say) -> Result<Value, Refusal> {
    let text = body.body["text"].as_str().unwrap_or_default();
    say(portal, project_of(body), text)?;
    Ok(json!({}))
}

/// Starts the project's own chat on request, or uses the one it already has, and optionally
/// sends his first line to it.
fn act_start_chat(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    const FEED_WAIT_SECS: u64 = 5;
    const FEED_POLL_MS: u64 = 50;
    let project = project_of(say);
    if project.is_empty() || project == MAIN {
        return Err(Refusal::Bad("Say which project to start a chat for.".to_owned()));
    }
    let projects = shape::projects(portal);
    let Some(found) = projects.iter().find(|own| own.key == project) else {
        return Err(Refusal::Missing("There is no such project.".to_owned()));
    };
    let text = say.body["text"].as_str().unwrap_or_default();
    let live = state(portal)?;
    let session = match chats(portal, &live)
        .into_iter()
        .find(|chat| chat.key == project)
    {
        Some(chat) => chat.row.id,
        None => {
            let reply = portal.daemon.call(Op::StartChat(StartChatRequest {
                cwd: PathBuf::from(&found.folder),
            }))?;
            let ServerMsg::ChatStarted { session, .. } = reply else {
                return Err(Refusal::Down(
                    "Frank did not say whether the chat started.".to_owned(),
                ));
            };
            // The page reads the feed next: wait for the new chat to show in it.
            let since = Instant::now();
            while {
                let current = state(portal)?;
                !chats(portal, &current)
                    .iter()
                    .any(|chat| chat.key == project)
            } {
                if since.elapsed() >= Duration::from_secs(FEED_WAIT_SECS) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(FEED_POLL_MS));
            }
            session
        }
    };
    if !text.trim().is_empty() {
        send(portal, &session, text)?;
    }
    plan::send_held(portal, project);
    Ok(json!({"chat": session}))
}

fn act_stop_turn(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let chat = find_chat(portal, state(portal)?.as_ref(), project_of(say))?;
    portal.daemon.call(Op::Cancel(Cancel {
        session: Some(chat.row.id),
    }))?;
    Ok(json!({}))
}

/// Opens the chat in a terminal tab on the Mac with the program in `chat.newTabCommand`. While that
/// is empty the answer is the command to type.
fn act_open_tab(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let chat = find_chat(portal, state(portal)?.as_ref(), project_of(say))?;
    let session = chat.row.id;
    let Some((program, args)) = portal.settings.new_tab_command.split_first() else {
        return Ok(json!({"command": format!("frank --session {session}")}));
    };
    let folder = chat.row.project;
    let failed = |why: String| Refusal::Down(format!("The terminal tab did not open: {why}"));
    let mut child = Command::new(program)
        .args(
            args.iter()
                .map(|arg| arg.replace("{cwd}", &folder).replace("{session}", &session)),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| failed(error.to_string()))?;
    // The program may stay as long as its window does, so it is waited for on its own thread.
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let mut said = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut said);
        }
        let _ = tell.send((child.wait(), said));
    });
    match told.recv_timeout(TAB_FAILS_WITHIN) {
        Ok((Ok(status), said)) if !status.success() => Err(failed(match said.trim() {
            "" => format!("{program} stopped with {status}"),
            said => said.to_owned(),
        })),
        Ok((Err(error), _)) => Err(failed(error.to_string())),
        _ => Ok(json!({"opened": true})),
    }
}

// ---------- what the feed reads of a chat ----------

/// Whether the chat is working right now: from the daemon's live document, never asked of the daemon.
pub fn busy(portal: &Portal, session: &str) -> bool {
    portal
        .feed
        .now()
        .and_then(|state| session_row(&state, session).cloned())
        .is_some_and(|row| is_busy(&row))
}

/// The chat's first words after `since_ms`: its first finished assistant line with text after then.
pub fn said_after(session: &str, since_ms: u64) -> Option<String> {
    let talks = lock(&TALKS);
    let talk = talks.get(session)?;
    let line = talk.lines.iter().find(|line| {
        line.at > 0
            && line.at >= since_ms
            && line.end == End::Finished
            && line.answer.is_none()
            && !line.text.trim().is_empty()
    })?;
    let plain = line.plain();
    let words: Vec<&str> = plain
        .lines()
        .filter(|text| !super::tries::is_offer_line(text))
        .collect();
    let said = words.join("\n");
    (!said.trim().is_empty()).then(|| clip_words(&said, REPLY_CHARS))
}

/// Clip `text` to `width` characters on a word boundary, one line, with an ellipsis.
fn clip_words(text: &str, width: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= width {
        return clean;
    }
    let mut cut: String = clean.chars().take(width.saturating_sub(1)).collect();
    if let Some(at) = cut.rfind(' ') {
        cut.truncate(at);
    }
    format!("{}…", cut.trim_end())
}

// ---------- the page ----------

/// `GET /api/chat`: the list of chats. With `?project=` also that chat's last turns; with `&before=`
/// only the turns before that place.
fn open(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let state = state(portal)?;
    let list: Vec<Value> = chats(portal, &state)
        .iter()
        .map(|chat| {
            json!({
                "key": chat.key,
                "title": chat.title,
                "colour": chat.colour,
                "waiting": chat.waiting,
                "busy": is_busy(&chat.row),
            })
        })
        .collect();
    let Some(key) = ask.project else {
        return Ok(Reply::Json(json!({"chats": list})));
    };
    let chat = match find_chat(portal, &state, key) {
        Ok(chat) => chat,
        // The tab still opens and says why there is nothing to read.
        Err(Refusal::Missing(why)) => {
            return Ok(Reply::Json(json!({
                "key": key,
                "why": why,
                "offer": offer(&why),
                "turns": [],
                "first": 0,
                "chats": list,
            })));
        }
        Err(refusal) => return Err(refusal),
    };
    let session = chat.row.id.as_str();
    let only = |rows: Vec<(String, Value)>| -> Vec<Value> {
        rows.into_iter().map(|(_, row)| row).collect()
    };

    if let Some(before) = ask.query.get("before") {
        let before = before.parse().map_err(|_| {
            Refusal::Bad("The page asked for a place that is not there.".to_owned())
        })?;
        let (lines, first) = older(portal, session, before, has_his_line)?;
        return Ok(Reply::Json(
            json!({"turns": only(turns(portal, session, key, &lines)), "first": first}),
        ));
    }

    let mut talk = Talk::default();
    let (snapshot, _) = portal.daemon.attach(session, None)?;
    talk.read(&snapshot);
    if !has_his_line(&talk.lines) {
        // The newest part can be all tool work; go back to what he last said.
        let (mut lines, first) = older(portal, session, talk.first, has_his_line)?;
        lines.append(&mut talk.lines);
        (talk.lines, talk.first) = (lines, first);
    }
    let mut turns = only(talk.rows(portal, session, key));
    let doing = turns.pop();
    Ok(Reply::Json(json!({
        "key": key,
        "title": chat.title,
        "own": chat.key == key,
        "turns": turns,
        "first": talk.first,
        "state": doing,
        "chats": list,
    })))
}

/// The turns of the chats the open pages show, each under `<project key>/<turn>`.
fn rows(portal: &Portal, state: &PanelState) -> Vec<(String, Value)> {
    let mut rows = Vec::new();
    for key in portal.shown("chat") {
        let Ok(chat) = find_chat(portal, state, &key) else {
            continue;
        };
        follow(&chat.row.id, Some(&key));
        // Nothing until the chat was read once, so the page never sees it empty.
        if let Some(talk) = lock(&TALKS).get(&chat.row.id)
            && !talk.lines.is_empty()
        {
            rows.extend(talk.rows(portal, &chat.row.id, &key));
        }
    }
    rows
}

/// The short answer beside the tab's name: what the chat is doing, or how long ago it last did.
fn line(portal: &Portal, project: &Project) -> String {
    let Some(state) = portal.feed.now() else {
        return String::new();
    };
    let session = project.chat.as_deref();
    match session.and_then(|session| session_row(&state, session)) {
        None => String::new(),
        Some(row) if row.asking => "asking".to_owned(),
        Some(row) if is_busy(row) => "working".to_owned(),
        Some(row) => match now_ms().saturating_sub(row.last_event_ms) / 60_000 {
            0 => "now".to_owned(),
            minutes @ 1..60 => format!("{minutes}m"),
            minutes @ 60..1440 => format!("{}h", minutes / 60),
            minutes => format!("{}d", minutes / 1440),
        },
    }
}

fn find(portal: &Portal, words: &str) -> Vec<Hit> {
    let Some(state) = portal.feed.now() else {
        return Vec::new();
    };
    let words = words.to_lowercase();
    chats(portal, &state)
        .into_iter()
        .filter(|chat| {
            format!("{} chat", chat.title)
                .to_lowercase()
                .contains(&words)
        })
        .map(|chat| Hit {
            kind: "chat",
            title: chat.title,
            sub: "read and type".to_owned(),
            link: format!("#chat/{}", chat.key),
        })
        .collect()
}
