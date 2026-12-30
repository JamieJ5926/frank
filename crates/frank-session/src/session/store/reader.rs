//! A detached read-only copy of a session, for reading history off the thread that owns the
//! manager.

use std::sync::atomic::AtomicU64;

use frank_types::Tool;

use super::*;

/// Tells one history of a manager from another: a new manager and an in-place rewrite each take one.
static EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn next_epoch() -> u64 {
    EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// Whether a manager writes its session or only reads a copy of it.
pub(super) enum Access {
    Owner,
    /// The transcript as opened when the copy was taken. A rewrite renames a new file over the
    /// path, so this handle keeps the bytes the copy's spans locate. `None` when there was no
    /// plain file to open.
    Reader(Option<File>),
}

/// What a session held when the value was taken. It differs after an append, a leaf move, a
/// rewrite, a new tombstone or a replacement of the manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    epoch: u64,
    entries: usize,
    leaf_id: Option<String>,
    tombstones: usize,
}

/// An owned, read-only copy of a session: no lease, id claim, writer or sinks.
pub struct SessionReader {
    session: SessionManager,
    revision: Revision,
}

impl SessionReader {
    /// The revision the copy was taken at.
    pub fn revision(&self) -> &Revision {
        &self.revision
    }

    /// `SessionManager::build_session_context_handoff` over the copy.
    pub fn build_session_context_handoff(
        &self,
        bash_run_cap: Option<usize>,
    ) -> Result<SessionContext> {
        self.session.build_session_context_handoff(bash_run_cap)
    }

    /// `SessionManager::context_message_count` over the copy.
    pub fn context_message_count(&self) -> Result<usize> {
        self.session.context_message_count()
    }

    /// `SessionManager::context_page` over the copy.
    pub fn context_page(
        &self,
        bash_run_cap: Option<usize>,
        max_bytes: usize,
    ) -> Result<(Vec<Message>, usize, usize, u64)> {
        self.session.context_page(bash_run_cap, max_bytes)
    }

    /// `SessionManager::round_open_at` over the copy.
    pub fn round_open_at(&self, at_ms: i64) -> Result<bool> {
        self.session.round_open_at(at_ms)
    }

    /// `SessionManager::branch_messages` over the copy.
    pub fn branch_messages(&self) -> Result<Vec<Message>> {
        self.session.branch_messages()
    }

    /// `SessionManager::branch_messages_roles` over the copy.
    pub fn branch_messages_roles(&self, roles: &[Role]) -> Result<Vec<Message>> {
        self.session.branch_messages_roles(roles)
    }

    /// `SessionManager::branch_messages_newest_first` over the copy.
    pub fn branch_messages_newest_first(&self) -> impl Iterator<Item = Result<Message>> + '_ {
        self.session.branch_messages_newest_first()
    }

    /// `SessionManager::branch_has_message_role` over the copy.
    pub fn branch_has_message_role(&self, role: Role) -> bool {
        self.session.branch_has_message_role(role)
    }

    /// `SessionManager::entries` over the copy.
    pub fn entries(&self) -> Result<Vec<Cow<'_, SessionEntry>>> {
        self.session.entries()
    }

    /// `SessionManager::entries_of_kinds` over the copy.
    pub fn entries_of_kinds(
        &self,
        branch_only: bool,
        wanted: impl Fn(Kind) -> bool,
    ) -> Result<Vec<Cow<'_, SessionEntry>>> {
        self.session.entries_of_kinds(branch_only, wanted)
    }

    /// `export_html::html_for` over the copy.
    pub fn html_for(&self, system_prompt: Option<&str>, tools: &[Tool]) -> Result<String> {
        crate::export_html::html_for(&self.session, system_prompt, tools)
    }
}

impl SessionManager {
    pub fn revision(&self) -> Revision {
        Revision {
            epoch: self.epoch,
            entries: self.slots.len(),
            leaf_id: self.leaf_id.clone(),
            tombstones: self.tombstones.len(),
        }
    }

