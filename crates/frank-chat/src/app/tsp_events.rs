//! Tern events into the chat loop. The terminal's input pump keeps each complete TSP frame's `e` event in
//! `frank_tui::tsp_flow`, and writes a marker key into the key stream where an `edit` frame was. This file is the one
//! drain of that queue: `render` and `on_key` both call it, and it applies every kind of event, so no caller sees a
//! frame another caller already took. An `edit` splices the composer's draft, or the open ask's answer editor, where it
//! stands among the keys: its marker key, reaching `on_key`, applies it (`apply_tern_marker`). Until then the edit waits in
//! `tern_held`, with the events after it; a drain that is not a marker (`apply_tern_events`) applies the events before the
//! first waiting edit and no further. A `send`, or an `action` `send` from
//! the composer's Send button, sets `tern_submit`, so the idle loop takes the Enter a typed Enter takes. An `action`
//! whose `act` is `allow`, `once`, `deny` or `always` answers the open approval. A `select` on `dock.ask` picks that row
//! of the ask, and an `earlier` action scrolls to the top and asks `render` for the older page. A `focus` on the
//! composer `dock.ed`, a tap on the draft, takes the keys back from the side column, as a click outside it does.

use std::collections::VecDeque;

use frank_tui::tsp_flow::{self, TspEvent};
use frank_tui_chat::chat::panel::PanelMode;

use super::Ui;
use crate::state::approval_prompt::CardAction;

/// The composer's element id in the native surface: the `EDITOR_ID` of the `tsp_chat` example.
const COMPOSER_ID: &str = "dock.ed";

/// The ask picker's answer editor, and the option list whose rows a `select` names as `dock.ask.N`.
const ASK_EDITOR_ID: &str = "dock.ask.ed";
const ASK_LIST_ID: &str = "dock.ask";

impl Ui<'_> {
    /// Applies the Tern events kept since the last drain, in wire order, up to the first edit: an edit waits in
    /// `tern_held` for its marker key, and so does every event after it.
    pub(super) fn apply_tern_events(&mut self) {
        self.drain_tern(None);
    }

    /// Applies the edit that marker `tag` stands for, after the keys before it: every held event up to and including that
    /// edit, then the events after it up to the next edit, which waits for its own marker. Any edit before it in the queue
    /// is applied too, with the same `len` check. A tag no held edit carries applies nothing.
    pub(super) fn apply_tern_marker(&mut self, tag: u8) {
        self.drain_tern(Some(tag));
    }

    fn drain_tern(&mut self, marker: Option<u8>) {
        let mut queue: VecDeque<TspEvent> = std::mem::take(&mut self.tern_held);
        queue.extend(tsp_flow::take_events());
        if let Some(tag) = marker {
            let Some(at) = queue.iter().position(|event| {
                matches!(event, TspEvent::Edit { tag: Some(kept), .. } if *kept == tag)
            }) else {
                self.tern_held = queue;
                return;
            };
            for event in queue.drain(..=at) {
                self.tern_apply(event);
            }
        }
        while let Some(event) = queue.pop_front() {
            if matches!(event, TspEvent::Edit { .. }) {
                queue.push_front(event);
                break;
            }
            self.tern_apply(event);
        }
        self.tern_held = queue;
    }

    /// Applies one event. An edit goes in only when its field holds the `len` Tern measured: its offsets were measured on
    /// another text otherwise, so it is dropped.
    fn tern_apply(&mut self, event: TspEvent) {
        match event {
            TspEvent::Edit {
                id,
                from,
                to,
                text,
                cursor,
                len,
                ..
            } => {
                if self.tern_len_matches(&id, len) {
                    self.tern_splice(&id, from, to, &text, cursor);
                }
            }
            event => self.tern_event(event),
        }
    }

    /// Whether the field `id` holds `len` UTF-16 units, the length Tern measured for an edit of it.
    fn tern_len_matches(&self, id: &str, len: u64) -> bool {
        self.tern_field_text(id)
            .is_some_and(|text| text.encode_utf16().count() as u64 == len)
    }

    /// The text of the field `id` as Frank holds it, lines joined by `\n`. `None` when the field is not one Tern edits
    /// here: the ask editor is only one while it is open.
    fn tern_field_text(&self, id: &str) -> Option<String> {
        match id {
            COMPOSER_ID => Some(self.state.input.lines().join("\n")),
            ASK_EDITOR_ID => Some(self.state.ask.as_ref()?.editor.as_ref()?.lines().join("\n")),
            _ => None,
        }
    }

    /// Splices Tern's edit into the field `id`: UTF-16 `from..to` replaced by `text`, the caret at UTF-16 `cursor`.
    fn tern_splice(&mut self, id: &str, from: u64, to: u64, text: &str, cursor: Option<u64>) {
        let (from, to) = (from as usize, to as usize);
        let cursor = cursor.map(|cursor| cursor as usize);
        match id {
            COMPOSER_ID => {
                self.state.input.splice_utf16(from, to, text, cursor);
            }
            ASK_EDITOR_ID => {
                if let Some(editor) = self.state.ask_editor_mut() {
                    editor.splice_utf16(from, to, text, cursor);
                }
            }
            _ => {}
        }
    }

    /// Applies one event that is not an edit.
    fn tern_event(&mut self, event: TspEvent) {
        match event {
            TspEvent::Send { id, text } if id == COMPOSER_ID => {
                self.state.set_input_text(&text);
                self.tern_submit = true;
            }
            TspEvent::Action { id, act } if id == COMPOSER_ID && act == "send" => {
                self.tern_submit = true
            }
            TspEvent::Focus { id } if id == COMPOSER_ID => frank_sidebar::blur(),
            TspEvent::Action { act, .. } if act == "earlier" => {
                self.state.scroll.go_top();
                self.tern_earlier = true;
            }
            TspEvent::Action { act, .. } if act.starts_with("agent:") => {
                let Ok(index) = act["agent:".len()..].parse::<usize>() else {
                    return;
                };
                if let Some(lane) = self.agents_click(index) {
                    self.show_lane_in_panel(&lane);
                }
            }
            TspEvent::Action { act, .. } if act == "close" => {
                self.set_panel_mode(PanelMode::Closed);
            }
            TspEvent::Action { act, .. } => {
                if let Some(card) = CardAction::from_act(&act) {
                    self.state.answer_card(card);
                }
            }
            TspEvent::Select { id, item } if id == ASK_LIST_ID => {
                if let Some(row) = item
                    .strip_prefix("dock.ask.")
                    .and_then(|row| row.parse::<usize>().ok())
                {
                    self.state.tap_ask_row(row);
                }
            }
            TspEvent::Edit { .. } | TspEvent::Send { .. } | TspEvent::Select { .. } | TspEvent::Focus { .. } => {}
        }
    }
}
