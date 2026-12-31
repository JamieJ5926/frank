//! The decision inbox under the daemon (an earlier issue, layer 1): the file the service persists to, its
//! attach at start, the fold of an `ask` into an item, the delivery of an answer back to the
//! session, the expiry tick, and the wire op `Op::Inbox` applies. The item rules are in
//! `frank_types::inbox`; the list and its claims are in `frank_lanes::inbox`.

pub mod mail;
pub(crate) mod replies;

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use frank_lanes::inbox::{InboxPolicy, InboxService, InboxStore, Reminder, Saved, shared};
use frank_settings::Settings;
use frank_settings::inbox::InboxSettings;
use frank_runtime::runtime::Chat;
use frank_tools_lanes::tools::ask::{AskRequest, answer_message};
use frank_tools_lanes::tools::task::land::Landing;
use frank_config::text::AskText;
use frank_rpc::commands::inbox::InboxCall;
use frank_rpc::daemon::DaemonPaths;
use frank_settings::msg::MsgSettings;
use frank_types::inbox::{
    Attachment, AttachmentKind, InboxItem, InboxKind, InboxOption, InboxState, NewItem, Source,
};
use frank_panel_wire::{InboxView, LaneInfo, PanelState, ReplyLine};
use frank_types::{Answer, AskOption, Question, now_ms};
use serde::{Deserialize, Serialize};

use crate::Daemon;
use crate::lanes::LaneRuntime;
use crate::registry::{Registry, SessionEntry};
use crate::inbox_panel::{
    BLOCKED_KEY, REFUSED_KEY, Sources, lane_label, opener, panel_line, unit_lane, unstored_units,
};
use crate::steer;

/// The layout version of `inbox.json` this daemon writes. Versions 1 to this one are read; a file of
/// a later version is refused, never overwritten. Version 2 holds a keyless item as `"key": null`.
/// `reminders` is an optional key of version 2; a daemon predating it drops it on its next write.
const VERSION: u32 = 2;

/// The file beside `inbox.json` that holds when each unit report was dismissed, as `{"unit:LANE": unix ms}`. The
/// report itself is built from the roster and stored nowhere.
const DISMISSED_UNITS_FILE: &str = "inbox-dismissed-units.json";

/// How often [`settle`] reads whether the expiry task has finished.
const SETTLE_POLL_MS: u64 = 50;
const SETTLE_POLL: Duration = Duration::from_millis(SETTLE_POLL_MS);

/// What an attached inbox reads: the ask text an answer message is built with, the decision time
/// `defer` takes when it names none, the global settings file a setting answer writes, and the gate step file a
/// unit's gate result is read from.
struct Glue {
    ask_text: AskText,
    default_decide_by_secs: u64,
    global_file: PathBuf,
    gate_steps: PathBuf,
    remind_notify_command: String,
    notify_timeout_secs: u64,
    dismissed_units: DismissedUnits,
}

/// When each unit report was dismissed, by the item's id, as its file holds it.
struct DismissedUnits {
    path: PathBuf,
    /// Held across a write, so two dismissals do not lose one another.
    writing: Mutex<()>,
    /// Held only to copy or replace the map: the panel writer reads it for every document.
    held: Mutex<Arc<BTreeMap<String, u64>>>,
}

impl DismissedUnits {
    fn load(path: PathBuf) -> Result<Self, String> {
        let held = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("parse {}: {error}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        Ok(Self {
            path,
            writing: Mutex::new(()),
            held: Mutex::new(Arc::new(held)),
        })
    }

    fn read(&self) -> Arc<BTreeMap<String, u64>> {
        Arc::clone(&self.held.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Records that the unit report `id` was dismissed at `now`, and drops the records of lanes that left the
    /// roster, so the file never outgrows it.
    fn add(&self, id: &str, lanes: &[LaneInfo], now: u64) -> Result<(), String> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let mut units = BTreeMap::clone(&self.read());
        units.insert(id.to_owned(), now);
        units.retain(|unit, _| {
            let lane = unit_lane(unit, None);
            lanes.iter().any(|listed| lane == Some(listed.id.as_str()))
        });
        let bytes = serde_json::to_vec(&units)
            .map_err(|error| format!("serialize the dismissed unit reports: {error}"))?;
        frank_fs::durable_write::durable_write(&self.path, &bytes)
            .map_err(|error| format!("write {}: {error:#}", self.path.display()))?;
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(units);
        Ok(())
    }
}

/// The `frank remind` timers that are armed and not yet fired and reported.
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// Held from the claim of a folded ask's answer to its settle, so two answers of one call decide completeness one
/// at a time: the second sees the first as answered, and the completing answer is the one that delivers.
static ASK_ANSWERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The inbox after the daemon's attach: the glue, or why the inbox is off.
static STATE: OnceLock<Result<Glue, String>> = OnceLock::new();

fn glue() -> Result<&'static Glue, String> {
    match STATE.get() {
        Some(Ok(glue)) => Ok(glue),
        Some(Err(why)) => Err(format!("inbox is off: {why}")),
        None => Err("inbox is off: it is not attached".to_owned()),
    }
}

fn attached() -> bool {
    matches!(STATE.get(), Some(Ok(_)))
}

/// A `BLOCKED` item posted not urgent, because a parent is there to read the report.
struct Quiet {
    /// The child lane.
    child: String,
    item: String,
    /// The parent as the close note names it.
    reader: String,
    /// Whether a normal end of a parent turn may close the item once the child's result is
    /// claimed. A claim in a turn that did not end normally, or before a restart, clears it.
    closable: bool,
}

thread_local! {
    /// The daemon's sessions, set by each `tick`; all that follows runs on the same `LocalSet` thread.
    static REGISTRY: RefCell<Weak<Registry>> = const { RefCell::new(Weak::new()) };
    /// The quiet items by parent: a lane id, or the session id of a chat.
    static QUIET: RefCell<BTreeMap<String, Vec<Quiet>>> = const { RefCell::new(BTreeMap::new()) };
    /// Set once the items a previous daemon left have been judged.
    static STARTED: Cell<bool> = const { Cell::new(false) };
}

/// The inbox's file: `{"version", "next", "items", "reminders"}`; `reminders` is absent when none is
/// pending.
pub struct FileStore {
    path: PathBuf,
}

#[derive(Deserialize)]
struct File {
    version: u32,
    next: u64,
    items: Vec<InboxItem>,
    #[serde(default)]
    reminders: Vec<Reminder>,
}

#[derive(Serialize)]
struct Written<'a> {
    version: u32,
    next: u64,
    items: &'a [&'a InboxItem],
    #[serde(skip_serializing_if = "<[Reminder]>::is_empty")]
    reminders: &'a [Reminder],
}

