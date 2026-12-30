//! Durable approval tickets (B15).
//!
//! A [`TicketStore`] persists approval tickets in `<dir>/approvals.jsonl`,
//! one JSON line per request/resolve. Reopening the same directory replays
//! the journal, so idempotency survives restarts.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Lifecycle state of an approval ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TicketStatus {
    Pending,
    Approved,
    Denied,
    /// Ended with no verdict: the held call was released because no client was attached, or its run
    /// was cancelled. Nobody decided, so a later identical call asks again.
    Released,
}

/// A durable request for approval to run a tool with specific args.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ticket {
    pub id: String,
    pub tool_name: String,
    pub args: serde_json::Value,
    pub status: TicketStatus,
    /// Why the call is held, as the gate said it. A journal line without one replays with `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The session that can answer this ticket. Older journals may have no session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The helper running the call in a shared journal. Direct calls and older rows have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_session: Option<String>,
    /// The folder the held call runs in, as the chat shows it. Older rows have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The helper that asked for the call, for a helper lane. Direct calls and older rows have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TicketSource {
    User,
    External,
    Config,
    Extension,
    Timeout,
    Unavailable,
    /// The run was cancelled while the ticket was held, so nobody denied it.
    Cancelled,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttributedDecision {
    pub source: TicketSource,
    pub decider: Option<String>,
    pub scope: Option<String>,
}

/// Append-only journal-backed store of approval tickets.
pub struct TicketStore {
    dir: PathBuf,
    tickets: HashMap<String, Ticket>,
    decisions: HashMap<String, AttributedDecision>,
    /// The journal's length when it was last read, so another process's decision is noticed.
    seen_len: u64,
}

/// Journal file name inside the store directory.
const JOURNAL_NAME: &str = "approvals.jsonl";

