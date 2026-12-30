//! Taking in a chat another machine's daemon gave out (`Target::Carry`, `/attach`).
//!
//! The lines go into this daemon's own session file of the same id, and the file is then opened as any
//! other. A line this machine holds is never dropped or changed: the lines it lacks are added after its
//! own, and a copy with messages the carried lines do not have refuses the open. A session opens on the
//! last line of its file, so when the chat was on another turn, one entry under that turn is added last.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail, ensure};
use frank_fs::durable_write::durable_write_private;
use frank_fs::session_id::assert_valid_session_id;
use frank_rpc::commands::open::OpenRequest;
use frank_rpc::commands::stdio::session_lines::ChatState;
use frank_rpc::protocol::Target;
use frank_runtime::runtime::Chat;
use frank_session::session::store::transcript_written;
use frank_session::session::store_caps::{
    hold_transcript, plain_path, read_transcript, rehydrate, resolve_transcript,
};
use frank_session::session::transcript_offload::refuse_moved;
use frank_types::{now_iso8601, now_ms};
use serde_json::{Value, json};

use super::adopt::{id_file, probe_chat, sessions_dir, usual_model};
use super::{OpenFailed, Registry, SessionEntry};

/// The `customType` of the entry that puts a carried session back on the turn the chat was on.
const CARRIED_TYPE: &str = "carried";

/// A session a client or a command uses here, so nothing can be added to its file.
struct InUse {
    /// The entry its chat is on, `None` while a command holds the chat.
    leaf: Option<String>,
}

impl Registry {
    /// Saves the carried `lines` as this daemon's session and opens it, on `request.model` when this
    /// machine can run it and on its usual model when not. A relay stays selected even while offline.
    pub(super) async fn open_carried(
        &self,
        request: &OpenRequest,
        lines: &[String],
        state: &ChatState,
    ) -> Result<Rc<SessionEntry>> {
        // Before the save, so a machine with no model to run the chat on is left as it was.
        let model = match request.model.as_deref() {
            Some(model) if self.lanes.is_relayed_model(model).await => Some(model.to_owned()),
            Some(model) => match self.lanes.credential_check(&[model.to_owned()]).await {
                Ok(()) => Some(model.to_owned()),
                Err(reason) => {
                    eprintln!("frank-daemon: a carried chat does not run on {model}: {reason}");
                    Some(usual_model(request).await?)
                }
            },
            None => None,
        };
        // Also before the save: a mode this machine cannot turn on refuses the move.
        if state.plan || state.vibe {
            let mut probe = probe_chat(request, model.as_deref()).await?;
            let set = set_modes(&mut probe, state).await;
            probe.release().await;
            set?;
        }
        let file = self
            .save_carried(request, lines, state.leaf.clone())
            .await?;
        // A held session reopens on its descriptor's model.
        if let Some(entry) = self.held_at_file(&file)
            && !entry.loaded()
            && !entry.chat_out()
            && let Some(model) = &model
        {
            let mut descriptor = entry.descriptor().clone();
            descriptor.model.clone_from(model);
            entry.reset_descriptor(descriptor);
        }
        let name = file
            .to_str()
            .with_context(|| format!("session path {} is not UTF-8", file.display()))?;
        let open = OpenRequest {
            target: Target::Path { path: file.clone() },
            model,
            ..request.clone()
        };
        match self.open_from_file(&open, Some(name)).await {
            Ok(entry) => Ok(entry),
            Err(OpenFailed::Unsupported(message)) => bail!(message),
            Err(OpenFailed::Refused(error)) => Err(error),
        }
    }

