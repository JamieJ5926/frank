//! The chat's approval prompt: a gated call waits here for its approve or deny key, or Esc.

use std::collections::HashSet;
use std::path::Path;

use frank_agent::approvals::{TicketSource, TicketStatus, TicketStore};
use frank_agent::safety_gate::ApprovalNotice;
use frank_tui::utils::{fill_template, strip_terminal_sequences};
use serde_json::Value;

use crate::state::ChatState;
use frank_chat_input::keymap::{Action, ChatKeys};

/// The call the chat draws while it waits, and how many more wait behind it.
pub struct ApprovalPromptView<'a> {
    pub number: usize,
    pub tool_name: &'a str,
    pub args: &'a str,
    pub reason: &'a str,
    /// The folder the call runs in, when the ticket names one. An older ticket names none.
    pub cwd: Option<&'a str>,
    /// The helper that asked, when the call is a helper's.
    pub requester: Option<&'a str>,
    /// Calls queued behind this one.
    pub queued: usize,
}

impl ApprovalPromptView<'_> {
    /// The arguments as the rows a person reads, never the raw JSON. The folder the call runs in comes first, when
    /// one is known. A `bash` call is its command, a `write` call is its path and size (`write_summary` has `{path}`
    /// and `{bytes}`), and every other field is a `key: value` row. Arguments that are not a JSON object are shown
    /// as given. The gate's reason is the last row, unless it is only the generic `approval required for` line.
    pub fn body(&self, write_summary: &str) -> Vec<String> {
        let mut rows = Vec::new();
        let object = match serde_json::from_str::<Value>(self.args) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        };
        let text = |key: &str| {
            object
                .as_ref()
                .and_then(|map| map.get(key))
                .and_then(Value::as_str)
        };
        let mut shown: Vec<&str> = Vec::new();
        // A `bash` call's own `cwd` argument is its folder, resolved against the ticket's folder, and is shown as
        // the folder rather than again as an argument. With no ticket folder there is nothing to resolve it against,
        // so it is shown as an argument.
        let mut folder = self.cwd.map(str::to_owned);
        if self.tool_name == "bash"
            && let (Some(arg), Some(base)) = (text("cwd"), self.cwd)
        {
            let resolved = frank_fs::path_utils::resolve_to_cwd(arg, Path::new(base));
            folder = Some(match resolved {
                Ok(path) => path.display().to_string(),
                Err(_) => arg.to_owned(),
            });
            shown.push("cwd");
        }
        rows.extend(folder.map(|folder| format!("folder: {folder}")));
        match &object {
            Some(map) => {
                if self.tool_name == "bash"
                    && let Some(command) = text("command")
                {
                    rows.extend(command.lines().map(str::to_owned));
                    shown.push("command");
                }
                if self.tool_name == "write"
                    && let (Some(path), Some(content)) = (text("path"), text("content"))
                {
                    rows.push(fill_template(
                        write_summary,
                        &[("path", path), ("bytes", &content.len().to_string())],
                    ));
                    shown.extend(["path", "content"]);
                }
                for (key, value) in map {
                    if shown.contains(&key.as_str()) {
                        continue;
                    }
                    let value = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    let mut lines = value.lines();
                    rows.push(format!("{key}: {}", lines.next().unwrap_or("")));
                    rows.extend(lines.map(str::to_owned));
                }
            }
            None => rows.extend(self.args.lines().map(str::to_owned)),
        }
        // A helper's reason starts with `helper NAME: `, which is not shown. The generic line is not shown either,
        // whether or not that prefix is there, so the prefix is stripped before the check.
        let reason = match self.requester {
            Some(name) => self
                .reason
                .strip_prefix(format!("helper {name}: ").as_str())
                .unwrap_or(self.reason),
            None => self.reason,
        };
        if !reason.is_empty() && !reason.starts_with("approval required for") {
            rows.push(reason.to_owned());
        }
        rows
    }
}

/// One gated call waiting for its verdict.
#[derive(Debug)]
pub struct ApprovalPrompt {
    notice: ApprovalNotice,
}

/// The button an approval card sends, named by the `act` id Tern reports back for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardAction {
    Allow,
    Deny,
    Always,
}