    /// The slots the branch gained since `since`, root to leaf. `None` when the history read then
    /// was rewritten and not only extended: a replaced or rewritten manager, or a leaf that no
    /// longer descends from the old one through entries appended after it. The walk visits only
    /// appended entries.
    fn appended_since(&self, since: &Revision) -> Option<Vec<usize>> {
        if self.epoch != since.epoch
            || self.tombstones.len() != since.tombstones
            || self.slots.len() < since.entries
        {
            return None;
        }
        let mut appended = Vec::new();
        let mut current = self.leaf_id.as_deref();
        // A parent sits before its child, so a corrupt parent cycle ends the walk.
        let mut bound = self.slots.len();
        while current != since.leaf_id.as_deref() {
            let index = *self.by_id.get(current?)?;
            if index < since.entries || index >= bound {
                return None;
            }
            bound = index;
            appended.push(index);
            current = self.slots[index].head.parent_id.as_deref();
        }
        appended.reverse();
        Some(appended)
    }

    /// The conversation messages appended to the branch since `since`, as `branch_messages` gives
    /// them. `None` when the history was rewritten, so the caller reads it again.
    pub fn branch_messages_since(&self, since: &Revision) -> Result<Option<Vec<Message>>> {
        let Some(appended) = self.appended_since(since) else {
            return Ok(None);
        };
        let mut file = None;
        let mut messages = Vec::new();
        for index in appended {
            if !matches!(self.slots[index].head.kind, Kind::Message(_)) {
                continue;
            }
            if let SessionEntry::Message(entry) = &*self.body_with(index, &mut file)? {
                messages.push(entry.message.clone());
            }
        }
        Ok(Some(messages))
    }

    /// `page`, a `context_page` read at `since`, with the messages appended since then, cut again
    /// to `max_bytes`. Only the appended bodies are read, plus the assistant reply a new tool
    /// result answers. `None` when the appends change what was already read (a rewritten history,
    /// a compaction, a brief amendment, a tool result prune, a result whose call is not the last reply's), so the
    /// caller reads the page again.
    pub fn extend_page(
        &self,
        since: &Revision,
        page: (Vec<Message>, usize, usize, u64),
        bash_run_cap: Option<usize>,
        max_bytes: usize,
    ) -> Result<Option<(Vec<Message>, usize, usize, u64)>> {
        let Some(appended) = self.appended_since(since) else {
            return Ok(None);
        };
        if appended.iter().any(|&index| {
            matches!(
                self.slots[index].head.kind,
                Kind::Compaction | Kind::BriefAmend | Kind::ToolResultPrune
            )
        }) {
            return Ok(None);
        }
        let mut file = None;
        let mut fresh = Vec::new();
        for index in appended {
            if !gives_context(self.slots[index].head.kind) {
                continue;
            }
            let entry = self.body_with(index, &mut file)?;
            // Position 1: only a compaction, excluded above, reads it.
            fresh.extend(context_messages(&entry, 1, bash_run_cap));
        }
        if fresh.is_empty() {
            return Ok(Some(page));
        }
        let mut calls = HashSet::new();
        let mut unanswered = false;
        for message in &fresh {
            match message {
                Message::Assistant(assistant) => calls.extend(call_ids(&assistant.content)),
                Message::ToolResult(result) => {
                    unanswered |= !calls.contains(&result.tool_call_id);
                }
                _ => {}
            }
        }
        if unanswered {
            let mut current = since.leaf_id.as_deref();
            let mut last_reply = None;
            // A parent sits before its child, so a corrupt parent cycle ends the walk.
            let mut bound = since.entries;
            while let Some(&index) = current.and_then(|id| self.by_id.get(id))
                && index < bound
            {
                bound = index;
                let head = &self.slots[index].head;
                if head.kind == Kind::Message(Role::Assistant) {
                    last_reply = Some(self.body_with(index, &mut file)?);
                    break;
                }
                current = head.parent_id.as_deref();
            }
            if let Some(SessionEntry::Message(entry)) = last_reply.as_deref()
                && let Message::Assistant(assistant) = &entry.message
            {
                calls.extend(call_ids(&assistant.content));
            }
            if fresh.iter().any(|message| {
                matches!(message, Message::ToolResult(result) if !calls.contains(&result.tool_call_id))
            }) {
                return Ok(None);
            }
        }
        let (mut messages, first, total, mut older_bytes) = page;
        let total = total + fresh.len();
        messages.append(&mut fresh);
        let sizes: Vec<usize> = messages.iter().map(message_json_len).collect();
        let mut used: usize = sizes.iter().sum();
        let mut cut = 0;
        while cut + 1 < messages.len() && used > max_bytes {
            used -= sizes[cut];
            older_bytes += sizes[cut] as u64;
            cut += 1;
        }
        messages.drain(..cut);
        Ok(Some((messages, first + cut, total, older_bytes)))
    }