impl InboxStore for FileStore {
    fn load(&self) -> Result<Saved, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Saved {
                    next: 0,
                    items: Vec::new(),
                    reminders: Vec::new(),
                });
            }
            Err(error) => return Err(format!("read {}: {error}", self.path.display())),
        };
        let file: File = serde_json::from_slice(&bytes)
            .map_err(|error| format!("parse {}: {error}", self.path.display()))?;
        if !(1..=VERSION).contains(&file.version) {
            return Err(format!(
                "{} is version {}, this daemon reads versions 1 to {VERSION}",
                self.path.display(),
                file.version
            ));
        }
        Ok(Saved {
            next: file.next,
            items: file.items,
            reminders: file.reminders,
        })
    }

    fn save(
        &self,
        next: u64,
        items: &[&InboxItem],
        reminders: &[Reminder],
    ) -> Result<(), String> {
        let file = Written {
            version: VERSION,
            next,
            items,
            reminders,
        };
        let bytes =
            serde_json::to_vec(&file).map_err(|error| format!("serialize the inbox: {error}"))?;
        frank_fs::durable_write::durable_write(&self.path, &bytes)
            .map_err(|error| format!("write {}: {error:#}", self.path.display()))
    }
}

/// Attaches the inbox to its file under the daemon directory, with the settings the service reads
/// and the ask text answers are built with. A file that cannot be read, or is not this layout,
/// fails the attach: the inbox stays off and the file is left as it is. Each pending reminder in the
/// file is armed again, so this runs on the daemon's `LocalSet`.
pub async fn attach(
    paths: &DaemonPaths,
    settings: &InboxSettings,
    ask_text: AskText,
    notify_timeout_secs: u64,
) -> Result<(), String> {
    let paths = paths.clone();
    let settings = settings.clone();
    match tokio::task::spawn_blocking(move || {
        attach_sync(&paths, &settings, ask_text, notify_timeout_secs)
    })
    .await
    {
        Ok(result) => result?,
        Err(join) => return Err(format!("inbox attach task did not finish: {join}")),
    }
    for reminder in shared().reminders() {
        arm(reminder);
    }
    Ok(())
}

fn attach_sync(
    paths: &DaemonPaths,
    settings: &InboxSettings,
    ask_text: AskText,
    notify_timeout_secs: u64,
) -> Result<(), String> {
    let policy = InboxPolicy {
        default_decide_by_secs: settings.default_decide_by_secs,
        keep_answered_days: settings.keep_answered_days,
    };
    let store = FileStore {
        path: paths.inbox(),
    };
    let agent_dir = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)
        .and_then(|app| frank_config::app::process_agent_dir(&app))
        .map_err(|error| format!("find the settings file: {error:#}"));
    let state = agent_dir.and_then(|agent_dir| {
        let dismissed_units = DismissedUnits::load(paths.dir().join(DISMISSED_UNITS_FILE))?;
        shared().attach(Box::new(store), policy).map(|()| Glue {
            ask_text,
            default_decide_by_secs: settings.default_decide_by_secs,
            global_file: agent_dir.join(frank_settings::FILE),
            gate_steps: frank_settings::gate::steps_file(&agent_dir),
            remind_notify_command: settings.remind_notify_command.clone(),
            notify_timeout_secs,
            dismissed_units,
        })
    });
    let result = state.as_ref().map(|_| ()).map_err(Clone::clone);
    if STATE.set(state).is_err() {
        return Err("the inbox is already attached".to_owned());
    }
    result
}

/// The key of the item folded from question `index` of the ask `call_id` of `session`. A call with one
/// question that is not multi-select keeps the plain key, with no index; each question of any other call
/// is keyed by its index in the call.
fn ask_key(session: &str, call_id: &str, index: Option<usize>) -> String {
    match index {
        None => format!("ask:{session}:{call_id}"),
        Some(index) => format!("ask:{session}:{call_id}#{index}"),
    }
}

/// An item folded from an `ask`: its session, its tool call id, and the index of its question in the
/// call, `None` for the plain key of a call with one question.
struct FoldedAsk {
    session: String,
    call: String,
    index: Option<usize>,
}

/// The ask an item folded from, read from its source and its key.
fn folded(item: &InboxItem) -> Option<FoldedAsk> {
    let Source::Session(session) = &item.from else {
        return None;
    };
    if item.kind != InboxKind::Question {
        return None;
    }
    let rest = item
        .key
        .as_deref()?
        .strip_prefix(format!("ask:{session}:").as_str())?;
    let (call, index) = match rest.rsplit_once('#') {
        Some((call, index)) => match index.parse::<usize>() {
            Ok(index) => (call, Some(index)),
            Err(_) => (rest, None),
        },
        None => (rest, None),
    };
    Some(FoldedAsk {
        session: session.clone(),
        call: call.to_owned(),
        index,
    })
}

/// The items folded from the ask `call_id` of `session`, in question order.
fn call_items(session: &str, call_id: &str) -> Vec<InboxItem> {
    let mut items: Vec<(usize, InboxItem)> = shared()
        .list(true)
        .into_iter()
        .filter_map(|item| {
            let ask = folded(&item)?;
            (ask.session == session && ask.call == call_id).then(|| (ask.index.unwrap_or(0), item))
        })
        .collect();
    items.sort_by_key(|(index, _)| *index);
    items.into_iter().map(|(_, item)| item).collect()
}

/// Folds the `ask` a session raised into the inbox, before its picker opens: one item per question, each
/// answered in the inbox with its own options, its `detail` as `body`, its picture as its first
/// attachment with its caption and its read file as the next attachment; a call with several questions keeps
/// each one's detail, picture and file on its own item. A call with one question that is not multi-select keeps the default option; any other
/// question takes no default, so its expiry cancels the whole call. Nothing folds while the inbox is off.
pub async fn fold_ask(entry: &SessionEntry, req: &AskRequest, now: u64) {
    if !attached() {
        return;
    }
    let session = entry.id();
    let plain = matches!(req.questions.as_slice(), [question] if !question.multi);
    let news: Vec<NewItem> = req
        .questions
        .iter()
        .enumerate()
        .map(|(index, question)| NewItem {
            key: Some(ask_key(session, &req.id, (!plain).then_some(index))),
            kind: InboxKind::Question,
            from: Source::Session(session.to_owned()),
            project: String::new(),
            title: question.question.clone(),
            // Each question folds into its own item, so its detail and picture stay its own.
            body: question.detail.as_deref().unwrap_or_default().trim().to_owned(),
            options: question
                .options
                .iter()
                .map(|option| InboxOption {
                    label: option.label.clone(),
                    note: option.description.clone(),
                })
                .collect(),
            default_option: if plain { default_label(question) } else { None },
            question_id: Some(question.id.clone()),
            multi: question.multi,
            urgent: false,
            decide_by_secs: None,
            attachments: question
                .picture
                .iter()
                .map(|picture| Attachment {
                    path: picture.path.clone(),
                    kind: AttachmentKind::Image,
                    caption: picture.caption.clone().filter(|caption| !caption.trim().is_empty()),
                })
                .chain(question.read.iter().map(|read| Attachment {
                    path: read.path.clone(),
                    kind: AttachmentKind::File,
                    caption: read.caption.clone().filter(|caption| !caption.trim().is_empty()),
                }))
                .collect(),
        })
        .collect();
    let call_id = req.id.clone();
    match tokio::task::spawn_blocking(move || {
        for new in news {
            if let Err(error) = shared().post(new, now) {
                eprintln!("frank-daemon: inbox: ask {call_id} is not in the inbox: {error}");
            }
        }
    })
    .await
    {
        Ok(()) => {}
        Err(error) => eprintln!(
            "frank-daemon: inbox: ask {} is not in the inbox: inbox task did not finish: {error}",
            req.id
        ),
    }
}