impl CardAction {
    /// The action an `act` id names, or None for any other id. `once` is the scope the approval card offers, so it
    /// is Allow. The id is matched, not a button's label.
    pub fn from_act(act: &str) -> Option<Self> {
        match act {
            "allow" | "once" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

impl ApprovalPrompt {
    pub fn new(notice: ApprovalNotice) -> Self {
        Self { notice }
    }

    pub fn ticket_id(&self) -> &str {
        &self.notice.ticket_id
    }

    pub fn view(&self, queued: usize) -> ApprovalPromptView<'_> {
        ApprovalPromptView {
            number: self.notice.number,
            tool_name: &self.notice.tool_name,
            args: &self.notice.args,
            reason: &self.notice.reason,
            cwd: self.notice.cwd.as_deref(),
            // A helper ticket written before `requester` was journaled still names the helper in
            // its reason, so keep attributing it to that helper.
            requester: self
                .notice
                .requester
                .as_deref()
                .or_else(|| helper_name(&self.notice.reason)),
            queued,
        }
    }
}

/// The helper name in a legacy `helper NAME: ` reason prefix, when present.
fn helper_name(reason: &str) -> Option<&str> {
    let after = reason.strip_prefix("helper ")?;
    let (name, _) = after.split_once(": ")?;
    (!name.is_empty()).then_some(name)
}

/// A verdict answered on a peer's prompt, bound to the daemon whose prompt it answered.
#[derive(Debug)]
pub struct PeerVerdict {
    /// The ticket the verdict answers.
    pub ticket: String,
    /// `true` approves the call, `false` denies it.
    pub approve: bool,
    /// The daemon that showed the prompt (`RemoteChat::approval_owner`), so it is never sent to another.
    pub owner: Option<String>,
}

impl ChatState {
    /// Shows `notice` when no approval is open, otherwise queues it behind the open one.
    pub fn push_approval(&mut self, notice: ApprovalNotice) {
        self.approvals.push_back(notice);
        self.open_next_approval();
        self.set_current_tab_state();
    }

    /// Reads the approval journal and queues each pending ticket not already on screen. The journal
    /// is the only route a held call has to the chat: its gate writes the ticket there and waits for
    /// the verdict in the same file. A ticket another session asked for is left alone; a ticket
    /// with no session, written before sessions were recorded, is shown. Returns whether a row was
    /// added.
    pub fn poll_approvals(&mut self, session: Option<&str>) -> Result<bool, String> {
        if self.approvals_remote {
            return Ok(false);
        }
        let Some(dir) = self.approvals_dir.clone() else {
            return Ok(false);
        };
        let store = TicketStore::open(&dir)?;
        let mut added = false;
        for ticket in store.list() {
            let foreign = ticket.session.is_some() && ticket.session.as_deref() != session;
            let settled = ticket.status != TicketStatus::Pending;
            if settled || foreign || self.shows_approval(&ticket.id) {
                continue;
            }
            let number = self.approvals.len() + usize::from(self.approval.is_some()) + 1;
            self.push_approval(ApprovalNotice {
                tool_call_id: ticket.id.clone(),
                ticket_id: ticket.id,
                number,
                tool_name: ticket.tool_name,
                args: ticket.args.to_string(),
                reason: ticket.reason.unwrap_or_default(),
                cwd: ticket.cwd,
                requester: ticket.requester,
            });
            added = true;
        }
        Ok(added)
    }

    fn shows_approval(&self, ticket_id: &str) -> bool {
        self.approval
            .as_ref()
            .is_some_and(|prompt| prompt.ticket_id() == ticket_id)
            || self
                .approvals
                .iter()
                .any(|notice| notice.ticket_id == ticket_id)
    }

    /// Opens the oldest queued notice when none is open.
    fn open_next_approval(&mut self) {
        if self.approval.is_none() {
            self.approval = self.approvals.pop_front().map(ApprovalPrompt::new);
            self.approval_expanded = false;
        }
    }

    /// Answers the open approval, then opens the next queued one. `false` denies the call. The
    /// verdict is written to the journal, where the held call's gate reads it, and a transcript
    /// line says what was answered and that the user answered it.
    pub fn answer_approval(&mut self, approved: bool) {
        let Some(prompt) = self.approval.take() else {
            return;
        };
        self.record_verdict(prompt.ticket_id(), approved);
        let view = prompt.view(0);
        // Keep the display reason on one line without copying the call's arguments.
        let reason = strip_terminal_sequences(view.reason)
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let reason = if reason.is_empty() {
            reason
        } else {
            format!(": {reason}")
        };
        let texts = self.texts();
        let template = if approved {
            &texts.approval_approved_notice
        } else {
            &texts.approval_denied_notice
        };
        let notice = fill_template(
            template,
            &[
                ("number", &view.number.to_string()),
                ("tool", view.tool_name),
                ("reason", &reason),
            ],
        );
        self.push_notice(notice);
        self.open_next_approval();
        self.set_current_tab_state();
    }

    /// Answers the open approval from an approval card's button. `Always` approves the one open call, the same as
    /// `Allow`, and stores no session grant. The journal may still treat an identical later call as already approved;
    /// that is existing journal behaviour.
    pub fn answer_card(&mut self, action: CardAction) {
        self.answer_approval(action != CardAction::Deny);
    }

    /// Releases this turn's own holds with no verdict, so nobody's deny is journaled. Helpers can outlive the
    /// turn, so keep their prompts open. Drop unowned and foreign rows without deciding them.
    pub fn clear_approvals(&mut self, session: Option<&str>) {
        let (raised, helpers) = self.raised_tickets(session);
        let open = self.approval.take().map(|prompt| prompt.notice);
        let queued = std::mem::take(&mut self.approvals);
        for notice in open.into_iter().chain(queued) {
            if self.approvals_remote {
                // A peer's tickets are denied over the wire on the next flush, unless a helper raised them.
                if self.peer_helpers.contains(&notice.ticket_id) {
                    self.approvals.push_back(notice);
                } else {
                    self.record_verdict(&notice.ticket_id, false);
                }
            } else if helpers.contains(&notice.ticket_id) {
                self.approvals.push_back(notice);
            } else if raised.contains(&notice.ticket_id)
                && let Some(session) = session
            {
                self.release_verdict(&notice.ticket_id, session);
            }
        }
        self.open_next_approval();
        self.set_current_tab_state();
    }

    /// Ends a held ticket with no verdict, as the cancelled source, so a later identical call asks again.
    fn release_verdict(&mut self, ticket_id: &str, session: &str) {
        let Some(dir) = self.approvals_dir.clone() else {
            return;
        };
        let result = TicketStore::open(&dir).and_then(|mut store| {
            store.release(ticket_id, session, TicketSource::Cancelled, None)
        });
        if let Err(error) = result {
            self.push_warning(format!("approval {ticket_id}: {error}"));
        }
    }

    /// Pending tickets routed to this chat, split between the chat itself and its helpers.
    fn raised_tickets(&mut self, session: Option<&str>) -> (HashSet<String>, HashSet<String>) {
        let (Some(session), Some(dir), false) = (session, self.approvals_dir.clone(), self.approvals_remote) else {
            return Default::default();
        };
        let store = match TicketStore::open(&dir) {
            Ok(store) => store,
            Err(error) => {
                self.push_warning(format!("approval journal: {error}"));
                return Default::default();
            }
        };
        let mut raised = HashSet::new();
        let mut helpers = HashSet::new();
        for ticket in store.list() {
            if ticket.status == TicketStatus::Pending && ticket.session.as_deref() == Some(session) {
                if ticket.helper_session.is_some() {
                    helpers.insert(ticket.id);
                } else {
                    raised.insert(ticket.id);
                }
            }
        }
        (raised, helpers)
    }

    /// Writes a verdict to the journal. The store refuses a verdict that conflicts with the one it
    /// holds, so the call follows the first decision, and that refusal is shown in the transcript.
    fn record_verdict(&mut self, ticket_id: &str, approved: bool) {
        if self.approvals_remote {
            self.peer_verdicts.push(PeerVerdict {
                ticket: ticket_id.to_owned(),
                approve: approved,
                owner: self.peer_prompt_owner.clone(),
            });
            return;
        }
        let Some(dir) = self.approvals_dir.clone() else {
            return;
        };
        let result = TicketStore::open(&dir).and_then(|mut store| {
            store.resolve_with_source(ticket_id, approved, TicketSource::User, None, None)
        });
        if let Err(error) = result {
            self.push_warning(format!("approval {ticket_id}: {error}"));
        }
    }

    /// Drops every row whose ticket is no longer pending, such as one a shell verdict settled, and
    /// opens the next queued row when the open one went. A journal that cannot be read keeps the
    /// rows; the poll reports that failure.
    pub fn drop_settled_approvals(&mut self) -> bool {
        if self.approvals_remote {
            return false;
        }
        let Some(dir) = self.approvals_dir.clone() else {
            return false;
        };
        if self.approval.is_none() && self.approvals.is_empty() {
            return false;
        }
        let Ok(store) = TicketStore::open(&dir) else {
            return false;
        };
        let before = self.approvals.len() + usize::from(self.approval.is_some());
        let pending: HashSet<String> = store
            .list()
            .into_iter()
            .filter(|ticket| ticket.status == TicketStatus::Pending)
            .map(|ticket| ticket.id)
            .collect();
        if self
            .approval
            .as_ref()
            .is_some_and(|prompt| !pending.contains(prompt.ticket_id()))
        {
            self.approval = None;
        }
        self.approvals
            .retain(|notice| pending.contains(&notice.ticket_id));
        self.open_next_approval();
        let changed = before != self.approvals.len() + usize::from(self.approval.is_some());
        if changed {
            self.set_current_tab_state();
        }
        changed
    }

    /// Shows the daemon's pending tickets for this chat and drops the rows it no longer lists. `owner`
    /// names the daemon that showed them, which a verdict answered on one is bound to. A row with a
    /// verdict not yet sent stays. Returns whether a row was added or dropped.
    pub fn apply_peer_tickets(&mut self, tickets: &[frank_rpc::commands::approvals::ApprovalRow], owner: Option<String>) -> bool {
        self.peer_prompt_owner = owner;
        let before = self.approvals.len() + usize::from(self.approval.is_some());
        let open_before = self.approval.as_ref().map(|prompt| prompt.ticket_id().to_owned());
        self.peer_helpers = tickets
            .iter()
            .filter(|ticket| ticket.helper_session.is_some())
            .map(|ticket| ticket.id.clone())
            .collect();
        let mut listed: HashSet<String> = tickets.iter().map(|ticket| ticket.id.clone()).collect();
        listed.extend(self.peer_verdicts.iter().map(|verdict| verdict.ticket.clone()));
        if self
            .approval
            .as_ref()
            .is_some_and(|prompt| !listed.contains(prompt.ticket_id()))
        {
            self.approval = None;
        }
        self.approvals.retain(|notice| listed.contains(&notice.ticket_id));
        for ticket in tickets {
            let shown = self
                .approval
                .as_ref()
                .is_some_and(|prompt| prompt.ticket_id() == ticket.id)
                || self.approvals.iter().any(|notice| notice.ticket_id == ticket.id);
            let answered = self.peer_verdicts.iter().any(|verdict| verdict.ticket == ticket.id);
            if shown || answered {
                continue;
            }
            let number = self.approvals.len() + usize::from(self.approval.is_some()) + 1;
            self.push_approval(ApprovalNotice {
                tool_call_id: ticket.id.clone(),
                ticket_id: ticket.id.clone(),
                number,
                tool_name: ticket.tool_name.clone(),
                args: ticket.args.to_string(),
                reason: ticket.reason.clone().unwrap_or_default(),
                cwd: ticket.cwd.clone(),
                requester: ticket.requester.clone(),
            });
        }
        self.open_next_approval();
        let open_after = self.approval.as_ref().map(|prompt| prompt.ticket_id().to_owned());
        before != self.approvals.len() + usize::from(self.approval.is_some()) || open_before != open_after
    }

    /// The verdicts answered on the prompts `owner` showed and not sent yet, oldest first.
    pub fn peer_verdicts_for(&self, owner: Option<&str>) -> Vec<(String, bool)> {
        self.peer_verdicts
            .iter()
            .filter(|verdict| verdict.owner.as_deref() == owner)
            .map(|verdict| (verdict.ticket.clone(), verdict.approve))
            .collect()
    }

    /// Drops every queued verdict bound to a daemon other than `owner`, which can never take it.
    pub fn drop_peer_verdicts_not_for(&mut self, owner: Option<&str>) {
        self.peer_verdicts.retain(|verdict| verdict.owner.as_deref() == owner);
    }

    /// Drops the queued verdict for `ticket` bound to `owner`, once the daemon took it.
    pub fn remove_peer_verdict(&mut self, ticket: &str, owner: Option<&str>) {
        if let Some(index) = self
            .peer_verdicts
            .iter()
            .position(|verdict| verdict.ticket == ticket && verdict.owner.as_deref() == owner)
        {
            self.peer_verdicts.remove(index);
        }
    }

    pub fn approval_view(&self) -> Option<ApprovalPromptView<'_>> {
        self.approval
            .as_ref()
            .map(|prompt| prompt.view(self.approvals.len()))
    }

    /// `Some(true)` approves, `Some(false)` denies (Esc included), `None` ignores the key. `id` is
    /// the key's id and `data` its terminal bytes: a printable character has no id, so `y` and `n`
    /// match on `data`, ignoring case, so a shifted letter answers too. A printable key answers
    /// only while the draft is empty: with text in the input box it is the draft's, so a letter
    /// meant for the draft never approves a call. A key with an id (a chord, Esc) answers either
    /// way. Enter is unbound here, and every key is ignored while no approval is open.
    pub fn approval_answer(
        &self,
        id: Option<&str>,
        data: Option<&str>,
        keys: &ChatKeys,
        draft_empty: bool,
    ) -> Option<bool> {
        self.approval.as_ref()?;
        let data = data.filter(|_| draft_empty);
        let pressed = |action| keys.matches(action, id) || keys.matches_ignoring_case(action, data);
        if pressed(Action::ApprovalApprove) {
            Some(true)
        } else if pressed(Action::ApprovalDeny) || keys.matches(Action::Interrupt, id) {
            Some(false)
        } else {
            None
        }
    }
}