impl TicketStore {
    /// Open `dir` and replay any journal it holds. Nothing is created here, so a session that asks
    /// nobody leaves no directory behind; the first write makes it.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let mut store = Self {
            dir: dir.to_path_buf(),
            tickets: HashMap::new(),
            decisions: HashMap::new(),
            seen_len: 0,
        };
        store.replay()?;
        Ok(store)
    }

    /// Request approval for `tool_name` with `args`.
    ///
    /// Idempotent: the same helper session, tool name and canonical args JSON map to a
    /// deterministic id, so a repeat request returns the existing ticket
    /// without journaling a second request line. A ticket still pending for another session is taken
    /// over only when `takeover` is set, by a requester that can ask a person; any other requester gets
    /// that same ticket, owner unchanged.
    pub fn request(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        reason: Option<&str>,
        session: Option<&str>,
        helper_session: Option<&str>,
        cwd: Option<&str>,
        requester: Option<&str>,
        takeover: bool,
    ) -> Result<Ticket, String> {
        let id = self.slot_id(tool_name, args, helper_session)?;
        if let Some(existing) = self.tickets.get(&id)
            && existing.status != TicketStatus::Released
            && (!takeover
                || existing.status != TicketStatus::Pending
                || session.is_none()
                || existing.session.as_deref() == session)
        {
            return Ok(existing.clone());
        }
        let mut line = serde_json::json!({
            "op": "request",
            "id": id,
            "tool_name": tool_name,
            "args": args,
            "reason": reason,
        });
        if let Some(session) = session {
            line["session"] = serde_json::json!(session);
        }
        if let Some(helper_session) = helper_session {
            line["helper_session"] = serde_json::json!(helper_session);
        }
        if let Some(cwd) = cwd {
            line["cwd"] = serde_json::json!(cwd);
        }
        if let Some(requester) = requester {
            line["requester"] = serde_json::json!(requester);
        }
        self.append(&line)?;
        let ticket = Ticket {
            id: id.clone(),
            tool_name: tool_name.to_string(),
            args: args.clone(),
            status: TicketStatus::Pending,
            reason: reason.map(str::to_owned),
            session: session.map(str::to_owned),
            helper_session: helper_session.map(str::to_owned),
            cwd: cwd.map(str::to_owned),
            requester: requester.map(str::to_owned),
        };
        self.tickets.insert(id, ticket.clone());
        Ok(ticket)
    }
    /// Look up the stored ticket for `tool_name` with `args` without
    /// journaling anything.
    ///
    /// Uses the same canonicalization as [`request`](Self::request), so the
    /// Ask path can re-check a prior decision: `Some` with `Pending` means
    /// still waiting, `Approved`/`Denied` means already resolved, `None`
    /// means no ticket was ever requested for these args.
    pub fn lookup(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        helper_session: Option<&str>,
    ) -> Result<Option<Ticket>, String> {
        let id = self.slot_id(tool_name, args, helper_session)?;
        Ok(self.tickets.get(&id).cloned())
    }
    /// End a pending ticket with no verdict, attributed to `source`. Only the session that owns the
    /// ticket can end it: a ticket another session took over stays pending and is returned as it
    /// stands, as is a ticket already settled. A later identical `request` asks again.
    pub fn release(
        &mut self,
        id: &str,
        session: &str,
        source: TicketSource,
        decider: Option<&str>,
    ) -> Result<Ticket, String> {
        self.refresh()?;
        let ticket = self
            .tickets
            .get(id)
            .ok_or_else(|| format!("unknown approval ticket {id}"))?;
        if ticket.status != TicketStatus::Pending || ticket.session.as_deref() != Some(session) {
            return Ok(ticket.clone());
        }
        let decision = AttributedDecision {
            source,
            decider: decider.map(str::to_owned),
            scope: None,
        };
        // The session is journaled so replay ends only this session's ticket. The ownership check
        // above can go stale before this append lands, when another session takes the ticket over.
        let line = serde_json::json!({"op":"release", "id":id, "decision":decision, "session":session});
        self.append(&line)?;
        match self.tickets.get_mut(id) {
            Some(ticket) => ticket.status = TicketStatus::Released,
            None => return Err(format!("unknown approval ticket {id}")),
        }
        self.decisions.insert(id.to_owned(), decision);
        self.tickets
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown approval ticket {id}"))
    }

    /// Uses up the approval of `tool_name` with `args`, so the next identical call asks again. A ticket
    /// that is not approved, or none at all, is left as it is.
    pub fn spend(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        helper_session: Option<&str>,
    ) -> Result<(), String> {
        let Some(ticket) = self.lookup(tool_name, args, helper_session)? else {
            return Ok(());
        };
        if ticket.status != TicketStatus::Approved {
            return Ok(());
        }
        self.append(&serde_json::json!({"op":"spend", "id":ticket.id}))?;
        if let Some(ticket) = self.tickets.get_mut(&ticket.id) {
            ticket.status = TicketStatus::Released;
        }
        Ok(())
    }

    /// Re-reads the journal first, so a verdict another process recorded since the last read is
    /// the first decision and a conflicting one is refused.
    pub fn resolve_with_source(
        &mut self,
        id: &str,
        approved: bool,
        source: TicketSource,
        decider: Option<&str>,
        scope: Option<&str>,
    ) -> Result<Ticket, String> {
        self.refresh()?;
        let ticket = self
            .tickets
            .get(id)
            .ok_or_else(|| format!("unknown approval ticket {id}"))?;
        let status = if approved {
            TicketStatus::Approved
        } else {
            TicketStatus::Denied
        };
        if ticket.status == TicketStatus::Released {
            return Err(format!(
                "approval ticket {id} was released with no verdict (no client was attached, or its run was cancelled): there is nothing to approve or deny"
            ));
        }
        if ticket.status != TicketStatus::Pending {
            if ticket.status == status {
                return Ok(ticket.clone());
            }
            return Err(format!("Conflict: approval ticket {id} already resolved"));
        }
        let decision = AttributedDecision {
            source,
            decider: decider.map(str::to_owned),
            scope: scope.map(str::to_owned),
        };
        let line =
            serde_json::json!({"op":"resolve", "id":id, "approved":approved, "decision":decision});
        self.append(&line)?;
        // The fallible append sits between the check and the write, so look the ticket up again.
        match self.tickets.get_mut(id) {
            Some(ticket) => ticket.status = status,
            None => return Err(format!("unknown approval ticket {id}")),
        }
        self.decisions.insert(id.to_owned(), decision);
        self.tickets
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown approval ticket {id}"))
    }

    /// The ticket's status after re-reading the journal, so a verdict another process recorded
    /// is seen.
    pub fn status(&mut self, id: &str) -> Result<TicketStatus, String> {
        self.refresh()?;
        self.tickets
            .get(id)
            .map(|ticket| ticket.status)
            .ok_or_else(|| format!("unknown approval ticket {id}"))
    }

    /// Every ticket, ordered by id.
    pub fn list(&self) -> Vec<Ticket> {
        let mut tickets: Vec<Ticket> = self.tickets.values().cloned().collect();
        tickets.sort_by(|a, b| a.id.cmp(&b.id));
        tickets
    }

    /// Walk past collisions until the slot is free or holds this helper's exact call.
    fn slot_id(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        helper_session: Option<&str>,
    ) -> Result<String, String> {
        let canonical = canonical_string(args)?;
        self.refresh()?;
        let mut id = ticket_id(tool_name, &canonical, helper_session);
        while let Some(held) = self.tickets.get(&id) {
            if held.tool_name == tool_name
                && held.args == *args
                && held.helper_session.as_deref() == helper_session
            {
                break;
            }
            id = ticket_id(tool_name, &id, helper_session);
        }
        Ok(id)
    }

    fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL_NAME)
    }

    fn append(&self, line: &serde_json::Value) -> Result<(), String> {
        let path = self.journal_path();
        let existed = path.exists();
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("create approvals dir {}: {e}", self.dir.display()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("open approvals journal: {e}"))?;
        let mut record = serde_json::to_string(line)
            .map_err(|e| format!("encode approvals journal record: {e}"))?;
        record.push('\n');
        file.write_all(record.as_bytes())
            .map_err(|e| format!("write approvals journal: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync approvals journal: {e}"))?;
        if !existed {
            std::fs::File::open(&self.dir)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| format!("sync approvals directory: {e}"))?;
        }
        Ok(())
    }

    /// Replays the journal when another process has appended to it since the last read, so a
    /// verdict `frank approvals resolve` wrote is seen by a session that is already running.
    fn refresh(&mut self) -> Result<(), String> {
        let len = std::fs::metadata(self.journal_path())
            .map(|meta| meta.len())
            .unwrap_or(0);
        if len != self.seen_len {
            self.replay()?;
        }
        Ok(())
    }

    fn replay(&mut self) -> Result<(), String> {
        let path = self.journal_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.seen_len = 0;
                return Ok(());
            }
            Err(error) => return Err(format!("read approvals journal: {error}")),
        };
        self.seen_len = text.len() as u64;
        for raw in text.lines() {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
                continue;
            };
            match entry.get("op").and_then(|op| op.as_str()) {
                Some("release") => {
                    let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    // A release line without a session comes from a journal written before this
                    // field; it ends whichever session holds the pending ticket, as it always did.
                    let release_session = entry.get("session").and_then(|v| v.as_str());
                    if let Some(ticket) = self.tickets.get_mut(id)
                        && ticket.status == TicketStatus::Pending
                        && release_session.is_none_or(|s| ticket.session.as_deref() == Some(s))
                    {
                        ticket.status = TicketStatus::Released;
                        let decision = entry
                            .get("decision")
                            .and_then(|v| {
                                serde_json::from_value::<AttributedDecision>(v.clone()).ok()
                            })
                            .unwrap_or(AttributedDecision {
                                source: TicketSource::Unknown,
                                decider: None,
                                scope: None,
                            });
                        self.decisions.insert(id.to_owned(), decision);
                    }
                }
                Some("request") => {
                    let (Some(id), Some(tool), Some(args)) = (
                        entry.get("id").and_then(|v| v.as_str()),
                        entry.get("tool_name").and_then(|v| v.as_str()),
                        entry.get("args"),
                    ) else {
                        continue;
                    };
                    let entry_session = entry
                        .get("session")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    let entry_reason = entry
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    let entry_cwd = entry.get("cwd").and_then(|v| v.as_str()).map(str::to_owned);
                    let entry_requester = entry
                        .get("requester")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    self.tickets
                        .entry(id.to_owned())
                        .and_modify(|ticket| {
                            if ticket.status == TicketStatus::Released {
                                ticket.status = TicketStatus::Pending;
                                ticket.reason.clone_from(&entry_reason);
                                ticket.session.clone_from(&entry_session);
                                ticket.cwd.clone_from(&entry_cwd);
                                ticket.requester.clone_from(&entry_requester);
                            } else if ticket.status == TicketStatus::Pending && entry_session.is_some() {
                                ticket.session.clone_from(&entry_session);
                                ticket.cwd.clone_from(&entry_cwd);
                                ticket.requester.clone_from(&entry_requester);
                            }
                        })
                        .or_insert_with(|| Ticket {
                            id: id.to_owned(),
                            tool_name: tool.to_owned(),
                            args: args.clone(),
                            status: TicketStatus::Pending,
                            reason: entry_reason.clone(),
                            session: entry_session.clone(),
                            helper_session: entry
                                .get("helper_session")
                                .and_then(|v| v.as_str())
                                .map(str::to_owned),
                            cwd: entry_cwd.clone(),
                            requester: entry_requester.clone(),
                        });
                }
                Some("spend") => {
                    if let Some(ticket) = entry
                        .get("id")
                        .and_then(|v| v.as_str())
                        .and_then(|id| self.tickets.get_mut(id))
                        && ticket.status == TicketStatus::Approved
                    {
                        ticket.status = TicketStatus::Released;
                    }
                }
                Some("resolve") => {
                    let (Some(id), Some(approved)) = (
                        entry.get("id").and_then(|v| v.as_str()),
                        entry.get("approved").and_then(|v| v.as_bool()),
                    ) else {
                        continue;
                    };
                    if let Some(ticket) = self.tickets.get_mut(id)
                        && ticket.status == TicketStatus::Pending
                    {
                        ticket.status = if approved {
                            TicketStatus::Approved
                        } else {
                            TicketStatus::Denied
                        };
                        let decision = entry
                            .get("decision")
                            .and_then(|v| {
                                serde_json::from_value::<AttributedDecision>(v.clone()).ok()
                            })
                            .unwrap_or(AttributedDecision {
                                source: TicketSource::Unknown,
                                decider: None,
                                scope: None,
                            });
                        self.decisions.insert(id.to_owned(), decision);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Recursively sort object keys so the same args always hash alike
/// regardless of key insertion order.
fn canonical(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::with_capacity(keys.len());
            for key in keys {
                out.insert(key.clone(), canonical(&map[key]));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonical).collect())
        }
        _ => value.clone(),
    }
}

fn canonical_string(args: &serde_json::Value) -> Result<String, String> {
    serde_json::to_string(&canonical(args)).map_err(|e| format!("canonicalize approval args: {e}"))
}

/// Deterministic `t-<16 lowercase hex>` id: the first 64 bits of SHA-256 over the tool name plus
/// canonical args JSON and, only for shared journals, the helper's session. Direct ids stay unchanged.
fn ticket_id(tool_name: &str, canonical_args: &str, helper_session: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update((tool_name.len() as u64).to_be_bytes());
    hasher.update(tool_name.as_bytes());
    hasher.update((canonical_args.len() as u64).to_be_bytes());
    hasher.update(canonical_args.as_bytes());
    if let Some(session) = helper_session {
        hasher.update((session.len() as u64).to_be_bytes());
        hasher.update(session.as_bytes());
    }
    let digest = hasher.finalize();
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    format!("t-{:016x}", u64::from_be_bytes(head))
}