    /// A copy to read on another thread. No body is read, and a body the file holds is not copied
    /// unless its kind stays in memory.
    pub fn reader(&self) -> Result<SessionReader> {
        // Sample the writer's landed flags before opening the file: a slot whose line has not
        // landed keeps its body in the snapshot, so a `WriteWhole` landing later cannot take away
        // its bytes, and a slot counted landed had its bytes on disk before the open. No wait for
        // the process writer.
        let not_landed: HashSet<&str> = self
            .unlanded
            .iter()
            .filter(|(_, landed)| !landed.load(Ordering::Acquire))
            .map(|(id, _)| id.as_str())
            .collect();
        let file = match self.file.as_deref() {
            Some(path) => match File::open(path) {
                Ok(file) => Some(file),
                // Not written yet, or compressed: reads go by path, as the manager's do.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reading session file {}", path.display()));
                }
            },
            None => None,
        };
        // Without a pinned file the open saw no queued line that landed after it, so keep the bodies
        // of every id still tracked as queued, whatever its flag reads now. A compressed transcript
        // has no queued writes, so its bodies are still read from the `.zst` sibling.
        let queued: HashSet<&str> = if file.is_none() {
            self.unlanded.iter().map(|(id, _)| id.as_str()).collect()
        } else {
            HashSet::new()
        };
        let on_disk = self.flushed && self.file.is_some();
        // A line whose queued write failed or was refused never landed; main's invariant keeps its
        // body resident so it stays readable from the copy rather than from the file.
        let slots = slots_of(
            self.slots.iter().map(|slot| Slot {
                head: slot.head.clone(),
                span: slot.span,
                body: slot
                    .body
                    .as_ref()
                    .filter(|_| {
                        !on_disk
                            || slot.span.is_none()
                            || slot.head.kind.keeps_body()
                            || not_landed.contains(&*slot.head.id)
                            || queued.contains(&*slot.head.id)
                    })
                    .cloned(),
            }),
            self.slots.len(),
        );
        Ok(SessionReader {
            session: SessionManager {
                file: self.file.clone(),
                access: Access::Reader(file),
                epoch: self.epoch,
                call_sink: None,
                entry_sink: None,
                last_hooked_end: self.last_hooked_end,
                flushed: self.flushed,
                header: self.header.clone(),
                slots,
                by_id: self.by_id.clone(),
                leaf_id: self.leaf_id.clone(),
                tombstones: self.tombstones.clone(),
                next_seq: self.next_seq,
                totals: self.totals.clone(),
                write: WriteAccess::Unleased,
                file_end: self.file_end,
                id_claim: false,
                views: RefCell::default(),
                unlanded: Vec::new(),
            },
            revision: self.revision(),
        })
    }
}

/// The ids of the tool calls an assistant reply makes.
fn call_ids(content: &[AssistantContent]) -> impl Iterator<Item = String> + '_ {
    content.iter().filter_map(|block| match block {
        AssistantContent::ToolCall(call) => Some(call.id.clone()),
        _ => None,
    })
}
