use super::Flow;
use super::keys::typed_char;
use crate::keymap::Action;
use frank_types::Answer;
use ratatui::crossterm::event::KeyEvent;
impl super::Ui<'_> {
    /// Keys the open `ask` picker takes. Every key goes here while a picker is open. Quit still
    /// quits, and Interrupt at the list asks the loop to interrupt the turn.
    pub(super) fn ask_key(&mut self, key: &KeyEvent, id: Option<&str>) -> Flow {
        if self.prefs.keys.matches(Action::Quit, id) {
            return self.quit_flow();
        }
        let editing = self
            .state
            .ask
            .as_ref()
            .is_some_and(|prompt| prompt.editor.is_some());
        if editing {
            self.ask_editor_key(key, id);
            Flow::Continue
        } else {
            self.ask_list_key(key, id)
        }
    }

    /// Keys on the `ask` option list. Up and Down move the cursor, Enter picks, and Esc interrupts
    /// the turn. A preview card also takes the approve and deny keys, which are printable letters
    /// and so have no key id.
    fn ask_list_key(&mut self, key: &KeyEvent, id: Option<&str>) -> Flow {
        if let Some(verdict) = self.preview_verdict(key, id) {
            self.state.answer_ask(Answer {
                selected: vec![verdict.to_owned()],
                custom: None,
            });
            return Flow::Continue;
        }
        if self.prefs.keys.matches(Action::Interrupt, id) {
            return Flow::Interrupt;
        }
        if self.prefs.keys.matches(Action::Send, id) {
            self.state.pick_ask_row();
        } else if id == Some("up") {
            self.state.move_ask_cursor(false);
        } else if id == Some("down") {
            self.state.move_ask_cursor(true);
        } else if id
            .and_then(|name| Self::edit(&self.prefs.keys, &mut self.state.input, name))
            .is_some()
        {
        } else if typed_char(key) == Some(' ') && self.state.ask_is_multi() {
            self.state.pick_ask_row();
        } else if let Some(c) = typed_char(key)
            && !self.state.type_into_ask(c)
        {
            self.state.input.insert_char(c);
        }
        Flow::Continue
    }

    /// The answer an approve or deny key gives the open ask's preview card: `approved` or `rejected`.
    /// `None` when the open ask shows no preview or the key is neither. A printable y or n answers
    /// only while the chat box is empty: with a draft it is text. A key with an id (a chord) answers either way.
    fn preview_verdict(&self, key: &KeyEvent, id: Option<&str>) -> Option<&'static str> {
        let prompt = self.state.ask.as_ref()?;
        prompt.request.preview.as_ref()?;
        let draft_empty = self.state.input.lines().iter().all(String::is_empty);
        let data = crate::keys::key_data(key).filter(|_| draft_empty);
        let pressed = |action| {
            self.prefs.keys.matches(action, id)
                || self
                    .prefs
                    .keys
                    .matches_ignoring_case(action, data.as_deref())
        };
        if pressed(Action::ApprovalApprove) {
            Some("approved")
        } else if pressed(Action::ApprovalDeny) {
            Some("rejected")
        } else {
            None
        }
    }

    /// Keys in the `ask` custom-answer editor. Esc goes back to the list and Enter submits the text.
    fn ask_editor_key(&mut self, key: &KeyEvent, id: Option<&str>) {
        if self.prefs.keys.matches(Action::Interrupt, id) {
            if let Some(prompt) = self.state.ask.as_mut() {
                prompt.editor = None;
            }
            return;
        }
        if self.prefs.keys.matches(Action::Send, id) {
            self.state.submit_ask_text();
            return;
        }
        let Some(editor) = self
            .state
            .ask
            .as_mut()
            .and_then(|prompt| prompt.editor.as_mut())
        else {
            return;
        };
        if self.prefs.keys.matches(Action::Newline, id) {
            editor.insert_newline();
        } else if id
            .and_then(|name| Self::edit(&self.prefs.keys, editor, name))
            .is_some()
        {
        } else if let Some(c) = typed_char(key) {
            editor.insert_char(c);
        }
    }
}