/// Posts the inbox item a lane's settle owes the user: one when the lane's report opens `BLOCKED`, one
/// when its landing was refused. Keyed by the lane and the stop, so an open item is not added twice.
/// The `BLOCKED` item of a `task` child with a live parent is not urgent: [`parent_turn_ended`] closes
/// it and [`parent_ended`] raises it. A `BLOCKED` that only a person can clear is urgent either way. Nothing
/// posts while the inbox is off.
pub async fn post_settle(lane: &str, report: Option<&str>, landing: Option<&Landing>) {
    if !attached() {
        return;
    }
    let mut stops = Vec::new(); // a queued stale retry is pending, not refused: no item for it
    if report.and_then(opener) == Some("BLOCKED") {
        let urgent = report.is_some_and(frank_panel_wire::person_blocked)
            || parent_of(lane, false).is_none();
        stops.push(NewItem {
            key: Some(format!("{BLOCKED_KEY}{lane}")),
            title: format!("Lane {lane} stopped BLOCKED"),
            body: report.unwrap_or_default().to_owned(),
            urgent,
            ..lane_item(lane)
        });
    }
    if let Some(Landing::Refused { reason, may_have_landed, .. }) = landing.filter(|l| !matches!(l, Landing::Refused { reason, .. } if reason.starts_with("landing: retrying as BATCH"))) {
        let title = if *may_have_landed {
            format!("Landing of lane {lane} is unconfirmed: the commit may have landed")
        } else {
            format!("Landing of lane {lane} was refused")
        };
        stops.push(NewItem {
            key: Some(format!("{REFUSED_KEY}{lane}")),
            title,
            body: reason.clone(),
            ..lane_item(lane)
        });
    }
    for new in stops {
        let quiet = !new.urgent;
        match tokio::task::spawn_blocking(move || shared().post(new, now_ms())).await {
            // The parent may have ended during the write, so it is asked again.
            Ok(Ok(posted)) if quiet && !posted.item.urgent => keep_quiet(lane, posted.item.id, true),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                eprintln!("frank-daemon: inbox: lane {lane} stop is not in the inbox: {error}");
            }
            Err(error) => {
                eprintln!(
                    "frank-daemon: inbox: lane {lane} stop is not in the inbox: inbox task did not finish: {error}"
                );
            }
        }
    }
}

/// The live parent that takes the result of `lane` into a turn, as the key of its quiet items and
/// the name its close note carries. `None` for any lane but a `task` child, and when the daemon
/// cannot tell. `starting` also counts a chat the daemon has yet to reload for its children.
fn parent_of(lane: &str, starting: bool) -> Option<(String, String)> {
    let registry = REGISTRY.with(|registry| registry.borrow().upgrade())?;
    let lanes = registry.lanes();
    let (parent, session) = {
        let orch = lanes.orch();
        let row = orch.lane(lane)?;
        if row.revived_from.is_some() && !row.is_task_revive() {
            return None;
        }
        (row.parent.clone(), row.session.clone()?)
    };
    match parent {
        Some(parent) => lanes.takes_child_results(&parent).then(|| (parent.clone(), parent)),
        None => {
            let entry = registry.session(&session)?;
            // A `!` run takes the chat out of a running entry, which is still open.
            let live = entry.loaded() || entry.running() || (starting && entry.descriptor().children_owed);
            live.then(|| (session, lanes.settings().get::<MsgSettings>().root_name.clone()))
        }
    }
}

/// Records the quiet `item` of `lane` under its parent, or raises it when no parent is there.
fn keep_quiet(lane: &str, item: String, closable: bool) {
    let Some((parent, reader)) = parent_of(lane, !closable) else {
        settle_quiet(vec![Quiet { child: lane.to_owned(), item, reader: String::new(), closable }], false);
        return;
    };
    QUIET.with_borrow_mut(|quiet| {
        let items = quiet.entry(parent).or_default();
        if items.iter().all(|known| known.item != item) {
            items.push(Quiet { child: lane.to_owned(), item, reader, closable });
        }
    });
}

/// A turn of `parent` ended. After a `normal` end its messages are saved, so the items of the
/// children whose result it took are closed. A child takes part once its result is claimed: it no
/// longer runs and the chat owes no completion.
pub(crate) fn parent_turn_ended(parent: &str, chat: &Chat, normal: bool) {
    let read = QUIET.with_borrow_mut(|quiet| {
        let Some(items) = quiet.get_mut(parent) else {
            return Vec::new();
        };
        let running = chat.running_work();
        for item in items.iter_mut() {
            if running.contains(&item.child) {
                item.closable = true;
            } else if !normal {
                item.closable = false;
            }
        }
        if !normal || chat.pending_completions() > 0 {
            return Vec::new();
        }
        let (read, left): (Vec<_>, Vec<_>) = std::mem::take(items)
            .into_iter()
            .partition(|item| item.closable && !running.contains(&item.child));
        *items = left;
        if items.is_empty() {
            quiet.remove(parent);
        }
        read
    });
    settle_quiet(read, true);
}

/// A wake turn of `parent` was dropped before it ran, and the results it had claimed went with it:
/// only a child that still runs may have its item closed later.
pub(crate) fn wake_lost(parent: &str, chat: Option<&Chat>) {
    QUIET.with_borrow_mut(|quiet| {
        let Some(items) = quiet.get_mut(parent) else {
            return;
        };
        let running = chat.map(Chat::running_work).unwrap_or_default();
        for item in items {
            item.closable = running.contains(&item.child);
        }
    });
}

/// `parent` will take no more results, so what is still quiet is made urgent.
pub(crate) fn parent_ended(parent: &str) {
    let left = QUIET.with_borrow_mut(|quiet| quiet.remove(parent));
    settle_quiet(left.unwrap_or_default(), false);
}

/// Closes each of `items` as read, or with `close` false raises it, on a blocking thread. An item a
/// person has answered is refused by the service and left as it is.
fn settle_quiet(items: Vec<Quiet>, close: bool) {
    if items.is_empty() {
        return;
    }
    tokio::task::spawn_blocking(move || {
        for Quiet { item, reader, child, .. } in items {
            let done = if close {
                shared().claim(&item).and_then(|claim| {
                    shared().answer(&claim, &format!("read by its parent {reader}"), now_ms()).map(drop)
                })
            } else {
                shared().raise(&item)
            };
            if let Err(why) = done {
                eprintln!("frank-daemon: inbox: item {item} of lane {child} not settled: {why}");
            }
        }
    });
}

/// The one pass a daemon start makes over the open quiet items: one whose parent comes back stays
/// quiet until that parent ends, the others are made urgent.
fn judge_left_items() {
    let left: Vec<(String, String)> = shared().read_all(|items| {
        items
            .filter(|item| item.is_open() && !item.urgent)
            .filter_map(|item| Some((item.key.as_deref()?.strip_prefix(BLOCKED_KEY)?.to_owned(), item.id.clone())))
            .collect()
    });
    for (lane, item) in left {
        keep_quiet(&lane, item, false);
    }
}