    /// Writes the carried `lines` into the session file of their id, and answers its path.
    async fn save_carried(
        &self,
        request: &OpenRequest,
        lines: &[String],
        leaf: Option<String>,
    ) -> Result<PathBuf> {
        let (id, new_name) = header_of(lines)?;
        let held = self.session(&id);
        let held_file = held
            .as_ref()
            .and_then(|entry| entry.descriptor().session_file.clone());
        let file = match held_file {
            Some(file) => file,
            None => {
                let dir = sessions_dir(
                    &request.cwd,
                    request.trust,
                    request.session_dir.as_deref(),
                )?;
                id_file(&dir, &id).unwrap_or_else(|| dir.join(new_name))
            }
        };
        let file = plain_path(&file);
        // Held to the end: an open of this session waits until the file is whole.
        let _reserved = self.reserve_file(&file).await;
        self.refuse_lane_file(Some(&id), Some(&file))?;
        // A chat in memory would not see lines added under it, so it leaves memory first. One that is in
        // use stays, and the session is then only joined, when the carried lines hold nothing new.
        let in_use = match &held {
            Some(entry) => {
                entry.yield_idle_compaction_for_open().await;
                let idle = entry.attached() == 0
                    && !entry.chat().is_some_and(|chat| chat.wake_owed());
                let used = entry.chat_out() || (entry.loaded() && !(idle && entry.unload()));
                used.then(|| InUse {
                    leaf: entry.chat().and_then(|chat| chat.leaf_id()),
                })
            }
            None => None,
        };
        transcript_written().await;
        let lines = lines.to_vec();
        tokio::task::spawn_blocking(move || {
            save(&file, &id, &lines, leaf.as_deref(), in_use.as_ref())?;
            Ok(file)
        })
        .await
        .context("the session save thread failed")?
    }
}

/// Puts the carried chat, opened in `entry`, in the modes it had. A chat that others use here keeps its
/// own, so one in other modes refuses the open.
pub(super) async fn resume_modes(entry: &SessionEntry, state: &ChatState) -> Result<()> {
    if entry.chat().is_some_and(|chat| in_modes(&chat, state)) {
        return Ok(());
    }
    let idle = entry.attached() == 0 && !entry.running() && !entry.queued();
    let Some(mut chat) = idle.then(|| entry.take_chat()).flatten() else {
        bail!(
            "session {} is in use on this machine in another plan, vibe or fast mode; close it there first",
            entry.id()
        );
    };
    let set = set_modes(&mut chat, state).await;
    chat.put_back();
    set
}

fn in_modes(chat: &Chat, state: &ChatState) -> bool {
    (chat.plan_on(), chat.vibe_on(), chat.fast_on()) == (state.plan, state.vibe, state.fast)
}

/// Sets the modes of `state`. Plan and vibe mode exclude each other, so the one to leave goes first.
async fn set_modes(chat: &mut Chat, state: &ChatState) -> Result<()> {
    chat.set_fast(state.fast)
        .context("fast mode cannot be set on this machine")?;
    if !state.vibe {
        chat.set_vibe(false).await?;
    }
    chat.set_plan(state.plan)
        .await
        .context("plan mode cannot be set on this machine")?;
    chat.set_vibe(state.vibe)
        .await
        .context("vibe mode cannot be set on this machine")
}

/// The id in the carried header, and the file name a new session file of it gets.
fn header_of(lines: &[String]) -> Result<(String, String)> {
    let header = lines
        .first()
        .and_then(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|header| header["type"] == "session")
        .context("the carried lines do not start with a session header")?;
    let id = header["id"]
        .as_str()
        .context("the carried session header has no id")?;
    assert_valid_session_id(id)?;
    // Named as `frank-session` names it: the timestamp with `:` and `.` as `-`, then the id.
    let stamp = header["timestamp"]
        .as_str()
        .unwrap_or_default()
        .replace([':', '.'], "-");
    ensure!(
        stamp.starts_with(|first: char| first.is_ascii_digit())
            && stamp.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "the carried session header has no usable timestamp"
    );
    Ok((id.to_owned(), format!("{stamp}_{id}.jsonl")))
}

