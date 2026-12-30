//! The recent chats popup (`app.chat.recentChats`): the newest chats of this project, numbered, over
//! the chat. It is the session picker's overlay with at most nine rows, so the drawing, the filter and
//! the switch are the picker's. The popup always names the row it opens on (`current`), which the
//! `/resume` picker leaves empty, and that tells the two apart.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::Utc;
use frank_panel_wire::SessionPhase;
use frank_session::session::{SessionKind, SessionListing};
use frank_tui_chat::chat::SelectItem;
use ratatui::crossterm::event::KeyEvent;

use super::typed_char;
use crate::app::{Flow, Ui};
use crate::cmd_session;
use crate::keymap::Action;
use crate::keys::key_data;
use crate::remote::RemoteChat as Chat;
use crate::state::{Overlay, Pick, PickRow, SessionScope};

/// Most rows the popup lists: one per digit key, 1 to 9.
const MAX_CHATS: usize = 9;

impl Ui<'_> {
    /// Opens the popup on the newest chat that is not the open one, so the key and Enter go back to
    /// the chat used before. With no other chat to go to it only says so.
    pub(super) async fn open_recent_chats(&mut self, chat: &Chat) {
        let mut sessions = match chat.sessions(false).await {
            Ok(sessions) => sessions,
            Err(error) => {
                self.state.push_notice(cmd_session::unlisted(&error));
                return;
            }
        };
        // A session with no message holds nothing to go back to.
        sessions.retain(|session| session.kind != SessionKind::Empty);
        sessions.truncate(MAX_CHATS);
        let states = chat.live_states().await;
        let open = chat.session_file();
        let is_open = |session: &SessionListing| open.as_deref() == Some(Path::new(&session.path));
        let Some(other) = sessions.iter().find(|session| !is_open(session)) else {
            let texts = self.state.texts();
            let notice = if sessions.is_empty() {
                // The text's indent lines it up in the picker; a notice has its own lead.
                texts.session_empty_text.trim_start().to_owned()
            } else {
                texts.session_only_current_text.clone()
            };
            self.state.push_notice(notice);
            return;
        };
        let highlight = other.id.clone();
        let now = Utc::now();
        let texts = self.state.texts();
        let rows: Vec<PickRow> = sessions
            .iter()
            .enumerate()
            .map(|(index, session)| {
                let title = cmd_session::chat_title(session);
                let state = state_word(&states, &session.id);
                let age = cmd_session::age(session.activity_ms, now, texts);
                let mark = if is_open(session) { "current " } else { "" };
                PickRow {
                    item: SelectItem {
                        value: session.id.clone(),
                        label: format!("{} {title}", index + 1),
                        description: Some(format!("{mark}{state} {age}")),
                        hint: None,
                        directory: false,
                    },
                    search: format!("{title} {state}"),
                    default: false,
                    current: false,
                }
            })
            .collect();
        self.state.session_scope = SessionScope::Current;
        self.state.session_pick.open();
        self.state.session_pick.paths = sessions
            .into_iter()
            .map(|session| (session.id, PathBuf::from(session.path)))
            .collect();
        // The popup borrows the input for its filter, so the draft waits aside.
        self.state.park_draft();
        self.state.open_pick(
            Pick::Session,
            rows,
            String::new(),
            highlight,
            self.look.picker_max_visible,
        );
    }

    /// The open popup's own keys: a digit jumps to its row and the send key to the highlighted one.
    /// The session picker's sort, scope, rename and delete keys do nothing here, since each would put
    /// the full list in the popup. `None` leaves the key to the picker: the arrows, Escape, the filter.
    pub(super) fn recent_chats_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        name: &str,
    ) -> Option<Flow> {
        let Overlay::Pick {
            kind: Pick::Session,
            list,
            current,
            items,
            ..
        } = &mut self.state.overlay
        else {
            return None;
        };
        if current.is_empty() {
            return None;
        }
        let keys = &self.prefs.keys;
        if let Some(digit @ '1'..='9') = typed_char(key) {
            let index = digit as usize - '1' as usize;
            // A row the filter hides shows no digit, so its digit does nothing.
            let Some(row) = items
                .get(index)
                .filter(|row| list.contains_value(&row.item.value))
            else {
                return Some(Flow::Continue);
            };
            list.select_best_match(&row.item.value);
        } else if !keys.matches(Action::Send, Some(name)) {
            let scope = key_data(key).is_some_and(|data| {
                frank_tui::keybindings::get_keybindings().matches(&data, "tui.input.tab")
            });
            let full_list = scope
                || [
                    Action::SessionToggleSort,
                    Action::SessionRename,
                    Action::SessionDelete,
                ]
                .into_iter()
                .any(|action| keys.matches(action, Some(name)));
            return full_list.then_some(Flow::Continue);
        }
        let on_open_chat = self
            .state
            .highlighted_path()
            .is_some_and(|(_, path)| chat.session_file() == Some(path));
        if on_open_chat {
            self.state.close_pick();
            self.state
                .push_notice("already on this session".to_owned());
            return Some(Flow::Continue);
        }
        let Some((pick, session)) = self.state.take_pick() else {
            return Some(Flow::Continue);
        };
        self.state.input.unpark();
        // The switch resets the input, so the draft joins the history and Up finds it.
        self.state.input.remember(self.prefs.input_history_limit);
        Some(Flow::Choose(pick, session))
    }
}

/// What the chat is doing, in the daemon's words. One the daemon does not hold runs nothing, so it is
/// idle; with no states at all the daemon did not answer, or the chat runs outside it.
fn state_word(states: &HashMap<String, SessionPhase>, id: &str) -> String {
    match states.get(id) {
        Some(SessionPhase::Idle | SessionPhase::Unloaded) => "idle".to_owned(),
        Some(state) => state.name().replace('_', " "),
        None if states.is_empty() => SessionPhase::Unknown.name().to_owned(),
        None => "idle".to_owned(),
    }
}