/// The fields every lane stop shares: a report from the lane, urgent, with no option to pick.
fn lane_item(lane: &str) -> NewItem {
    NewItem {
        key: None,
        kind: InboxKind::Report,
        from: Source::Lane(lane.to_owned()),
        project: String::new(),
        title: String::new(),
        body: String::new(),
        options: Vec::new(),
        default_option: None,
        question_id: None,
        multi: false,
        urgent: true,
        decide_by_secs: None,
        attachments: Vec::new(),
    }
}

/// The label of the option a question suggests: its recommended one, else its first.
fn default_label(question: &Question) -> Option<String> {
    question
        .recommended_index()
        .or(Some(0))
        .and_then(|index| question.options.get(index))
        .map(|option| option.label.clone())
}

/// Settles the inbox item of an ask a client answered at its picker. Empty answers, which a headless
/// client sends, settle nothing.
pub async fn settle_ask(session: &str, call_id: &str, answers: &[Answer], now: u64) {
    if answers.is_empty() || !attached() {
        return;
    }
    let owned_session = session.to_owned();
    let owned_call_id = call_id.to_owned();
    let owned_answers = answers.to_vec();
    let settled = tokio::task::spawn_blocking(move || -> Result<(), String> {
        // The chat answered the whole call: each of its open questions takes its own answer, in question order.
        let service = shared();
        let mut failed = Vec::new();
        for (index, item) in call_items(&owned_session, &owned_call_id).iter().enumerate() {
            if !item.is_open() {
                continue;
            }
            let text = owned_answers
                .get(index)
                .map(|answer| answer_text(std::slice::from_ref(answer)))
                .unwrap_or_default();
            if let Err(error) = service
                .claim(&item.id)
                .and_then(|claim| service.answer_with(&claim, &text, Some("user"), None, now))
            {
                failed.push(format!("{}: {error}", item.id));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    })
    .await;
    match settled {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("frank-daemon: inbox: ask {call_id} is not settled: {error}"),
        Err(error) => eprintln!(
            "frank-daemon: inbox: ask {call_id} is not settled: inbox task did not finish: {error}"
        ),
    }
}

/// The text an answer is recorded as: each answer's picked labels and custom text, one answer a line.
fn answer_text(answers: &[Answer]) -> String {
    answers
        .iter()
        .map(|answer| {
            answer
                .selected
                .iter()
                .chain(answer.custom.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The answer a typed text is: the option it names, else free text.
fn answer_for(item: &InboxItem, text: &str) -> Answer {
    if item.options.iter().any(|option| option.label == text) {
        Answer {
            selected: vec![text.to_owned()],
            custom: None,
        }
    } else {
        Answer {
            selected: Vec::new(),
            custom: Some(text.to_owned()),
        }
    }
}

/// The answer a stored answer text of a folded question is. A multi-select's text is its picked labels, then its Other
/// text, joined with `, ` (see [`answer_text`]). The leading pieces that are labels are the picks; the rest, which may
/// itself contain `, `, is the Other text. Text with no leading label is answered as [`answer_for`] takes it.
fn recorded_answer(item: &InboxItem, stored: &str) -> Answer {
    if item.multi {
        let pieces: Vec<&str> = stored.split(", ").collect();
        let picks = pieces
            .iter()
            .take_while(|piece| item.options.iter().any(|option| option.label == **piece))
            .count();
        if picks > 0 {
            let other = pieces[picks..].join(", ");
            return Answer {
                selected: pieces[..picks].iter().map(|piece| (*piece).to_owned()).collect(),
                custom: (!other.is_empty()).then_some(other),
            };
        }
    }
    answer_for(item, stored)
}

/// The question an answer to a folded ask is built against: the item's title, options and multi flag, under the
/// question's own id. An item without one, from before ids were kept, is answered under the call's id.
fn question_of(item: &InboxItem, call_id: &str) -> Question {
    Question {
        id: item.question_id.clone().unwrap_or_else(|| call_id.to_owned()),
        question: item.title.clone(),
        options: item
            .options
            .iter()
            .map(|option| AskOption {
                label: option.label.clone(),
                description: option.note.clone(),
            })
            .collect(),
        multi: item.multi,
        recommended: None,
        detail: None,
        picture: None,
        read: None,
    }
}

/// Delivers the answers to a folded ask, one per question in order. A picker still waiting on the ask takes
/// them and closes; with none waiting, they go to the session as the ask's answer message, a steer or a new turn.
async fn deliver_ask_answer(
    registry: &Rc<Registry>,
    entry: &Rc<SessionEntry>,
    call_id: &str,
    questions: &[Question],
    answers: Vec<Answer>,
) -> Result<(), String> {
    if let Some(ask) = entry.ask_for_question(call_id) {
        return if entry.answer_ask(ask, answers) {
            Ok(())
        } else {
            Err(format!("ask {ask} is no longer waiting"))
        };
    }
    let text = answer_message(&glue()?.ask_text, call_id, questions, &answers);
    steer::deliver(registry, entry, &text, false).await
}

/// Cancels the call of `ask`, whose question expired: its open questions close as dismissed, and a picker
/// waiting on the call takes one cancelled answer per question, as an expired ask always has. A call is
/// never delivered in part.
async fn cancel_call(registry: &Rc<Registry>, ask: &FoldedAsk, now: u64) {
    let items = call_items(&ask.session, &ask.call);
    let open: Vec<String> = items
        .iter()
        .filter(|item| item.is_open())
        .map(|item| item.id.clone())
        .collect();
    let dismissed = tokio::task::spawn_blocking(move || {
        for id in open {
            if let Err(why) = shared().dismiss(&id, now) {
                eprintln!("frank-daemon: inbox: question {id} of a cancelled ask not dismissed: {why}");
            }
        }
    })
    .await;
    if let Err(error) = dismissed {
        eprintln!("frank-daemon: inbox: questions of a cancelled ask not dismissed: {error}");
    }
    let Some(entry) = registry.session(&ask.session) else {
        eprintln!(
            "frank-daemon: inbox: cancel of ask {} not delivered: session {} is not loaded",
            ask.call, ask.session
        );
        return;
    };
    let Some(count) = entry.question_count(&ask.call) else {
        eprintln!(
            "frank-daemon: inbox: cancel of ask {} not delivered: the ask is no longer waiting",
            ask.call
        );
        return;
    };
    let questions: Vec<Question> = items
        .iter()
        .map(|item| question_of(item, &ask.call))
        .collect();
    let answers = (0..count)
        .map(|_| Answer {
            selected: Vec::new(),
            custom: None,
        })
        .collect();
    if let Err(error) = deliver_ask_answer(registry, &entry, &ask.call, &questions, answers).await {
        eprintln!("frank-daemon: inbox: cancel of ask {} not delivered: {error}", ask.call);
    }
}

/// Runs one inbox call from the wire and answers with the items it touched. Refused while the inbox is
/// off.
pub async fn apply(daemon: &Daemon, call: InboxCall) -> Result<Vec<InboxItem>, String> {
    let glue = glue()?;
    let now = now_ms();
    match call {
        InboxCall::List { all } => {
            with_units(daemon, move |lanes, sources| {
                let mut items = shared().list(true);
                let units = unstored_units(&items, lanes, sources, now);
                items.extend(units);
                items.retain(|item| all || item.is_open());
                items
            })
            .await
        }
        InboxCall::Show { item } => show(daemon, &item, now).await.map(|item| vec![item]),
        InboxCall::Add { new } => {
            match tokio::task::spawn_blocking(move || shared().post(new, now)).await {
                Ok(Ok(posted)) => Ok(vec![posted.item]),
                Ok(Err(error)) => Err(error),
                Err(error) => Err(format!("inbox task did not finish: {error}")),
            }
        }
        InboxCall::Remind { secs, text } => {
            let due_ms = now.saturating_add(secs.saturating_mul(1000));
            match tokio::task::spawn_blocking(move || shared().add_reminder(due_ms, text)).await {
                Ok(Ok(reminder)) => {
                    arm(reminder);
                    Ok(Vec::new())
                }
                Ok(Err(error)) => Err(error),
                Err(error) => Err(format!("inbox task did not finish: {error}")),
            }
        }
        InboxCall::Answer {
            item,
            answer,
            selected,
            by,
        } => answer_item(daemon, &item, &answer, &selected, by.as_deref(), now)
            .await
            .map(|item| vec![item]),
        InboxCall::Reopen { item } => {
            match tokio::task::spawn_blocking(move || shared().reopen(&item, now)).await {
                Ok(result) => result.map(|item| vec![item]),
                Err(error) => Err(format!("inbox task did not finish: {error}")),
            }
        }
        InboxCall::Defer { item, secs } => {
            let secs = secs.unwrap_or(glue.default_decide_by_secs);
            match tokio::task::spawn_blocking(move || shared().defer(&item, secs)).await {
                Ok(result) => result.map(|item| vec![item]),
                Err(error) => Err(format!("inbox task did not finish: {error}")),
            }
        }
        InboxCall::Dismiss { item } => {
            let stored = shared().get(&item);
            if stored.is_none() && unit_lane(&item, None).is_some() {
                return dismiss_unit(daemon, item, now).await.map(|item| vec![item]);
            }
            match tokio::task::spawn_blocking(move || shared().dismiss(&item, now)).await {
                Ok(result) => result.map(|item| vec![item]),
                Err(error) => Err(format!("inbox task did not finish: {error}")),
            }
        }
    }
}

/// Dismisses the unit report `id`, an item the list builds from the roster: only the dismissal is stored.
async fn dismiss_unit(daemon: &Daemon, id: String, now: u64) -> Result<InboxItem, String> {
    let glue = glue()?;
    with_units(daemon, move |lanes, sources| -> Result<InboxItem, String> {
        let mut item = unstored_units(&shared().list(true), lanes, sources, now)
            .into_iter()
            .find(|item| item.id == id)
            .ok_or_else(|| format!("no inbox item {id}"))?;
        item.dismiss(now)?;
        glue.dismissed_units.add(&id, lanes, now)?;
        Ok(item)
    })
    .await?
}

/// Runs `read` on the blocking pool with the roster's lanes, each with its whole report, and the records their units
/// are joined from: joining reads the lanes' transcripts and the gate step file.
async fn with_units<T: Send + 'static>(
    daemon: &Daemon,
    read: impl FnOnce(&[LaneInfo], &Sources<'_>) -> T + Send + 'static,
) -> Result<T, String> {
    let glue = glue()?;
    let rows = daemon
        .lanes()
        .rows(&crate::lanes::agent_tree::sessions(daemon.registry()))
        .await;
    let settings = daemon.lanes().settings().clone();
    let landings = daemon
        .feed
        .borrow()
        .as_ref()
        .and_then(|document| document.fleet.as_ref())
        .map(|fleet| fleet.landings.clone())
        .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let lanes = crate::feed::lane_infos(&rows, usize::MAX, 0, false, &[]);
        let sources = Sources {
            settings: &settings,
            gate_steps: &glue.gate_steps,
            landings: &landings,
            dismissed: &glue.dismissed_units.read(),
            decide_by_secs: glue.default_decide_by_secs,
        };
        read(&lanes, &sources)
    })
    .await
    .map_err(|error| format!("inbox task did not finish: {error}"))
}

/// The item `id` whole. An item that reports a lane carries its unit's whole story as its body, as the panel draws
/// it, and may be one the panel builds from the roster, which the store does not hold.
async fn show(daemon: &Daemon, id: &str, now: u64) -> Result<InboxItem, String> {
    let stored = shared().get(id);
    let Some(lane) = unit_lane(id, stored.as_ref()).map(str::to_owned) else {
        return stored.ok_or_else(|| format!("no inbox item {id}"));
    };
    let whole = with_units(daemon, move |lanes, sources| {
        let items = shared().list(true);
        let stopped = crate::inbox_panel::refused_landing(&lane, &items);
        crate::inbox_panel::whole_unit(&lane, stored, stopped, lanes, sources, now)
    })
    .await?;
    whole.ok_or_else(|| format!("no inbox item {id}"))
}

/// Joins each unit's review, verifier verdict, gate result, landing and failure into one item of the document's
/// inbox, and drops the report mail those items tell. `lanes` still names the transcripts, and the document's
/// `fleet` section is already built. Nothing is joined while the inbox is off.
pub(crate) fn join_units(document: &mut PanelState, lanes: &[LaneInfo], settings: &Settings, excerpt_chars: usize) {
    let Ok(glue) = glue() else {
        return;
    };
    let sources = Sources {
        settings,
        gate_steps: &glue.gate_steps,
        landings: document.fleet.as_ref().map(|fleet| fleet.landings.as_slice()).unwrap_or_default(),
        dismissed: &glue.dismissed_units.read(),
        decide_by_secs: glue.default_decide_by_secs,
    };
    let (inbox, mail) = crate::inbox_panel::join_units(
        document.inbox.take(),
        document.mail.take(),
        lanes,
        &sources,
        excerpt_chars,
        now_ms(),
    );
    document.inbox = inbox;
    document.mail = mail;
}

/// Starts the timer of a stored reminder. One already past its due time fires at once.
fn arm(reminder: Reminder) {
    let glue = match glue() {
        Ok(glue) => glue,
        Err(why) => {
            eprintln!("frank-daemon: remind: reminder {} not armed: {why}", reminder.id);
            return;
        }
    };
    PENDING.fetch_add(1, Ordering::SeqCst);
    crate::slow_step::spawn_named("inbox_remind_timer", async move {
        let wait = Duration::from_millis(reminder.due_ms.saturating_sub(now_ms()));
        tokio::time::sleep(wait).await;
        remind_fired(
            &glue.remind_notify_command,
            glue.notify_timeout_secs,
            reminder.id,
            &reminder.text,
        )
        .await;
        PENDING.fetch_sub(1, Ordering::SeqCst);
    });
}

/// A `frank remind` timer ended: in one store write the pending reminder is removed and becomes a
/// report item, then the notify command runs with its text. A reminder no longer pending does
/// nothing. A failed write is logged and the notification still runs; the reminder stays stored.
async fn remind_fired(command: &str, timeout_secs: u64, id: u64, text: &str) {
    let new = NewItem {
        key: None,
        kind: InboxKind::Report,
        from: Source::Root,
        project: String::new(),
        title: text.to_owned(),
        body: String::new(),
        options: Vec::new(),
        default_option: None,
        question_id: None,
        multi: false,
        urgent: false,
        decide_by_secs: None,
        attachments: Vec::new(),
    };
    match tokio::task::spawn_blocking(move || shared().fire_reminder(id, new, now_ms())).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return,
        Ok(Err(why)) => eprintln!("frank-daemon: remind: reminder not posted: {why}"),
        Err(error) => eprintln!(
            "frank-daemon: remind: reminder not posted: inbox task did not finish: {error}"
        ),
    }
    if let Some(handle) = crate::notify::start_command(command, timeout_secs, text) {
        let _ = handle.await;
    }
}

/// Whether a `frank remind` timer is pending. A pending reminder keeps the daemon from its idle exit.
pub fn holds_daemon() -> bool {
    PENDING.load(Ordering::SeqCst) > 0
}

/// Answers the open item `id`. A question of a folded ask settles alone; the answer that completes its
/// call is delivered to the session, with every answer of the call, before it settles. A setting is
/// written before the item is committed, so a refused write or delivery leaves the item open. `selected` names the
/// labels ticked on a multi-select question; with it, `text` is only the custom text beside them.
async fn answer_item(
    daemon: &Daemon,
    id: &str,
    text: &str,
    selected: &[String],
    by: Option<&str>,
    now: u64,
) -> Result<InboxItem, String> {
    let service = shared();
    let item = service
        .get(id)
        .ok_or_else(|| format!("no inbox item {id}"))?;
    let ask = folded(&item);
    // A folded ask's answer is settled under this hold, so the completeness check below sees every answer that
    // settled before it, and no other answer of the call can settle between the check and this one.
    let _asking = match ask {
        Some(_) => Some(ASK_ANSWERS.lock().await),
        None => None,
    };
    let owned_id = id.to_owned();
    let claim = match tokio::task::spawn_blocking(move || service.claim(&owned_id)).await {
        Ok(claim) => claim?,
        Err(error) => return Err(format!("inbox task did not finish: {error}")),
    };
    // The labels ticked on a multi-select are the answer, so `check_answer` judges only a typed answer.
    let picks = item.multi && !selected.is_empty();
    if !picks {
        item.check_answer(text)?;
    }
    let own = if picks {
        Answer {
            selected: selected.to_vec(),
            custom: (!text.is_empty()).then(|| text.to_owned()),
        }
    } else {
        answer_for(&item, text)
    };
    // A folded question is recorded as its answer reads, so a multi pick keeps its labels.
    let stored = if ask.is_some() {
        answer_text(std::slice::from_ref(&own))
    } else {
        text.to_owned()
    };
    // The call's answers, once this answer completes it: delivered to the chat after the answer is recorded.
    let mut delivery = None;
    if let Some(ask) = ask {
        // Every question of the call must have an answer: this one's, and each other one's stored answer.
        let items = call_items(&ask.session, &ask.call);
        let answers: Option<Vec<Answer>> = items
            .iter()
            .map(|sibling| match &sibling.state {
                _ if sibling.id == item.id => Some(own.clone()),
                InboxState::Answered { answer, .. } => Some(recorded_answer(sibling, answer)),
                _ => None,
            })
            .collect();
        if let Some(answers) = answers {
            let questions: Vec<Question> = items
                .iter()
                .map(|sibling| question_of(sibling, &ask.call))
                .collect();
            delivery = Some((ask.session, ask.call, questions, answers));
        }
    }
    // A loaded chat takes its answer before the item settles, as its waiting ask needs. A chat that is not
    // loaded cannot take it: the answer is still recorded, below, so the question leaves NEEDS YOU.
    // A session whose project folder is gone after a restart cannot be adopted either; it takes the
    // same recorded-not-delivered path.
    let mut undelivered: Option<(String, Option<String>)> = None;
    let delivery_call = delivery
        .as_ref()
        .map(|(session, call, _, _)| (session.clone(), call.clone()));
    if let Some((session, call, questions, answers)) = delivery {
        match daemon.registry().session(&session) {
            Some(entry) => {
                let loaded = entry.loaded();
                if let Err(why) = deliver_ask_answer(daemon.registry(), &entry, &call, &questions, answers).await {
                    if !loaded
                        && !entry.loaded()
                        && (why.contains("cwd does not exist") || why.contains("cwd is not a directory"))
                    {
                        undelivered = Some((session, Some(why)));
                    } else {
                        return Err(why);
                    }
                }
            }
            None => undelivered = Some((session, None)),
        }
    }
    // A lane's answer is sent before the item settles. For its BLOCKED stop report, a lane that
    // definitively cannot take one (settled or archived) cannot ever take this answer either:
    // release the claim, dismiss the item so it leaves NEEDS YOU, and still report the send
    // failure to the panel. The report stays readable in its unit and Done history. A transient
    // failure (pause, starting, queue full, wake failure) or an unknown row leaves the item open,
    // and a landing-refusal notice or generic lane report keeps its informational meaning.
    if let Source::Lane(lane) = &item.from
        && let Err(why) = daemon
            .registry()
            .lanes()
            .send(lane, &answer_notice(&item.id, text))
    {
        if daemon.registry().lanes().answer_reachable_now(lane) == Some(false)
            && is_blocked_stop(&item, lane)
        {
            drop(claim);
            let dismiss_id = item.id.clone();
            let dismissed = tokio::task::spawn_blocking(move || {
                shared().dismiss(&dismiss_id, now)
            })
            .await;
            match dismissed {
                Ok(Ok(_)) => {}
                Ok(Err(dismiss_why)) => {
                    return Err(format!(
                        "{why}; dismissing item {} failed: {dismiss_why}",
                        item.id
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "{why}; dismiss task for item {} did not finish: {error}",
                        item.id
                    ));
                }
            }
        }
        return Err(why);
    }
    if item.kind == InboxKind::Setting {
        write_setting(&glue()?.global_file, &item, text)?;
    }
    let owned_text = stored;
    let closed_by = by.unwrap_or("user").to_owned();
    let undelivered_note = undelivered.as_ref().map(|(session, why)| {
        why.clone()
            .unwrap_or_else(|| format!("session {session} is not loaded"))
    });
    let answered = match tokio::task::spawn_blocking(move || {
        let answered = service.answer_with(
            &claim,
            &owned_text,
            Some(&closed_by),
            undelivered_note.as_deref(),
            now,
        );
        (claim, answered)
    })
    .await
    {
        Ok((claim, answered)) => {
            drop(claim);
            answered?
        }
        Err(error) => return Err(format!("inbox task did not finish: {error}")),
    };
    if let Some((session, why)) = undelivered {
        let reason = why
            .clone()
            .unwrap_or_else(|| format!("session {session} is not loaded"));
        if let Some((call_session, call_id)) = &delivery_call {
            for sibling in call_items(call_session, call_id) {
                if sibling.id != item.id && matches!(sibling.state, InboxState::Answered { .. }) {
                    if let Err(error) = service.mark_undelivered(&sibling.id, &reason) {
                        eprintln!(
                            "frank-daemon: inbox: sibling {} of call {call_id} not marked undelivered: {error}",
                            sibling.id
                        );
                    }
                }
            }
        }
        return Err(match why {
            Some(why) => format!("session {session} is not loaded: the answer is recorded, not delivered ({why})"),
            None => format!("session {session} is not loaded: the answer is recorded, not delivered"),
        });
    }
    if let Some((call_session, call_id)) = delivery_call {
        for sibling in call_items(&call_session, &call_id) {
            if sibling.id != item.id && sibling.undelivered.is_some() {
                if let Err(error) = service.clear_undelivered(&sibling.id) {
                    eprintln!(
                        "frank-daemon: inbox: sibling {} of call {call_id} not marked delivered: {error}",
                        sibling.id
                    );
                }
            }
        }
    }
    if item.kind != InboxKind::Question && !matches!(item.from, Source::Lane(_)) {
        notify_poster(daemon.registry(), &answered).await;
    }
    Ok(answered)
}

/// Writes the answer to a setting item as the value of the settings key the item names, in the global
/// settings layer. The key must be a settings key and the answer must parse as its type.
fn write_setting(global_file: &Path, item: &InboxItem, text: &str) -> Result<(), String> {
    let id = item
        .key
        .as_deref()
        .ok_or_else(|| format!("inbox item {} names no settings key", item.id))?;
    let who = format!("inbox answer {}", item.id);
    frank_settings::write_value_as(global_file, id, text, &who).map_err(|error| format!("{error:#}"))
}

/// The text an answer to inbox item `id` reaches its poster as.
fn answer_notice(id: &str, answer: &str) -> String {
    format!("Answer to your inbox item {id}: {answer}")
}

/// Whether `text` is a daemon-generated notice rather than the operator's own words, so a root
/// chat's open-question note does not attach to it.
pub(crate) fn daemon_notice(text: &str) -> bool {
    text.starts_with("Answer to your inbox item ")
        || text.starts_with("Inbox item ")
        || text.starts_with("Answer to question ")
        || text.starts_with("<system-notice>")
}

/// The open questions a typed message of `entry` is read against, one hidden line for the model:
/// each id and title, `this chat` for its own, `another chat` for one of the same project, or
/// `an ended chat` when its session is no longer loaded. Questions of other projects are left
/// out. Empty when no question is open. The model closes one with the existing
/// `frank inbox answer` command and the user's exact words; the daemon never edits his message.
pub(crate) fn open_questions_note(registry: &Registry, entry: &SessionEntry) -> Option<String> {
    let session = entry.id();
    let cwd = entry.descriptor().cwd.clone();
    let open: Vec<String> = shared().read_all(|items| {
        items
            .filter(|item| item.is_open() && item.kind == InboxKind::Question)
            .filter_map(|item| {
                let Source::Session(owner) = &item.from else {
                    return None;
                };
                let whose = if owner == session {
                    "this chat"
                } else {
                    // A question whose owning session is unknown cannot be placed in this
                    // project, so it is left out rather than offered to every chat.
                    let owner_entry = registry.session(owner)?;
                    if owner_entry.descriptor().cwd != cwd {
                        return None;
                    }
                    if owner_entry.loaded() {
                        "another chat"
                    } else {
                        "an ended chat"
                    }
                };
                let title: String = item.title.chars().take(80).collect();
                Some(format!("{} \"{title}\" ({whose})", item.id))
            })
            .take(MAX_NOTED_QUESTIONS)
            .collect()
    });
    if open.is_empty() {
        return None;
    }
    Some(format!(
        "[Open questions waiting for the user: {}. If his message above answers one of them, close it with bash: `frank inbox answer <id> --by \"chat {session}\" \"<his words, copied exactly>\"`. If he says a question no longer matters, close it the same way with his words. A question back to you, or a message on another topic, closes nothing. Never close a question he did not answer.]",
        open.join("; ")
    ))
}

/// The most open questions one typed message is shown.
const MAX_NOTED_QUESTIONS: usize = 8;

/// Tells the poster of an item that settled with an answer, or that passed its decision time with
/// none. Best effort: a failed send is logged and not retried. A root poster is told nothing.
async fn notify_poster(registry: &Rc<Registry>, item: &InboxItem) {
    let text = match &item.state {
        InboxState::Answered { answer, .. }
        | InboxState::Defaulted {
            answer: Some(answer),
            ..
        } => answer_notice(&item.id, answer),
        _ => format!(
            "Inbox item {} passed its decision time with no answer.",
            item.id
        ),
    };
    let sent = match &item.from {
        Source::Root => return,
        Source::Session(session) => match registry.session(session) {
            Some(entry) => steer::deliver(registry, &entry, &text, false).await,
            None => Err(format!("session {session} is not loaded")),
        },
        Source::Lane(lane) => registry.lanes().send(lane, &text),
    };
    if let Err(error) = sent {
        eprintln!(
            "frank-daemon: inbox: answer to {} not sent to its poster: {error}",
            item.id
        );
    }
}

/// Whether `item` is `lane`'s `BLOCKED` stop report: the open lane ask a dead lane can never take
/// an answer to. Landing-refusal notices and generic lane reports are informational and stay as
/// posted.
fn is_blocked_stop(item: &InboxItem, lane: &str) -> bool {
    item.kind == InboxKind::Report
        && matches!(&item.from, Source::Lane(from) if from == lane)
        && item.key.as_deref().and_then(|key| key.strip_prefix(BLOCKED_KEY)) == Some(lane)
}

/// The ids of open lane BLOCKED stop reports whose poster lane definitively cannot take a message
/// now. Items from a session or root, from a live, starting, paused or reviving lane, and
/// informational stop notices (a refused landing or a generic lane report) are left alone.
fn dead_lane_item_ids(lanes: &LaneRuntime) -> Vec<String> {
    shared().read_all(|items| {
        items
            .filter(|item| item.is_open())
            .filter_map(|item| match &item.from {
                Source::Lane(lane)
                    if lanes.answer_reachable_now(lane) == Some(false)
                        && is_blocked_stop(item, lane) =>
                {
                    Some(item.id.clone())
                }
                _ => None,
            })
            .collect()
    })
}

/// Dismisses `ids` through the inbox's own store on a blocking thread, logging failures.
async fn dismiss_ids(ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let dismissed = tokio::task::spawn_blocking(move || {
        let now = now_ms();
        for id in ids {
            if let Err(why) = shared().dismiss(&id, now) {
                eprintln!("frank-daemon: inbox: dismissing dead-lane item {id} failed: {why}");
            }
        }
    })
    .await;
    if let Err(error) = dismissed {
        eprintln!(
            "frank-daemon: inbox: dismissing dead-lane items task did not finish: {error}"
        );
    }
}

/// Dismisses open items whose lane posters are gone at daemon start, before any panel feed is read.
pub async fn reconcile_dead_lanes(daemon: &Daemon) {
    if !attached() || daemon.is_draining() || daemon.registry().is_stopping() {
        return;
    }
    let ids = dead_lane_item_ids(daemon.registry().lanes());
    dismiss_ids(ids).await;
}

/// Dismisses open items of one lane once its live entry is gone and it cannot take a message.
pub async fn reconcile_lane(lanes: &LaneRuntime, lane: &str) {
    if !attached() {
        return;
    }
    if lanes.answer_reachable_now(lane) != Some(false) {
        return;
    }
    let ids: Vec<String> = shared().read_all(|items| {
        items
            .filter(|item| item.is_open())
            .filter_map(|item| match &item.from {
                Source::Lane(from) if from == lane && is_blocked_stop(item, from) => {
                    Some(item.id.clone())
                }
                _ => None,
            })
            .collect()
    });
    dismiss_ids(ids).await;
}

/// Settles the open items past their decision time. Each folded ask among them is answered to its
/// session with its default; a question of a call with several, or a multi-select, takes no default, so
/// its expiry cancels the call ([`cancel_call`]). Each other item is told to its poster. Runs on the daemon's idle tick, which does not
/// wait for it: the work runs as its own task, which ends once its deliveries have, and a tick
/// starts none while the last one is unfinished. A stopping or draining daemon starts none either:
/// it is about to refuse the delivery, so the items stay open for the next daemon. A failed expiry
/// is retried on a later tick. A failed delivery is logged and not retried.
pub fn tick(daemon: &Daemon) {
    REGISTRY.with(|registry| *registry.borrow_mut() = Rc::downgrade(daemon.registry()));
    if !attached() || daemon.is_draining() || daemon.registry().is_stopping() {
        return;
    }
    if !STARTED.replace(true) {
        judge_left_items();
    }
    let dead_lane_ids = dead_lane_item_ids(daemon.registry().lanes());
    if !dead_lane_ids.is_empty() {
        crate::slow_step::spawn_named("inbox_dismiss_dead_lanes", async move {
            dismiss_ids(dead_lane_ids).await;
        });
    }
    let mut slot = daemon.inbox_expiry.borrow_mut();
    if slot.as_ref().is_some_and(|task| !task.is_finished()) {
        return;
    }
    let registry = Rc::clone(daemon.registry());
    *slot = Some(crate::slow_step::spawn_named("inbox_expiry", async move {
        let now = now_ms();
        let defaulted = match tokio::task::spawn_blocking(move || shared().expire(now)).await {
            Ok(Ok(defaulted)) => defaulted,
            Ok(Err(why)) => {
                eprintln!("frank-daemon: inbox expiry not saved: {why}");
                return;
            }
            Err(error) => {
                eprintln!(
                    "frank-daemon: inbox expiry not saved: inbox task did not finish: {error}"
                );
                return;
            }
        };
        let mut deliveries = Vec::new();
        let mut cancelled = BTreeSet::new();
        for item in defaulted {
            let Some(ask) = folded(&item) else {
                // A lane stop is informational and its lane may have ended: nothing is told at its deadline.
                if matches!(item.from, Source::Lane(_)) && item.kind == InboxKind::Report {
                    continue;
                }
                let registry = Rc::clone(&registry);
                deliveries.push(crate::slow_step::spawn_named("inbox_notify_poster", async move {
                    notify_poster(&registry, &item).await
                }));
                continue;
            };
            let registry = Rc::clone(&registry);
            if ask.index.is_some() {
                if cancelled.insert((ask.session.clone(), ask.call.clone())) {
                    deliveries.push(crate::slow_step::spawn_named("inbox_cancel_call", async move {
                        cancel_call(&registry, &ask, now).await
                    }));
                }
                continue;
            }
            let InboxState::Defaulted { answer, .. } = &item.state else {
                continue;
            };
            let Some(entry) = registry.session(&ask.session) else {
                eprintln!(
                    "frank-daemon: inbox: default of ask {} not sent: session {} is not loaded",
                    ask.call, ask.session
                );
                continue;
            };
            let answers = vec![Answer {
                selected: answer.iter().cloned().collect(),
                custom: None,
            }];
            let questions = vec![question_of(&item, &ask.call)];
            deliveries.push(crate::slow_step::spawn_named("inbox_deliver_default", async move {
                if let Err(error) =
                    deliver_ask_answer(&registry, &entry, &ask.call, &questions, answers).await
                {
                    eprintln!(
                        "frank-daemon: inbox: default of ask {} not delivered: {error}",
                        ask.call
                    );
                }
            }));
        }
        for delivery in deliveries {
            // A panic in a delivery is already in the log, written by the panic hook.
            let _ = delivery.await;
        }
    }));
}

/// Waits, for at most `cap`, until no expiry and none of its deliveries is running. An orderly exit
/// calls this before the registry stops, because a stopped registry refuses the delivery. On return
/// within `cap` no await lies between the last check and the caller's next step, so no tick has
/// started another expiry.
pub(crate) async fn settle(daemon: &Daemon, cap: Duration) {
    let until = tokio::time::Instant::now() + cap;
    while daemon.inbox_expiry.borrow().as_ref().is_some_and(|task| !task.is_finished()) {
        if tokio::time::Instant::now() >= until {
            eprintln!(
                "frank-daemon: inbox: the exit does not wait for the inbox expiry any longer after {cap:?}; its delivery may be lost"
            );
            return;
        }
        tokio::time::sleep(SETTLE_POLL).await;
    }
}

/// The inbox strip the panel shows: every open item, the count of those marked urgent, and the items
/// urgent first, then soonest decision time. `settled` holds the answered, defaulted and dismissed
/// items the store keeps, newest answer first. `replies` are the root chat's replies the Replies
/// folder lists, newest first. `None` when no list has an entry, so the panel omits the strip.
pub fn panel_view(
    service: &InboxService,
    lanes: &[LaneInfo],
    excerpt_chars: usize,
    replies: Vec<ReplyLine>,
) -> Option<InboxView> {
    service.read_all(|all| {
        let (mut open, mut settled): (Vec<&InboxItem>, Vec<&InboxItem>) =
            all.partition(|item| item.is_open());
        if open.is_empty() && settled.is_empty() && replies.is_empty() {
            return None;
        }
        let urgent = open.iter().filter(|item| item.urgent).count();
        open.sort_by_key(|item| (!item.urgent, item.decide_by));
        settled.sort_by_key(|item| Reverse(answered_at(item)));
        Some(InboxView {
            open: open.len(),
            urgent,
            items: open
                .iter()
                .map(|item| panel_line(item, lanes, excerpt_chars))
                .collect(),
            settled: settled
                .iter()
                .map(|item| panel_line(item, lanes, excerpt_chars))
                .collect(),
            replies,
            told_mail: Vec::new(),
        })
    })
}

/// When a settled item was answered, defaulted or dismissed. An open item has no such time; the panel
/// sorts only settled items by it.
fn answered_at(item: &InboxItem) -> u64 {
    match item.state {
        InboxState::Open => 0,
        InboxState::Answered { answered_at, .. }
        | InboxState::Defaulted { answered_at, .. }
        | InboxState::Dismissed { answered_at } => answered_at,
    }
}