/// Adds to the session file `file` the `lines` it lacks, or writes it whole when there is none, so that
/// the session opens on the turn of the entry `leaf`, or on its last line with `None`.
fn save(
    file: &Path,
    id: &str,
    lines: &[String],
    leaf: Option<&str>,
    in_use: Option<&InUse>,
) -> Result<()> {
    // Taken before the file is read, so no other process writes or compresses it until it is whole.
    let _hold = hold_transcript(file)?;
    let on_disk = resolve_transcript(file);
    let (mut whole, mut added) = match &on_disk {
        Some(on_disk) => {
            let held = String::from_utf8(read_transcript(on_disk)?)
                .with_context(|| format!("session file {} is not UTF-8", on_disk.display()))?;
            let Some(missing) = missing_lines(&held, lines) else {
                bail!(
                    "session {id} is already on this machine with other messages, in {}, so nothing was written",
                    on_disk.display()
                );
            };
            (held, text_of(&missing))
        }
        None => {
            refuse_moved(file)?;
            (String::new(), text_of(lines))
        }
    };
    if let Some(leaf) = leaf {
        let entries: Vec<(String, Value)> = whole
            .lines()
            .chain(added.lines())
            .filter_map(entry_of)
            .collect();
        let tree: HashMap<&str, &Value> = entries
            .iter()
            .map(|(id, entry)| (id.as_str(), entry))
            .collect();
        ensure!(
            tree.contains_key(leaf),
            "the carried lines do not hold the entry {leaf} the chat is on"
        );
        let opens_at = match in_use {
            Some(chat) => chat.leaf.as_deref(),
            None => entries.last().map(|(id, _)| id.as_str()),
        };
        if !on_turn(&tree, opens_at, leaf) {
            added.push_str(&carried_entry(&tree, leaf));
            added.push('\n');
        }
    }
    if added.is_empty() {
        return Ok(());
    }
    ensure!(
        in_use.is_none(),
        "session {id} is in use on this machine ({}); close it there first",
        file.display()
    );
    if on_disk.is_some() {
        rehydrate(file)?;
        if !whole.ends_with('\n') {
            whole.push('\n');
        }
    }
    whole.push_str(&added);
    durable_write_private(file, whole.as_bytes())
}

/// Whether a session on the entry `at` shows the turn `leaf` is on: `at` is `leaf`, or follows it with no
/// message between, as a compaction made after the chat left does.
fn on_turn(tree: &HashMap<&str, &Value>, at: Option<&str>, leaf: &str) -> bool {
    let mut at = at;
    // Bounded, since a damaged file can name an entry as its own ancestor.
    for _ in 0..tree.len() {
        let Some(id) = at else { return false };
        if id == leaf {
            return true;
        }
        match tree.get(id) {
            Some(entry) if !is_message(entry) => at = entry["parentId"].as_str(),
            _ => return false,
        }
    }
    false
}

/// A `custom` entry under `leaf`. As the last line of the file it makes `leaf`'s branch the active one,
/// and it never enters the model's context.
fn carried_entry(tree: &HashMap<&str, &Value>, leaf: &str) -> String {
    let mut number = now_ms();
    let id = loop {
        let id = format!("{:08x}", number & 0xffff_ffff);
        if !tree.contains_key(id.as_str()) {
            break id;
        }
        number += 1;
    };
    json!({
        "type": "custom",
        "id": id,
        "parentId": leaf,
        "timestamp": now_iso8601(),
        "customType": CARRIED_TYPE,
        "content": "",
    })
    .to_string()
}

fn text_of<S: AsRef<str>>(lines: &[S]) -> String {
    let mut text = String::new();
    for line in lines {
        text.push_str(line.as_ref());
        text.push('\n');
    }
    text
}

/// The carried entries the session text `held` lacks, in order. `None` when `held` has a message the
/// carried lines do not, or has one of them with other content. Other entries only `held` has, such as
/// a compaction made after the chat left, do not count: they stay in the file.
fn missing_lines<'a>(held: &str, carried: &'a [String]) -> Option<Vec<&'a str>> {
    let held: HashMap<String, Value> = held.lines().skip(1).filter_map(entry_of).collect();
    let mut brought = HashSet::new();
    let mut missing = Vec::new();
    for line in &carried[1..] {
        let Some((id, entry)) = entry_of(line) else {
            continue;
        };
        match held.get(&id) {
            Some(own) if *own != entry && is_message(own) => return None,
            Some(_) => {}
            None => missing.push(line.as_str()),
        }
        brought.insert(id);
    }
    held.iter()
        .all(|(id, own)| !is_message(own) || brought.contains(id))
        .then_some(missing)
}

/// An entry line's id, and the entry without its `seq`, which only counts the lines of one file. `None`
/// for a session header, which is no entry.
fn entry_of(line: &str) -> Option<(String, Value)> {
    let mut entry: Value = serde_json::from_str(line).ok()?;
    entry.as_object_mut()?.remove("seq");
    if entry["type"] == "session" {
        return None;
    }
    let id = entry["id"].as_str()?.to_owned();
    Some((id, entry))
}

fn is_message(entry: &Value) -> bool {
    matches!(entry["type"].as_str(), Some("message" | "bash_execution"))
}
