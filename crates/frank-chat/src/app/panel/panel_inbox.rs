use std::sync::Mutex;

use frank_panel_wire::InboxLineState;
use frank_settings::panel::PanelTab;
use frank_tui_chat::chat::PanelMode;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::task::JoinHandle;

use super::paints_rows;

/// One answer the panel sent: its item, the reply text and the options a multi-select question ticked, and the task
/// that resolves to whether the daemon accepted it.
struct Sent {
    item: String,
    text: String,
    selected: Vec<String>,
    accepted: JoinHandle<bool>,
}

/// The answers sent from the panel that a key can still act on.
struct Answered {
    /// The last key's answer. The next key takes it, so only that key can undo it.
    last: Option<Sent>,
    /// The answer of the key before the one now handled. That one key can land on the same item, which the panel lists
    /// until the daemon's next feed document drops it.
    before: Option<Sent>,
}

impl Answered {
    /// Takes the answer of the key before this one, when it answered `item`.
    fn take_before(&mut self, item: &str) -> Option<Sent> {
        self.before.take().filter(|sent| sent.item == item)
    }
}

static ANSWERED: Mutex<Answered> = Mutex::new(Answered { last: None, before: None });

/// Runs `answer`, the call that sends `text` and `selected` to `item`, in the background and holds it for the next key.
/// When the key before this one answered `item` too, `answer` waits for that call to end, so the daemon judges the two
/// in key order. The daemon refuses the second once it has accepted the first. The second inherits that acceptance only
/// when it repeats the first's answer; a different answer on the same item starts a fresh record, which counts as
/// answered only by its own acceptance.
pub(super) fn remember_answered(
    item: String,
    text: String,
    selected: Vec<String>,
    answer: impl Future<Output = bool> + Send + 'static,
) {
    let mut answered = ANSWERED.lock().unwrap_or_else(|poison| poison.into_inner());
    let before = answered.take_before(&item);
    let repeat = before.as_ref().is_some_and(|sent| sent.text == text && sent.selected == selected);
    let accepted = tokio::spawn(async move {
        let before = match before {
            Some(sent) => sent.accepted.await.unwrap_or(false),
            None => false,
        };
        answer.await || (repeat && before)
    });
    answered.last = Some(Sent { item, text, selected, accepted });
}

/// Holds the answer of the key before this one for the next key too, when this key landed on the same `item` with the
/// same answer and the feed has already dropped it.
pub(super) fn keep_answered(item: &str, text: &str, selected: &[String]) {
    let mut answered = ANSWERED.lock().unwrap_or_else(|poison| poison.into_inner());
    answered.last = answered.take_before(item).filter(|sent| sent.text == text && sent.selected == selected);
}

/// The answer the key before `key` sent from the panel, when `key` is the undo key. Any other key forgets the answer,
/// unless it lands on the same item (`remember_answered`, `keep_answered`), and that keeps it for undo only when it
/// repeats the answer.
pub(in crate::app) fn take_answered(key: &KeyEvent) -> Option<(String, JoinHandle<bool>)> {
    let mut answered = ANSWERED.lock().unwrap_or_else(|poison| poison.into_inner());
    let last = answered.last.take();
    if key.code == KeyCode::Char('u') && key.modifiers == KeyModifiers::NONE {
        answered.before = None;
        return last.map(|sent| (sent.item, sent.accepted));
    }
    answered.before = last;
    None
}

impl super::super::Ui<'_> {
    /// The undo key with the docked column focused on the Inbox tab: undoes `just_answered`, the answer the key before
    /// it sent, in any folder, else reopens the answered item under the Done folder's cursor. Says whether it took the
    /// key; off the Inbox tab it leaves `just_answered` for the strip undo.
    pub(in crate::app) fn inbox_column_undo(&self, just_answered: &mut Option<(String, JoinHandle<bool>)>) -> bool {
        self.state.sidebar.selected_id() == PanelTab::Inbox.id()
            && paints_rows(self.state.sidebar.mode)
            && (just_answered.take().is_some_and(|answer| self.reopen_accepted(answer))
                || frank_sidebar::inbox_reopen_target().is_some_and(|item| self.reopen_answered(&item)))
    }

    /// The undo key in Strip mode with an empty input: undoes `just_answered`, the answer the key before it sent.
    /// Says whether it took the key; otherwise the key types.
    pub(in crate::app) fn inbox_strip_undo(&self, just_answered: &mut Option<(String, JoinHandle<bool>)>) -> bool {
        self.state.sidebar.mode == PanelMode::Strip
            && self.state.input.lines().iter().all(String::is_empty)
            && just_answered.take().is_some_and(|answer| self.reopen_accepted(answer))
    }

    /// Reopens the item of `answer` once the daemon has accepted that answer. The key cannot wait for the daemon, so
    /// the reopen waits for the answer's task in the background; a refused answer sends no `Reopen`. Always says the
    /// key took the undo.
    fn reopen_accepted(&self, (item, accepted): (String, JoinHandle<bool>)) -> bool {
        let socket = self.daemon.socket();
        tokio::spawn(async move {
            if accepted.await.unwrap_or(false) {
                super::super::sidebar_feed::inbox::reopen(socket, item).await;
            }
        });
        true
    }

    /// Reopens `item`, a settled row under the Done folder's cursor, through the daemon's `Reopen` call when the feed
    /// lists it as answered. Says whether it did.
    fn reopen_answered(&self, item: &str) -> bool {
        let answered = self
            .document
            .as_ref()
            .and_then(|document| document.inbox.as_ref())
            .is_some_and(|inbox| {
                inbox
                    .settled
                    .iter()
                    .any(|line| line.id == item && line.state == InboxLineState::Answered)
            });
        if answered {
            tokio::spawn(super::super::sidebar_feed::inbox::reopen(self.daemon.socket(), item.to_owned()));
        }
        answered
    }

    /// The quote key with the docked column focused on the Inbox tab's Replies folder: puts the
    /// reply's header and first paragraph into the chat input and focuses it. Says whether it quoted;
    /// any other row leaves the key unused.
    pub(in crate::app) fn inbox_column_quote(&mut self) -> bool {
        if self.state.sidebar.selected_id() != PanelTab::Inbox.id()
            || !paints_rows(self.state.sidebar.mode)
        {
            return false;
        }
        let Some((entry, body)) = frank_sidebar::inbox_quote_target() else {
            return false;
        };
        let text = quote_text(&entry, &body, &self.state.input.expanded());
        self.state.set_input_text(&text);
        frank_sidebar::blur();
        true
    }
}

/// The composer text for quoting a reply: the header, the reply's first paragraph as `> ` lines,
/// two newlines, then the existing draft.
fn quote_text(entry: &str, body: &str, draft: &str) -> String {
    let mut quoted = Vec::new();
    for line in body.lines() {
        if line.trim().is_empty() {
            if !quoted.is_empty() {
                break;
            }
            continue;
        }
        quoted.push(format!("> {line}"));
    }
    format!("Re: your reply {entry}\n{}\n\n{draft}", quoted.join("\n"))
}
