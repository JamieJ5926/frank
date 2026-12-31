use crate::add_provider_prompt::Outcome;
use crate::annotate::AnnotateFlow;
use crate::arrow_target::ArrowTarget;
use crate::bash;
use crate::child_nav::ChildOp;
use crate::cmd_model;
use crate::cmd_session;
use crate::cmd_studio::Outcome as StudioOutcome;
use crate::input::InputBuffer;
use crate::keymap::{Action, ChatKeys};
use crate::keys::{key_data, key_id};
use crate::remote::RemoteChat as Chat;
use crate::state::{ChatState, Clipboard, Overlay, Pick, digest, read_clipboard};
use std::time::{Duration, Instant};

use frank_rpc::port::CycleDirection;
use frank_sidebar::session_source::PanelAction;
use frank_tui::fx::FxSurface;
use frank_tui::tsp_flow;
use frank_tui::{TreeAction, clean, clean_line};
use frank_tui_chat::chat::vim::VimKey;
use frank_tui_chat::chat::Entry;
use frank_tui_chat::chat::note::note_card;
use frank_tui_chat::plan_review::PlanOutcome;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::task::{JoinError, JoinHandle};

use super::stall;
use super::hide_thinking::persist_hide_thinking;
mod keys_dequeue;
mod plan_key;
mod recent_chats;
use self::keys_dequeue::{Dequeued, dequeue_queued};
use self::plan_key::plan_key_of;
use super::popup_keys::popup_key;
use super::{Flow, Hold};
use crate::quit_confirm::{Guarded, Press};

impl super::Ui<'_> {
    /// Does not take the input: `on_key` owns it for the send, so the refused text stays editable.
    pub(super) fn refuse_bash(&mut self) -> bool {
        let typed = self.state.input.expanded();
        if bash::parse(typed.trim()).is_none() {
            return false;
        }
        let busy = self.state.texts().bash_busy_notice.clone(); self.state.push_status(busy);
        true
    }

    /// The notice a `!` line draws while `hold` holds the chat.
    pub(super) fn hold_refusal(&self, hold: Hold) -> String {
        let texts = self.state.texts();
        match hold {
            Hold::Reattaching => texts.reattach_bash_refused.clone(),
            Hold::Run | Hold::Compacting => texts.compaction_bash_refused.clone(),
        }
    }

    /// Does not take the input, as `refuse_bash` does: the hold's keys leave the typed line
    /// editable once it ends.
    pub(super) fn refuse_bash_compacting(&mut self, hold: Hold) -> bool {
        let typed = self.state.input.expanded();
        if bash::parse(typed.trim()).is_none() {
            return false;
        }
        let notice = self.hold_refusal(hold); self.push_refusal_row(notice);
        true
    }

    /// Pushes the refusal row unless the last row already says so, so repeated Enter presses do
    /// not stack. Also used after a compaction clears the rows above the refusal.
    pub(super) fn push_refusal_row(&mut self, notice: String) {
        let entry = Entry::Note(note_card("Command not run", &notice));
        if self.state.entries.last() != Some(&entry) {
            self.state.push_row_entry(entry);
        }
    }

    /// Drops this chat's queued messages from the daemon, then restores them into the input. A
    /// refused clear leaves them queued and the input alone, and the failure shows. Another
    /// client's messages stay. A clear the dequeue key began is waited out first, so none races it.
    pub(super) async fn dequeue(&mut self, chat: &Chat) -> Dequeued {
        if let Some(job) = self.state.clear_job.take() {
            return self.clear_landed(job.await);
        }
        dequeue_queued(&mut self.state, chat).await
    }

    /// Drops every ask the client holds on quit: the open picker, the queue, and requests not yet
    /// taken off the channel. Each dropped reply closes, so its tool reports the abort.
    pub(super) fn drop_asks(&mut self) {
        while self.asks.try_recv().is_ok() {}
        self.state.clear_asks();
    }

    /// The keys of an open approval: `y` or `Y` approves the held call, `n` or `N` and Esc deny it,
    /// and Enter does nothing, so it never sends the input box. Every other key falls through to the
    /// input, and every key does with no approval open.
    fn approval_key(&mut self, key: &KeyEvent, id: Option<&str>) -> Option<Flow> {
        self.state.approval_view()?;
        let draft_empty = self.state.input.lines().iter().all(String::is_empty);
        let data = key_data(key);
        if let Some(approved) =
            self.state
                .approval_answer(id, data.as_deref(), &self.prefs.keys, draft_empty)
        {
            self.state.answer_approval(approved);
            return Some(Flow::Continue);
        }
        self.prefs
            .keys
            .matches(Action::Send, id)
            .then_some(Flow::Continue)
    }

    /// The sidechat drawer's keys. `app.chat.sidechatFocus` toggles its focus and opens an empty drawer when none is
    /// shown. While focused, typed keys edit the draft; Enter asks it as an `/issue` side question,
    /// and `alt+l` logs it locally. Esc cancels a running side question, or else collapses the
    /// drawer. `None` leaves the key to the chat, which the root turn keeps when nothing is focused.
    async fn sidechat_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        id: Option<&str>,
    ) -> Option<Flow> {
        // A `/btw` card on screen hides the drawer, so the drawer's keys must not take the keyboard.
        if self.state.btw.as_ref().is_some_and(|card| !card.issue) {
            self.lose_drawer_focus();
            return None;
        }
        if self.prefs.keys.matches(Action::SidechatFocus, id) {
            if self.state.side.focus {
                self.lose_drawer_focus();
            } else {
                self.state.side.focus = true;
                frank_sidebar::blur();
                self.state.open_drawer();
            }
            return Some(Flow::Continue);
        }
        if !self.state.side.focus {
            // Unfocused, an idle chat's Enter on an empty input still writes an answered card (usage.md `/issue`).
            if self.prefs.keys.matches(Action::Send, id)
                && self.state.busy_elapsed().is_none()
                && self.state.input.lines().iter().all(String::is_empty)
                && self.state.open_btw_answer()
            {
                return Some(Flow::Continue);
            }
            return None;
        }
        // The slash popup takes its keys before the drawer does, as it does before the chat.
        if let Some(name) = id
            && let Some(flow) = self.state.with_popup_input(true, |state, buf| {
                popup_key(state, buf, &self.prefs.keys, &self.provider, name, true)
            })
            && !matches!(flow, Flow::Send)
        {
            return Some(flow);
        }
        if id == Some("tab") {
            // Tab with no drawer popup of its own open reopens the drawer's, as Tab in the
            // chat reopens the main popup below; it never reaches that path, which would
            // reopen (or foreign-guard against) the main buffer instead.
            self.state.with_popup_input(true, |state, buf| {
                state.reopen_overlay(buf, &self.provider, self.look.select_max_visible, true);
            });
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Interrupt, id) {
            if self.state.btw_running() {
                // The side question ends, and the root turn beside it keeps going.
                self.lose_drawer_focus();
                return Some(Flow::Interrupt);
            }
            self.lose_drawer_focus();
            self.state.close_btw();
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::SidechatLog, id) {
            let draft = self.state.side.draft.take();
            if !draft.is_empty() {
                self.state.side.logs.push(draft);
            }
            self.refresh_side_popup();
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Send, id) {
            if self.state.side.draft.lines().iter().all(|line| line.trim().is_empty()) {
                // An empty Enter writes an answered question into the transcript and closes its card.
                if self.state.open_btw_answer() {
                    self.state.side.draft.take();
                    self.lose_drawer_focus();
                }
            } else if !self.state.btw_running() {
                let question = self.state.side.draft.take();
                stall::set_key_sub("btw_start"); self.start_issue(chat, &question).await;
            }
            self.refresh_side_popup();
            return Some(Flow::Continue);
        }
        if key.code == KeyCode::Backspace {
            self.state.side.draft.backspace();
            self.refresh_side_popup();
            return Some(Flow::Continue);
        }
        if let Some(c) = typed_char(key) {
            self.state.side.draft.insert_char(c);
            self.refresh_side_popup();
            return Some(Flow::Continue);
        }
        None
    }

    /// The keys of the open `/add` flow: characters fill the current step, Enter submits
    /// it, Esc abandons the flow, and every other key is swallowed so none reaches the composer.
    /// The key step writes the keychain and file inline, then drops the flow once stored.
    fn add_provider_key(&mut self, key: &KeyEvent) -> Flow {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return Flow::Continue;
        }
        let Some(flow) = self.state.add_provider.as_mut() else {
            return Flow::Continue;
        };
        match key.code {
            KeyCode::Char(c) => flow.push_char(c),
            KeyCode::Backspace => flow.pop_char(),
            KeyCode::Esc => {
                flow.cancel();
                self.state.add_provider = None;
                self.state.push_notice("add-provider cancelled".to_owned());
            }
            KeyCode::Enter => match flow.submit() {
                Ok(Outcome::Next(status)) => self.state.push_notice(status),
                Ok(Outcome::Stored(result)) => {
                    self.state.add_provider = None;
                    self.state.push_notice(result);
                }
                Err(error) => self.state.push_error(error),
            },
            _ => {}
        }
        Flow::Continue
    }

    /// The dequeue key starts the clear beside the loop and reports the count when it lands
    /// (`clear_landed`). A steer or follow-up still waiting for its answer lands first, so its row
    /// is in the queue this press clears. An empty queue says so at once; a clear in flight
    /// ignores a second press.
    pub(super) async fn dequeue_with_notice(&mut self, chat: &Chat) {
        if self.state.clear_job.is_some() {
            return;
        }
        self.settle_queue_jobs(chat).await;
        let queued = self.state.own_queued();
        if queued.is_empty() {
            self.state.push_dequeue_notice(0);
            return;
        }
        self.state.clear_job = Some(chat.begin_clear_queued(queued));
        self.state.clear_notice = true;
    }

    /// Lands the clear-queue RPC: on success the messages go back into the input, and the count
    /// follows if asked; a refusal leaves them queued and shows the failure. Returns what it did.
    pub(super) fn clear_landed(
        &mut self,
        joined: Result<anyhow::Result<frank_rpc::protocol::QueuedTexts>, tokio::task::JoinError>,
    ) -> Dequeued {
        self.state.clear_job = None;
        match joined.map_err(anyhow::Error::from).and_then(|landed| landed) {
            Ok(dropped) => {
                let mut restored = 0;
                self.state.edit_draft(|state| {
                    let messages = state.take_dropped_queued(&dropped);
                    restored = messages.len();
                    state.put_back(messages, "\n\n");
                });
                if std::mem::take(&mut self.state.clear_notice) {
                    self.state.push_dequeue_notice(restored);
                }
                Dequeued::Restored
            }
            Err(error) => {
                self.state.clear_notice = false;
                self.state.push_error(format!("{error:#}"));
                Dequeued::Failed
            }
        }
    }

    /// The promote key with a follow-up queued. A key that is also the send key promotes only on an
    /// empty input, so with text typed it still sends.
    pub(super) fn promote_key(&self, id: Option<&str>) -> bool {
        let keys = &self.prefs.keys;
        keys.matches(Action::Promote, id)
            && !self.state.follow_up.is_empty()
            && !(keys.matches(Action::Send, id) && !self.state.input.expanded().is_empty())
    }

    /// Starts the page of older transcript when the view is at its top and the daemon holds messages
    /// before the ones drawn. The page starts where the drawn rows start, not where the mirror's
    /// window does, since a refresh moves it. The page replaces nothing: the notice counting the
    /// messages not loaded leads, and the page's rows go in front of the rest. Not while a child
    /// lane's transcript is drawn. The fetch runs beside the loop and lands on a later turn
    /// (`load_landed`); a scroll key joins it, and a page landing off the top is dropped.
    pub(super) fn start_load_earlier(&mut self, chat: &Chat) {
        let before = self.state.drawn_from();
        if before == 0
            || !self.state.scroll.at_top()
            || self.state.read_only_path().is_some()
            || self.state.load_job.is_some()
        {
            return;
        }
        self.state.load_job = Some(chat.begin_messages_before(before));
    }

    /// The older page ended: its rows go in front of the drawn ones, and a failed fetch shows as an
    /// error row.
    pub(super) fn load_landed(
        &mut self,
        chat: &Chat,
        joined: Result<crate::state::LoadPage, JoinError>,
    ) {
        self.state.load_job = None;
        // The view left the top while the page came in: its rows would move the view by the tail the
        // cap trims, so the page is dropped and the next press at the top fetches it again.
        if !self.state.scroll.at_top() {
            return;
        }
        match joined.map_err(anyhow::Error::from).and_then(|page| page) {
            Ok((messages, window)) => {
                self.state.prepend_history(
                    &messages,
                    &chat.history(),
                    window.first_index,
                    // Tern scrolls by itself and never tells Frank the view is back at the end, so the
                    // tail the cap would cut is never reloaded: keep every row while its surface is open.
                    if frank_tui::tsp::surface_open() {
                        0
                    } else {
                        self.prefs.transcript_keep_rows
                    },
                    window.round,
                );
            }
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }

    /// Whether a scroll key moves the transcript up, the moves that can reach its top.
    fn scrolls_up(&self, id: Option<&str>) -> bool {
        let keys = &self.prefs.keys;
        keys.matches(Action::ScrollPageUp, id) || keys.matches(Action::ScrollTop, id)
    }

    /// Counts one press of the quit key. Only the second inside `chat.quitConfirmMs` is `Quit`,
    /// in every key loop alike; a quit leaving a reply running in the daemon is noted at exit.
    pub(super) fn quit_flow(&mut self) -> Flow {
        let window = Duration::from_millis(self.prefs.quit_confirm_ms);
        let running = self.state.busy_elapsed().is_some();
        match self.quit.press(window, Instant::now(), running) {
            Press::Armed => Flow::Continue,
            Press::Quit => Flow::Quit,
            Press::QuitLeavingReply => {
                self.reply_kept.set(true);
                Flow::Quit
            }
        }
    }

    /// Counts one press of the interrupt key. While a reply or another cancellable run is going, only
    /// the second inside `chat.cancelConfirmMs` is `Interrupt`; the first shows the hint in the busy row.
    /// An idle chat, a running side question and a reattach have no reply to stop, so one press acts.
    fn interrupt_flow(&mut self) -> Flow {
        let window = Duration::from_millis(self.prefs.cancel_confirm_ms);
        if !self.state.stops_reply() || window.is_zero() {
            return Flow::Interrupt;
        }
        let now = Instant::now();
        if self.quit.confirms(Guarded::Cancel, window, now) {
            self.copy_flash = None;
            return Flow::Interrupt;
        }
        // The status row's timed line, which the loops already draw and drop at its end.
        self.copy_flash = Some((self.state.cancel_confirm_hint(), now + window));
        Flow::Continue
    }

    /// Closes the two-press window, and takes down the interrupt key's hint when that key armed it.
    fn disarm(&mut self) {
        if self.quit.waits_for(Guarded::Cancel, Instant::now()) {
            self.copy_flash = None;
        }
        self.quit.clear();
    }

    /// Applies one key press to the chat or the input, and says what the loop does next.
    pub(super) async fn on_key(&mut self, chat: &Chat, key: &KeyEvent) -> Flow {
        // A Tern edit's marker key applies the edit with the keys before it, and nothing else.
        if key.kind == KeyEventKind::Press
            && let Some(tag) = tsp_flow::marker_tag(key.code)
        {
            self.apply_tern_marker(tag);
            return Flow::Continue;
        }
        let pressed = key_id(key);
        let (asked, mut just_answered) = self.begin_key(key, pressed.as_deref());
        if let Some(flow) = self.overlay_key(chat, key).await {
            return flow;
        }
        if let Some(flow) = self.column_key(chat, key, pressed.as_deref(), &asked, &mut just_answered).await {
            return flow;
        }
        let id = key_id(key); let id = id.as_deref();
        if let Some(flow) = self.panel_focus_key(chat, id) {
            return flow;
        }
        if let Some(name) = id
            && let Some(flow) = self.settings_key(chat, name).await
        {
            return flow;
        }
        if let Some(flow) = self.selection_key(id) {
            return flow;
        }
        if let Some(flow) = self.prompt_key(chat, key, id).await {
            return flow;
        }
        if let Some(flow) = self.clipboard_key(id) {
            return flow;
        }
        if let Some(flow) = self.tree_prompt_key(id) {
            return flow;
        }
        // The Agents cancel key runs before the chat's view openers: with the column focused it is the
        // column's own key, and a chord it shares with a chat action (alt+q for recent chats) is its.
        if let Some(flow) = self.cancel_or_undo_key(chat, key, id, asked, &mut just_answered).await {
            return flow;
        }
        if let Some(flow) = self.open_view_key(chat, id).await {
            return flow;
        }
        if let Some(flow) = self.draft_key(key, id) {
            return flow;
        }
        if let Some(flow) = self.panel_tab_key(chat, key, id) {
            return flow;
        }
        if let Some(flow) = self.child_key(chat, id) {
            return flow;
        }
        if let Some(flow) = self.tab_key(chat, id) {
            return flow;
        }
        if self.prefs.keys.matches(Action::Quit, id) {
            return self.quit_flow();
        }
        if let Some(flow) = self.model_key(chat, id) {
            return flow;
        }
        if id == Some("tab") {
            self.state.with_popup_input(false, |state, buf| {
                state.reopen_overlay(buf, &self.provider, self.look.select_max_visible, false);
            });
            return Flow::Continue;
        }
        if let Some(flow) = self.reply_key(id) {
            return flow;
        }
        self.transcript_key(key, id)
    }

    /// The resets every key runs before the chain: the jump clear (not on Enter), the Tern events,
    /// the input history limit, the disarm of a closed window, and the pending cancel ask and panel
    /// answer the key takes. Returns those two, which the later tests read.
    fn begin_key(
        &mut self,
        key: &KeyEvent,
        pressed: Option<&str>,
    ) -> (Option<String>, Option<(String, JoinHandle<bool>)>) {
        if key.code != ratatui::crossterm::event::KeyCode::Enter {
            self.state.jump_clear();
        }
        self.apply_tern_events(); self.state.input_history_limit = self.prefs.input_history_limit;
        // Any key but the one that armed the window closes it.
        let keeps = if self.quit.waits_for(Guarded::Cancel, Instant::now()) {
            Action::Interrupt
        } else {
            Action::Quit
        };
        if !self.prefs.keys.matches(keeps, pressed) {
            self.disarm();
        }
        // Every key drops a pending cancel ask, so a confirm never outlives its row.
        let asked = self.cancel_pending.take();
        if asked.is_some() {
            frank_sidebar::set_cancel_ask(None);
        }
        // Every key takes the last panel answer's item too, so only the very next key can undo that answer.
        let just_answered = super::panel::take_answered(key);
        (asked, just_answered)
    }

    /// The keys of an open overlay: the `/add` flow, then the Pick, Tree, Home, PlanReview, Studio
    /// and Annotate views. Each takes its keys while open; `None` leaves the key to the chat.
    async fn overlay_key(&mut self, chat: &Chat, key: &KeyEvent) -> Option<Flow> {
        if self.state.add_provider.is_some() {
            return Some(self.add_provider_key(key));
        }
        if matches!(self.state.overlay, Overlay::Pick { .. }) {
            return Some(self.pick_key(chat, key).await);
        }
        if matches!(self.state.overlay, Overlay::Tree { .. }) {
            return Some(self.tree_key(key));
        }
        if matches!(self.state.overlay, Overlay::Home(_)) {
            return Some(self.home_key(chat, key).await);
        }
        if matches!(self.state.overlay, Overlay::PlanReview(_)) {
            return Some(self.plan_key(key));
        }
        if matches!(self.state.overlay, Overlay::Studio(_)) {
            return Some(self.studio_key(chat, key));
        }
        if matches!(self.state.overlay, Overlay::Annotate(_)) {
            return Some(self.annotate_key(key));
        }
        None
    }

    /// Whether the side panel's column is drawn: the layout leaves it a non-empty rect. A popup card
    /// the layout hid (an approval row left it no body rows) is not drawn.
    pub(super) fn column_painted(&self) -> bool {
        self.panel_rect
            .and_then(|drawn| drawn.1)
            .is_some_and(|rect| !rect.is_empty())
    }

    /// The keys of the chat's column: the split control, the lane view, the inbox reply, the focused
    /// column's keys and the panel arrows. `None` leaves the key to the chat.
    async fn column_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        pressed: Option<&str>,
        asked: &Option<String>,
        just_answered: &mut Option<(String, JoinHandle<bool>)>,
    ) -> Option<Flow> {
        // A popup card the layout hid (an approval row left it no body rows) is not drawn, so
        // its focus must not swallow the chat's keys, the approval's y and n among them.
        let column_painted = self.column_painted();
        let column_hidden = self.column_hidden_by_ask() || !column_painted;
        if !column_hidden && self.agents_chat_split_control(chat, key, pressed) {
            return Some(Flow::Continue);
        }
        // The lane view keeps its Esc and alt+j/k under an open ask picker (94d641c9aaf), so it
        // is gated only on the column being drawn, not on `column_hidden`.
        if column_painted && self.lane_view_key(key) {
            return Some(frank_sidebar::lane_detail::take_edit()
                .map_or(Flow::Continue, Flow::LaneEditor));
        }
        if !column_hidden && self.inbox_reply_key(key) {
            return Some(Flow::Continue);
        }
        // Old Frank's panel focus (run_loop_events.rs, panel_nav.rs): while the column has focus,
        // plain keys drive it and Esc hands focus back to the input. A key the settings bind to a
        // panel action drives the column as that action's old Frank key, so a rebound key walks it.
        // Only a painted column takes keys: not the HUD, and not a popup the layout hid. An open ask
        // picker takes the keys whatever the column shows or has focused.
        if !column_hidden
            && frank_sidebar::focused()
            && super::panel::paints_rows(self.state.sidebar.mode)
            && let Some(flow) = self.focused_column_key(chat, key, asked, just_answered).await
        {
            return Some(flow);
        }
        if !column_hidden && let Some(flow) = self.panel_arrow_key(key) {
            return Some(flow);
        }
        None
    }

    /// The focused column's keys before its own: an open text field (the Devices filter line, a Config
    /// page filter or edit), the Config cursor keys and Esc. A plain key then goes to the column; a
    /// ctrl, alt or super chord falls through to the chat.
    async fn focused_column_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        asked: &Option<String>,
        just_answered: &mut Option<(String, JoinHandle<bool>)>,
    ) -> Option<Flow> {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        // An open text field (the Devices filter line, a Config page filter or edit, either design) takes
        // its keys while the column has focus, before the column's own.
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        let filter = typed_char(key).is_some() || matches!(key.code, KeyCode::Backspace | KeyCode::Esc | KeyCode::Enter);
        if self.config_page() && plain && filter && let Some(flow) = self.panel_key(chat, key_id(key).as_deref(), typed_char(key)) {
            return Some(flow);
        }
        if plain && filter && frank_sidebar::text_field_key(key.code) {
            return Some(Flow::Continue);
        }
        // Its cursor keys (j, k, arrows, page keys, Home, End) move the cursor; the column only scrolls.
        if self.config_page()
            && key_id(key)
                .or_else(|| typed_char(key).map(String::from))
                .as_deref()
                .is_some_and(|name| self.config_page_key(name))
        {
            return Some(Flow::Continue);
        }
        if key.code == KeyCode::Esc {
            // A child transcript Enter opened pops one level first, so one Esc returns to the
            // parent child or to the chat, and only a chat with no child open hands focus back.
            if self.child_op(chat, ChildOp::Back) {
                return Some(Flow::Continue);
            }
            if !frank_sidebar::inbox_reading_view() {
                frank_sidebar::blur();
                return Some(Flow::Continue);
            }
        }
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return Some(self.plain_column_key(chat, key, asked, just_answered).await);
        }
        None
    }

    /// The unmodified keys of a focused column: the Agents cancel key, the column's own letters and
    /// digits, then the column's handler. Always takes the key.
    async fn plain_column_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        asked: &Option<String>,
        just_answered: &mut Option<(String, JoinHandle<bool>)>,
    ) -> Flow {
        // The Agents cancel key is the column's own key here, so it runs before the column takes the letter.
        if let Some(flow) = self.agent_cancel_key(chat, key_id(key).as_deref(), typed_char(key), asked.clone()).await {
            return flow;
        }
        // A `w` or digit typed into the Roles picker or a field edit is text, not a column key.
        let roles_typing = self.state.sidebar.selected_id() == frank_settings::panel::PanelTab::Models.id()
            && (frank_sidebar::models_roles_view::picking()
                || frank_sidebar::models_roles_view::editing());
        // Old Frank checked the bare `w` before its tab handlers (run_loop_events.rs:587). The redesign
        // Usage tab takes `w` itself, so there it falls through to the column.
        if key.code == KeyCode::Char('w')
            && !roles_typing
            && !(frank_sidebar::is_redesign() && frank_sidebar::active_tab().eq_ignore_ascii_case("usage"))
        {
            self.state.sidebar.toggle_wide();
            return Flow::Continue;
        }
        if key.code == KeyCode::Enter && (self.state.jump_enter(self.look.redesign) || self.agent_enter()) {
            return Flow::Continue;
        }
        if key.code == KeyCode::Char('t') && self.agent_tile() {
            return Flow::Continue;
        }
        if key.code == KeyCode::Char(' ')
            && self.state.input.lines().iter().all(String::is_empty)
            && frank_sidebar::active_tab().eq_ignore_ascii_case("settings")
            && self.settings_toggle(chat)
        {
            return Flow::Continue;
        }
        if let KeyCode::Char(c) = key.code
            && self.inbox_column_digit(c)
        {
            return Flow::Continue;
        }
        if key.code == KeyCode::Char('u')
            && key.modifiers == KeyModifiers::NONE
            && self.inbox_column_undo(just_answered)
        {
            return Flow::Continue;
        }
        if key.code == KeyCode::Char('q')
            && key.modifiers == KeyModifiers::NONE
            && self.inbox_column_quote()
        {
            return Flow::Continue;
        }
        let code =
            panel_column_code(&self.prefs.keys, key_id(key).as_deref()).unwrap_or(key.code);
        let before = frank_sidebar::active();
        if roles_typing && matches!(code, KeyCode::Char('w' | '1'..='9')) {
            frank_sidebar::models_roles_view::handle_key(code);
        } else {
            frank_sidebar::key(code);
        }
        super::panel::roles_overview::role_overview_cursor(&self.models.roles);
        // A strip key that moved the tab syncs the selection now, as a strip click does, so a quiet
        // chat publishes the new tab's rows on the next tick.
        if frank_sidebar::active() != before {
            self.sync_sidebar_selection();
        }
        self.apply_role_model_save(chat);
        if let Some(flow) = self.sidebar_session(chat) {
            return flow;
        }
        Flow::Continue
    }

    /// Old Frank's panel arrows (layout_keys.rs, `panel_arrow`): with the target on the panel,
    /// plain arrows drive the column whatever the focus. The caller holds the `!column_hidden` test.
    fn panel_arrow_key(&mut self, key: &KeyEvent) -> Option<Flow> {
        if self.state.sidebar.arrows == ArrowTarget::Panel
            && super::panel::paints_rows(self.state.sidebar.mode)
            && key.modifiers.is_empty()
            && matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
            )
            // Config's Up and Down move its cursor, which the column's own handler does not hold.
            && (self.config_page() && key_id(key).as_deref().is_some_and(|name| self.config_page_key(name))
                || frank_sidebar::key(key.code))
        {
            super::panel::roles_overview::role_overview_cursor(&self.models.roles);
            return Some(Flow::Continue);
        }
        None
    }

    /// The keys that move the panel's width, the arrow target, the panel and input focus, and the theme.
    fn panel_focus_key(&mut self, chat: &Chat, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::PanelWideToggle, id) {
            self.state.sidebar.toggle_wide();
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::ThemeToggle, id) {
            self.toggle_light_dark(chat);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::PanelArrows, id) {
            let next = self.state.sidebar.arrows.toggle();
            self.state.sidebar.arrows = next;
            self.state.push_notice(next.status().to_owned());
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::PanelFocusPrevTab, id) {
            frank_sidebar::focus();
            frank_sidebar::key(KeyCode::BackTab);
            // The strip moved: read the painted built-in tab into the selection and make the panel due, so the
            // tab gets its rows now rather than at the next event.
            self.sync_sidebar_selection();
            self.panel_shown = None;
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::PanelFocus, id) {
            frank_sidebar::focus();
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::InputFocus, id) {
            // Old Frank's `set_focus(.., ChatFocus::Input)`: v2's input holds the keys whenever the
            // column does not, so this is the column giving them back.
            frank_sidebar::blur();
            return Some(Flow::Continue);
        }
        None
    }

    /// The selection's keys: CopySelection copies it, and Interrupt clears it. Interrupt falls through.
    fn selection_key(&mut self, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::CopySelection, id) && self.state.selection.is_some() {
            self.copy_selection();
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Interrupt, id) {
            self.state.selection = None;
        }
        None
    }

    /// The keys of an open ask, approval or sidechat drawer, in that order.
    async fn prompt_key(&mut self, chat: &Chat, key: &KeyEvent, id: Option<&str>) -> Option<Flow> {
        if self.state.ask.is_some() {
            // Interrupt at the picker's list stops the reply that asked.
            return Some(match self.ask_key(key, id) {
                Flow::Interrupt => self.interrupt_flow(),
                flow => flow,
            });
        }
        if let Some(flow) = self.approval_key(key, id) {
            // An approval that opened after the first press took this one.
            self.disarm();
            return Some(flow);
        }
        if let Some(flow) = self.sidechat_key(chat, key, id).await {
            return Some(flow);
        }
        None
    }

    /// The literal ctrl+v and alt+v, which paste the clipboard into the draft.
    fn clipboard_key(&mut self, id: Option<&str>) -> Option<Flow> {
        if matches!(id, Some("ctrl+v" | "alt+v")) {
            // The split tree bypasses the lane composer but does not paste into the root draft.
            if frank_sidebar::focused()
                && super::panel::paints_rows(self.state.sidebar.mode)
                && frank_sidebar::lane_detail::agents_tree_focused()
            {
                return Some(Flow::Continue);
            }
            self.start_clipboard_paste();
            return Some(Flow::Continue);
        }
        None
    }

    /// Interrupt backs out of a pending tree prompt: a custom summary returns to its choices
    /// (`TreeBack`), and a label returns to the tree (`TreeLabelBack`).
    fn tree_prompt_key(&mut self, id: Option<&str>) -> Option<Flow> {
        if self.state.tree_custom_pending() && self.prefs.keys.matches(Action::Interrupt, id) {
            return Some(Flow::TreeBack);
        }
        if self.state.tree_label_pending() && self.prefs.keys.matches(Action::Interrupt, id) {
            return Some(Flow::TreeLabelBack);
        }
        None
    }

    /// The keys that open a view: history search, Home, Sessions and recent chats.
    async fn open_view_key(&mut self, chat: &Chat, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::HistorySearch, id) {
            self.state.open_history_search(self.look.picker_max_visible);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Home, id) {
            self.open_home(chat);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Sessions, id) {
            // What `/resume` runs; the picker borrows the input, so the draft waits aside.
            self.state.park_draft();
            cmd_session::resume(chat, &mut self.state, self.look.picker_max_visible).await;
            self.sync_model_view(chat);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::RecentChats, id) {
            stall::set_key_sub("recent_chats");
            self.open_recent_chats(chat).await;
            return Some(Flow::Continue);
        }
        None
    }

    /// The draft's keys: the slash popup, Quit on a non-empty draft (which clears it), then vim.
    fn draft_key(&mut self, key: &KeyEvent, id: Option<&str>) -> Option<Flow> {
        if let Some(flow) = id.and_then(|name| {
            self.state.with_popup_input(false, |state, buf| {
                popup_key(state, buf, &self.prefs.keys, &self.provider, name, false)
            })
        }) {
            return Some(flow);
        }
        if self.prefs.keys.matches(Action::Quit, id) && !self.state.input.expanded().is_empty() {
            self.state.input.remember(self.prefs.input_history_limit);
            self.state.input.take();
            self.refresh_popup(true);
            let window = Duration::from_millis(self.prefs.quit_confirm_ms);
            self.quit.arm(window, Instant::now());
            return Some(Flow::Continue);
        }
        if let Some(flow) = self.vim_key(key) {
            return Some(flow);
        }
        None
    }

    /// The Agents cancel key, then the strip-mode inbox undo.
    async fn cancel_or_undo_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        id: Option<&str>,
        asked: Option<String>,
        just_answered: &mut Option<(String, JoinHandle<bool>)>,
    ) -> Option<Flow> {
        // Named only on the cancel key itself: `agent_cancel_key` declines every other key,
        // and a stall line for those must not read cancel_lane.
        let cancel_key = self.prefs.keys.matches(Action::AgentCancel, id)
            || typed_char(key).is_some_and(|c| {
                let mut buf = [0u8; 4];
                self.prefs
                    .keys
                    .matches(Action::AgentCancel, Some(c.encode_utf8(&mut buf)))
            });
        if cancel_key { stall::set_key_sub("cancel_lane"); }
        if let Some(flow) = self.agent_cancel_key(chat, id, typed_char(key), asked).await {
            return Some(flow);
        }
        if self.inbox_strip_undo(just_answered) {
            return Some(Flow::Continue);
        }
        None
    }

    /// The panel's keys, then the text tab's. A key that moved the strip lights the tab it landed on.
    fn panel_tab_key(&mut self, chat: &Chat, key: &KeyEvent, id: Option<&str>) -> Option<Flow> {
        let tab = self.state.sidebar.selected();
        let panel_flow = self.panel_key(chat, id, typed_char(key)).or_else(|| {
            text_tab_key(
                &mut self.state,
                &self.prefs.keys,
                key,
                id,
                &self.limits.hud_tabs,
            )
        });
        if let Some(flow) = panel_flow {
            // The flash is started here, not in `panel_key`, so the whole hook sits in one place:
            // a key that moved the strip lights the tab it landed on.
            if self.state.sidebar.selected() != tab {
                let landed = self.state.sidebar.selected();
                self.state
                    .sidebar
                    .fx_trigger(FxSurface::TabSwitch, Some(landed));
            }
            return Some(flow);
        }
        None
    }

    /// The child-lane keys: list, next, previous and back.
    fn child_key(&mut self, chat: &Chat, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::ChildList, id) {
            self.child_op(chat, ChildOp::List);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::ChildNext, id) {
            self.child_op(chat, ChildOp::Next);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::ChildPrev, id) {
            self.child_op(chat, ChildOp::Prev);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::ChildBack, id) {
            self.child_op(chat, ChildOp::Back);
            return Some(Flow::Continue);
        }
        None
    }

    /// The tab keys: Tab1 to Tab9 select a tab, and TabPrev and TabNext step through them.
    fn tab_key(&mut self, chat: &Chat, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::Tab1, id) {
            self.tab_select(chat, 0);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab2, id) {
            self.tab_select(chat, 1);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab3, id) {
            self.tab_select(chat, 2);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab4, id) {
            self.tab_select(chat, 3);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab5, id) {
            self.tab_select(chat, 4);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab6, id) {
            self.tab_select(chat, 5);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab7, id) {
            self.tab_select(chat, 6);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab8, id) {
            self.tab_select(chat, 7);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::Tab9, id) {
            self.tab_select(chat, 8);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::TabPrev, id) {
            self.tab_step(chat, -1);
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::TabNext, id) {
            self.tab_step(chat, 1);
            return Some(Flow::Continue);
        }
        None
    }

    /// The thinking and model keys: cycle the thinking level, cycle the model either way, and toggle
    /// the thinking blocks. A cycle starts only when none is in flight.
    fn model_key(&mut self, chat: &Chat, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::CycleThinking, id) {
            if self.state.thinking_job.is_none() {
                self.state.thinking_job = Some(chat.begin_cycle_thinking_level());
            }
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::CycleModelForward, id) {
            if self.state.model_job.is_none() {
                self.state.model_job = Some(chat.begin_cycle_model(CycleDirection::Forward));
            }
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::CycleModelBackward, id) {
            if self.state.model_job.is_none() {
                self.state.model_job = Some(chat.begin_cycle_model(CycleDirection::Backward));
            }
            return Some(Flow::Continue);
        }
        if self.prefs.keys.matches(Action::ToggleThinking, id) {
            self.toggle_thinking(chat);
            return Some(Flow::Continue);
        }
        None
    }

    /// The keys that send, queue or edit the input, and Interrupt, which counts its own presses.
    fn reply_key(&mut self, id: Option<&str>) -> Option<Flow> {
        if self.prefs.keys.matches(Action::Interrupt, id) {
            return Some(self.interrupt_flow());
        }
        if self.promote_key(id) {
            return Some(Flow::Promote);
        }
        if self.prefs.keys.matches(Action::Send, id) {
            return Some(Flow::Send);
        }
        if self.prefs.keys.matches(Action::FollowUp, id) {
            return Some(Flow::FollowUp);
        }
        if self.prefs.keys.matches(Action::Steer, id) {
            return Some(Flow::Steer);
        }
        if self.prefs.keys.matches(Action::Dequeue, id) {
            return Some(Flow::Dequeue);
        }
        if self.prefs.keys.matches(Action::Editor, id)
            && !self.state.tree_custom_pending()
            && !self.state.tree_label_pending()
        {
            return Some(Flow::Editor);
        }
        None
    }

    /// The transcript's keys, the last of the chain: ctrl+home goes to a reply scrolled above the
    /// view, then the view's own scroll, history, expand and edit keys.
    fn transcript_key(&mut self, key: &KeyEvent, id: Option<&str>) -> Flow {
        // ctrl+home goes to a reply scrolled above the view before it goes to the first row.
        if self.prefs.keys.matches(Action::ScrollTop, id)
            && let Some((_, answer)) = self.viewport.as_ref().and_then(|view| view.answer)
            && let Some(&top) = self.viewport.as_ref().and_then(|view| view.tops.get(answer))
        {
            self.state.scroll.set_offset(top);
            // The jump spends the cue: a second press in the same input batch goes to the first row.
            if let Some(view) = self.viewport.as_mut() {
                view.answer = None;
            }
            return Flow::Continue;
        }
        let was_top = self.state.scroll.at_top();
        match view_key(&mut self.state, &self.prefs.keys, key) {
            Some(ViewKey::Scrolled) => {
                if was_top && self.scrolls_up(id) {
                    return Flow::LoadEarlier;
                }
            }
            Some(ViewKey::Edited(changed)) => self.refresh_popup(changed),
            Some(ViewKey::Moved) | None => {}
        }
        Flow::Continue
    }

    /// The `app.thinking.toggle` key: flips the thinking-block visibility now, and writes
    /// `chat.hideThinkingBlock` to the global settings file, so a later run starts the same way
    /// unless a project settings file sets it.
    fn toggle_thinking(&mut self, chat: &Chat) {
        self.prefs.hide_thinking_block = !self.prefs.hide_thinking_block;
        let hidden = self.prefs.hide_thinking_block;
        self.look.hide_thinking = hidden;
        let notice = cmd_model::thinking_blocks_notice(hidden, self.state.texts());
        self.state.push_status(notice);
        if let Err(error) = persist_hide_thinking(chat, hidden) {
            self.state.push_warning(format!("{error:#}"));
        }
    }

    /// Acts on what the Sessions tab queued for the chat; a row's session switches as a picker choice does.
    /// The id goes through the picker's own lookup, so a deleted session is reported and nothing switches.
    fn sidebar_session(&mut self, chat: &Chat) -> Option<Flow> {
        match frank_sidebar::session_source::take_panel_action()? {
            PanelAction::OpenSession { id, path } => {
                if self.switching.is_some() {
                    return None;
                }
                if chat.session_file().as_deref() == Some(path.as_path()) {
                    self.state.push_notice("already on this session".to_owned());
                    return None;
                }
                return Some(Flow::Choose(Pick::Session, id));
            }
            PanelAction::Notice { message } => self.state.push_notice(message),
        }
        None
    }

    /// Keys an open picker takes: up and down move, the send key picks, the interrupt and quit keys
    /// close it and clear the input; other keys edit it as pi's search `Input` does, then rows follow.
    async fn pick_key(&mut self, chat: &Chat, key: &KeyEvent) -> Flow {
        let id = key_id(key);
        let name = id.as_deref().unwrap_or_default();
        if let Some(flow) = self.recent_chats_key(chat, key, name) {
            return flow;
        }
        if let Some(flow) = self.session_pick_prompt_key(chat, name).await {
            return flow;
        }
        if let Some(flow) = self.pick_close_key(name) {
            return flow;
        }
        if let Some(flow) = self.pick_choose_key(name) {
            return flow;
        }
        if let Some(flow) = self.session_pick_action_key(chat, key, name).await {
            return flow;
        }
        if let Some(flow) = self.pick_move_key(chat, name) {
            return flow;
        }
        self.pick_search_key(chat, key, name)
    }

    /// Answers the open session picker's pending rename or armed delete with the next key.
    async fn session_pick_prompt_key(&mut self, chat: &Chat, name: &str) -> Option<Flow> {
        if self.state.session_pick_open() {
            // A rename or an armed delete is answered by the next key. Esc leaves the rename or the
            // armed delete alone; Enter and delete act on it; other keys leave it and act as usual.
            self.state.take_pick_notice();
            let max = self.look.picker_max_visible;
            let escape = self.prefs.keys.matches(Action::Interrupt, Some(name));
            let enter = self.prefs.keys.matches(Action::Send, Some(name));
            let delete = self.prefs.keys.matches(Action::SessionDelete, Some(name));
            if self.state.session_pick.rename.is_some() {
                if escape {
                    cmd_session::cancel_rename(&mut self.state, max);
                    stall::set_key_sub("session_search"); self.start_session_search(chat);
                    return Some(Flow::Continue);
                }
                if enter { stall::set_key_sub("commit_rename");
                    self.state.session_pick.rename_job = cmd_session::commit_rename(chat, &mut self.state, max).await;
                    return Some(Flow::Continue);
                }
            }
            if self.state.session_pick.armed_delete.is_some() {
                if escape {
                    self.state.session_pick.armed_delete = None;
                    self.state.refresh_session_hint();
                    return Some(Flow::Continue);
                }
                if enter || delete {
                    if self.state.session_pick.delete_job.is_none() {
                        self.state.session_pick.delete_job = cmd_session::delete_press(chat, &mut self.state);
                    }
                    return Some(Flow::Continue);
                }
                self.state.session_pick.armed_delete = None;
                self.state.refresh_session_hint();
            }
        }
        None
    }

    /// Interrupt and quit close the open picker (see `pick_key`).
    fn pick_close_key(&mut self, name: &str) -> Option<Flow> {
        if self.prefs.keys.matches(Action::Interrupt, Some(name))
            || self.prefs.keys.matches(Action::Quit, Some(name))
        {
            let branch = matches!(
                self.state.overlay,
                Overlay::Pick {
                    kind: Pick::BranchSummary,
                    ..
                }
            );
            let interrupt = self.prefs.keys.matches(Action::Interrupt, Some(name));
            let theme = matches!(
                self.state.overlay,
                Overlay::Pick {
                    kind: Pick::Theme,
                    ..
                }
            );
            if matches!(
                self.state.overlay,
                Overlay::Pick {
                    kind: Pick::History,
                    ..
                }
            ) {
                self.state.close_pick();
                self.refresh_popup(true);
                return Some(Flow::Continue);
            }
            // Only the `frank -r` picker is the open that waits on a digest; Enter never reaches here.
            let session_pick = matches!(
                self.state.overlay,
                Overlay::Pick {
                    kind: Pick::Session,
                    ..
                }
            );
            // A dismissed `/catchup` picker never chose, so the view it saved comes back off.
            let catchup = matches!(
                self.state.overlay,
                Overlay::Pick {
                    kind: Pick::Catchup,
                    ..
                }
            );
            self.state.close_pick();
            if catchup {
                self.state.catchup_return.pop();
            }
            if session_pick {
                digest::draw_pending(&mut self.state);
            }
            if branch {
                self.state.tree_move = None;
                return Some(if interrupt {
                    Flow::TreeBrowse
                } else {
                    Flow::Continue
                });
            }
            return Some(if theme {
                Flow::RestoreTheme
            } else {
                Flow::Continue
            });
        }
        None
    }

    /// The send key picks the highlighted row; the save-default key saves a model or thinking pick.
    fn pick_choose_key(&mut self, name: &str) -> Option<Flow> {
        if self.prefs.keys.matches(Action::Send, Some(name)) {
            return Some(match self.state.take_pick() {
                Some((Pick::History, index)) => {
                    self.state.choose_history(&index);
                    self.refresh_popup(true);
                    Flow::Continue
                }
                Some((pick, value)) => {
                    if matches!(pick, Pick::Fork | Pick::Session) {
                        self.state.input.unpark();
                    }
                    Flow::Choose(pick, value)
                }
                None => Flow::Continue,
            });
        }
        if self.prefs.keys.matches(Action::PickSaveDefault, Some(name))
            && matches!(
                self.state.overlay,
                Overlay::Pick {
                    kind: Pick::Model | Pick::Thinking,
                    ..
                }
            )
        {
            return Some(match self.state.take_pick() {
                Some((pick, value)) => Flow::SaveDefault(pick, value),
                None => Flow::Continue,
            });
        }
        None
    }

    /// The session picker's own keys: sort, rename, delete, new tab, preview and scope.
    async fn session_pick_action_key(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        name: &str,
    ) -> Option<Flow> {
        if matches!(
            self.state.overlay,
            Overlay::Pick {
                kind: Pick::Session,
                ..
            }
        ) {
            if self.prefs.keys.matches(Action::SessionToggleSort, Some(name)) {
                stall::set_key_sub("toggle_sort"); cmd_session::toggle_sort(chat, &mut self.state, self.look.picker_max_visible).await;
                return Some(Flow::Continue);
            }
            if self.prefs.keys.matches(Action::SessionRename, Some(name)) {
                cmd_session::start_rename(&mut self.state, self.look.picker_max_visible);
                return Some(Flow::Continue);
            }
            if self.state.session_pick.rename.is_none()
                && self.prefs.keys.matches(Action::SessionDelete, Some(name))
            {
                if self.state.session_pick.delete_job.is_none() {
                    self.state.session_pick.delete_job = cmd_session::delete_press(chat, &mut self.state);
                } else {
                    self.state.refresh_session_hint();
                }
                return Some(Flow::Continue);
            }
            if self.prefs.keys.matches(Action::SessionNewTab, Some(name)) {
                if let Some(id) = self.state.highlighted_session().map(|row| row.value.clone()) {
                    crate::commands::tab::open_session_tab(&mut self.state, &self.prefs.new_tab_command, &id);
                }
                return Some(Flow::Continue);
            }
            if self.prefs.keys.matches(Action::SessionTogglePreview, Some(name)) {
                let job = cmd_session::toggle_preview(chat, &mut self.state);
                if self.state.session_pick.preview_job.is_none() {
                    self.state.session_pick.preview_job = job;
                }
                return Some(Flow::Continue);
            }
            let kb = frank_tui::keybindings::get_keybindings();
            if key_data(key).is_some_and(|data| kb.matches(&data, "tui.input.tab")) {
                stall::set_key_sub("toggle_scope");
                cmd_session::toggle_scope(chat, &mut self.state, self.look.picker_max_visible).await;
                stall::set_key_sub("session_search"); self.start_session_search(chat);
                return Some(Flow::Continue);
            }
        }
        None
    }

    /// Up and down move the open picker's highlight and refresh its preview.
    fn pick_move_key(&mut self, chat: &Chat, name: &str) -> Option<Flow> {
        if matches!(name, "up" | "down")
            || (self.state.session_pick_open() && matches!(name, "pageUp" | "pageDown"))
        {
            if let Overlay::Pick { list, .. } = &mut self.state.overlay {
                match name {
                    "up" => list.move_up(),
                    "down" => list.move_down(),
                    "pageUp" => list.move_page(false, self.look.picker_max_visible),
                    _ => list.move_page(true, self.look.picker_max_visible),
                }
            }
            if self.state.session_pick_open() {
                self.state.refresh_session_hint();
                self.start_preview(chat);
            }
            return Some(self.theme_preview());
        }
        None
    }

    /// Other keys edit the open picker's search input, then its rows follow.
    fn pick_search_key(&mut self, chat: &Chat, key: &KeyEvent, name: &str) -> Flow {
        let edited = if Self::edit(&self.prefs.keys, &mut self.state.input, name).is_some() {
            true
        } else if let Some(c) = typed_char(key) {
            self.state.input.insert_char(c);
            true
        } else {
            false
        };
        if edited {
            self.state.sync_pick(self.look.picker_max_visible);
            stall::set_key_sub("session_search"); self.start_session_search(chat);
            return self.theme_preview();
        }
        Flow::Continue
    }

    /// Keys the open `/tree` browser takes. Enter on a row hands its id to the loop; the label key
    /// hands its id and label to the input box; Escape closes the browser and changes nothing.
    fn tree_key(&mut self, key: &KeyEvent) -> Flow {
        let Some(data) = key_data(key) else {
            return Flow::Continue;
        };
        let Overlay::Tree { list } = &mut self.state.overlay else {
            return Flow::Continue;
        };
        let kb = frank_tui::keybindings::get_keybindings();
        match list.handle_key(&kb, &data) {
            TreeAction::Select(id) => {
                self.state.close_tree();
                Flow::Tree(id)
            }
            TreeAction::EditLabel(id) => {
                let label = list.label_of(&id).map(str::to_owned);
                self.state.close_tree();
                Flow::TreeLabel(id, label)
            }
            TreeAction::Cancel => {
                self.state.close_tree();
                Flow::Continue
            }
            TreeAction::None => Flow::Continue,
        }
    }

    /// Keys the open `/plan-review` takes: Enter executes the plan, Escape closes the overlay and
    /// keeps planning, the four scroll keys move its view, and every other key is swallowed.
    fn plan_key(&mut self, key: &KeyEvent) -> Flow {
        let outcome = match self.state.plan_review() {
            Some(review) => review.handle(plan_key_of(key)),
            None => return Flow::Continue,
        };
        match outcome {
            PlanOutcome::Execute => {
                self.state.close_plan_review();
                Flow::ExecutePlan
            }
            PlanOutcome::Close => {
                self.state.close_plan_review();
                Flow::Continue
            }
            PlanOutcome::Scrolled | PlanOutcome::Ignored => Flow::Continue,
        }
    }

    /// Keys the open `/studio` overlay takes. Save writes through the view and the overlay stays
    /// open; Close drops the overlay, and nothing is written.
    fn studio_key(&mut self, chat: &Chat, key: &KeyEvent) -> Flow {
        let Some(view) = self.state.studio_mut() else {
            return Flow::Continue;
        };
        match view.key(key.code) {
            StudioOutcome::Stay => {}
            StudioOutcome::Close => self.state.overlay = Overlay::Closed,
            StudioOutcome::Save => {
                view.save(chat.trust_override());
                self.poll_look(chat);
            }
        }
        Flow::Continue
    }

    /// Keys the open `/annotate` overlay takes. Close prints the notes as a notice and drops the
    /// overlay; every other key leaves it open.
    fn annotate_key(&mut self, key: &KeyEvent) -> Flow {
        let Some(mut view) = self.state.take_annotate() else {
            return Flow::Continue;
        };
        match view.on_key(key) {
            AnnotateFlow::Close => {
                let text = view.finish_text();
                self.state.close_annotate();
                if let Some(text) = text {
                    self.state.push_notice(text);
                }
            }
            AnnotateFlow::Handled => self.state.restore_annotate(view),
        }
        Flow::Continue
    }

    /// Keys the open `/settings` picker takes. `None` leaves the key to the input, whose edit then
    /// filters the picker.
    async fn settings_key(&mut self, chat: &Chat, id: &str) -> Option<Flow> {
        if !matches!(self.state.overlay, Overlay::Settings(_)) {
            return None;
        }
        if self.prefs.keys.matches(Action::Interrupt, Some(id))
            || self.prefs.keys.matches(Action::Quit, Some(id))
        {
            if let Overlay::Settings(picker) = &mut self.state.overlay
                && picker.cancel_choose()
            {
                return Some(Flow::Continue);
            }
            if let Overlay::Settings(picker) = &mut self.state.overlay
                && let Some(query) = picker.cancel_edit()
            {
                self.state.input.take();
                self.state.input.insert_text(&query);
            } else {
                self.state.close_pick();
            }
            return Some(Flow::Continue);
        }
        let Overlay::Settings(picker) = &mut self.state.overlay else {
            return None;
        };
        if self.prefs.keys.matches(Action::Send, Some(id)) {
            let was_editing = picker.editing();
            let result = picker.select(chat.trust_override(), &self.state.input.lines()[0]);
            let query = picker.query().to_owned();
            match result {
                Ok(super::super::cmd_settings::Selection::Changed(saved)) => {
                    if was_editing {
                        self.state.input.take();
                        self.state.input.insert_text(&query);
                    }
                    return Some(Flow::ReloadSettings(saved));
                }
                Ok(super::super::cmd_settings::Selection::Edit(value)) => {
                    self.state.input.take();
                    self.state.input.insert_text(&value);
                }
                Ok(super::super::cmd_settings::Selection::Notice(text)) => {
                    self.state.push_notice(text);
                }
                Ok(super::super::cmd_settings::Selection::Theme) => {
                    self.state.close_pick();
                    let themes = frank_theme::chat_theme::theme_names(self.agent_dir);
                    let auto_picks = frank_theme::chat_theme::theme_name(
                        frank_theme::chat_theme::AUTO_THEME,
                        &self.prefs.light_theme,
                        &self.prefs.dark_theme,
                    );
                    crate::cmd_theme::open(
                        &mut self.state,
                        &themes,
                        &self.prefs.theme_choice,
                        auto_picks,
                        self.look.picker_max_visible,
                    );
                }
                Ok(
                    super::super::cmd_settings::Selection::Choose
                    | super::super::cmd_settings::Selection::None,
                ) => {}
                Err(error) => self.state.push_error(format!("{error:#}")),
            }
        } else if self.prefs.keys.matches(Action::SettingsNextTab, Some(id)) {
            picker.move_tab(1);
        } else if self.prefs.keys.matches(Action::SettingsPrevTab, Some(id)) {
            picker.move_tab(-1);
        } else if id == "up" && !picker.editing() {
            picker.move_up();
        } else if id == "down" && !picker.editing() {
            picker.move_down();
        } else if picker.choosing() {
            // The options list takes no typing: the key is swallowed, not sent to the filter.
        } else {
            return None;
        }
        Some(Flow::Continue)
    }

    /// Runs an editing key on the input. `None` when `name` is not an editing key; otherwise whether
    /// the text changed, which decides whether the slash popup reopens.
    pub(super) fn edit(keys: &ChatKeys, input: &mut InputBuffer, name: &str) -> Option<bool> {
        if keys.matches(Action::CursorWordLeft, Some(name)) {
            input.move_word_left();
            return Some(false);
        }
        if keys.matches(Action::CursorWordRight, Some(name)) {
            input.move_word_right();
            return Some(false);
        }
        if keys.matches(Action::DeleteWordBackward, Some(name)) {
            input.delete_word_backward();
            return Some(true);
        }
        if keys.matches(Action::DeleteWordForward, Some(name)) {
            input.delete_word_forward();
            return Some(true);
        }
        let changed = if keys.matches(Action::CursorLineStart, Some(name)) {
            input.move_home();
            false
        } else if keys.matches(Action::CursorLineEnd, Some(name)) {
            input.move_end();
            false
        } else if keys.matches(Action::CursorLeft, Some(name)) {
            input.move_left();
            false
        } else if keys.matches(Action::CursorRight, Some(name)) {
            input.move_right();
            false
        } else if keys.matches(Action::DeleteCharForward, Some(name)) {
            input.delete();
            true
        } else if keys.matches(Action::DeleteToLineStart, Some(name)) {
            input.kill_to_start();
            true
        } else if keys.matches(Action::DeleteToLineEnd, Some(name)) {
            input.kill_to_end();
            true
        } else if keys.matches(Action::Yank, Some(name)) {
            input.yank();
            true
        } else if keys.matches(Action::YankPop, Some(name)) {
            input.yank_pop();
            true
        } else if keys.matches(Action::Undo, Some(name)) {
            input.undo();
            true
        } else {
            match name {
                "backspace" => {
                    input.backspace();
                    true
                }
                "up" => {
                    input.move_up();
                    false
                }
                "down" => {
                    input.move_down();
                    false
                }
                // key_id gives ctrl+home and ctrl+end ahead of home and end, so the editor needs
                // them too once the chat's scroll actions are rebound.
                "ctrl+home" => {
                    input.move_home();
                    false
                }
                "ctrl+end" => {
                    input.move_end();
                    false
                }
                _ => return None,
            }
        };
        Some(changed)
    }

    /// Routes one key through the input's vim state machine when `tui.vimMode` is on. `None` leaves
    /// the key to the chat: vim off, a control chord, `Enter`, `Tab`, or a quiet Normal mode's
    /// Escape, which is still the interrupt. The slash popup is not reopened from Normal mode, so
    /// `j` and `k` stay motions there.
    fn vim_key(&mut self, key: &KeyEvent) -> Option<Flow> {
        if !vim_key(self.prefs.vim_mode, &mut self.state.input, key) {
            return None;
        }
        self.refresh_popup(false);
        Some(Flow::Continue)
    }

    /// Brings the slash popup in step with the input after a key. See `ChatState::sync_overlay`.
    fn refresh_popup(&mut self, text_changed: bool) {
        self.state.with_popup_input(false, |state, buf| {
            state.sync_overlay(
                buf,
                &self.provider,
                self.look.select_max_visible,
                text_changed,
                false,
            );
        });
    }

    /// Loses drawer focus, closing a popup opened for the drawer so the main input's popup path
    /// can never apply it there. The popup reopens on the next edit via `sync_overlay`.
    fn lose_drawer_focus(&mut self) {
        if !self.state.side.focus {
            return;
        }
        self.state.side.focus = false;
        if matches!(
            self.state.overlay,
            Overlay::Complete { .. } | Overlay::Scanning { .. }
        ) {
            self.state.cancel_scan();
            self.state.overlay = Overlay::Closed;
        }
    }

    /// Brings the drawer's slash popup in step with its draft after a key that edits it.
    fn refresh_side_popup(&mut self) {
        // Drawer typing must not refilter a main-input Settings picker (an earlier issue).
        if matches!(self.state.overlay, Overlay::Settings(_)) {
            return;
        }
        self.state.with_popup_input(true, |state, buf| {
            state.sync_overlay(
                buf,
                &self.provider,
                self.look.select_max_visible,
                true,
                true,
            );
        });
    }

    /// Reads the clipboard on a blocking thread; `paste_finished` attaches it when it arrives.
    fn start_clipboard_paste(&self) {
        let limits = self.prefs.read.clone();
        let tx = self.paste_tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(read_clipboard(&limits));
        });
    }

    /// Attaches a finished clipboard read: an image, or text pasted into the draft. A failed read
    /// shows why.
    pub(super) fn paste_finished(&mut self, result: Result<Clipboard, String>) {
        match result {
            Ok(Clipboard::Image(image)) => self.state.apply_pasted_image(image),
            Ok(Clipboard::Text(text)) => self.paste(&text),
            Err(error) => self.state.push_warning(error),
        }
    }

    /// Routes a bracketed paste as `on_key` routes a key, so a hidden column takes none. A tree
    /// browser or an open plan review takes no paste and keeps the draft untouched. Neither the chat
    /// input nor an open Config edit submits, queues or saves on a paste.
    pub(super) fn paste(&mut self, text: &str) {
        // A paste is input like any key, so it closes the quit window the same way.
        self.disarm();
        if frank_sidebar::focused() && frank_sidebar::lane_detail::is_open() && !self.column_hidden_by_ask() {
            if !frank_sidebar::lane_detail::agents_tree_focused() {
                frank_sidebar::lane_detail::paste(text);
            }
            return;
        }
        if let Some(flow) = self.state.add_provider.as_mut() {
            for c in clean_line(text).chars().filter(|c| !c.is_control()) {
                flow.push_char(c);
            }
            return;
        }
        if matches!(self.state.overlay, Overlay::Pick { .. }) {
            self.state.input.insert_text(&clean_line(text));
            self.state.sync_pick(self.look.picker_max_visible);
            return;
        }
        if matches!(self.state.overlay, Overlay::Tree { .. }) {
            return;
        }
        if matches!(self.state.overlay, Overlay::Home(_)) {
            return;
        }
        if matches!(
            self.state.overlay,
            Overlay::PlanReview(_) | Overlay::Studio(_) | Overlay::Annotate(_)
        ) {
            return;
        }
        // A focused column's open Config filter or edit takes it, as it takes typed keys.
        if frank_sidebar::focused() && super::panel::paints_rows(self.state.sidebar.mode) && !self.column_hidden_by_ask() {
            let taken = if self.config_page() {
                crate::tab_mode::paste_config(&mut self.state.sidebar.views.settings, text)
            } else {
                crate::tab_mode::paste_classic_config(text)
            };
            if taken {
                return;
            }
        }
        if let Some(prompt) = self.state.ask.as_mut() {
            if let Some(editor) = prompt.editor.as_mut() {
                editor.insert_text(&clean(text));
            }
            return;
        }
        if matches!(self.state.overlay, Overlay::Settings(_)) {
            self.state.input.insert_text(&clean_line(text));
            self.refresh_popup(true);
            return;
        }
        self.state.input.insert_paste(text); self.refresh_popup(true);
    }
}

/// What one key did to chat state in `view_key`.
pub(crate) enum ViewKey {
    /// One of the four scroll actions moved the transcript view.
    Scrolled,
    /// An expand toggle changed how the view draws.
    Moved,
    /// The input was edited; the bool is whether its text changed, for `refresh_popup`.
    Edited(bool),
}

/// Applies a key that acts only on chat state: the scroll keys, history, the expand toggles and
/// the input's editing keys. Both the main chat and the panel's lane views call it; `None` leaves
/// the key to the caller.
pub(crate) fn view_key(state: &mut ChatState, keys: &ChatKeys, key: &KeyEvent) -> Option<ViewKey> {
    let id = key_id(key);
    let id = id.as_deref();
    if keys.matches(Action::ScrollPageUp, id) {
        state.scroll.page_up();
        return Some(ViewKey::Scrolled);
    }
    if keys.matches(Action::ScrollPageDown, id) {
        state.scroll.page_down();
        return Some(ViewKey::Scrolled);
    }
    if keys.matches(Action::ScrollTop, id) {
        state.scroll.go_top();
        return Some(ViewKey::Scrolled);
    }
    if keys.matches(Action::ScrollBottom, id) {
        state.scroll.go_bottom();
        return Some(ViewKey::Scrolled);
    }
    if keys.matches(Action::HistoryPrevious, id) && state.input.history_previous() {
        return Some(ViewKey::Edited(true));
    }
    if keys.matches(Action::HistoryNext, id) && state.input.history_next() {
        return Some(ViewKey::Edited(true));
    }
    if keys.matches(Action::Expand, id) {
        if state.approval_view().is_some() {
            state.approval_expanded = !state.approval_expanded;
        } else {
            state.toggle_expanded();
        }
        return Some(ViewKey::Moved);
    }
    if keys.matches(Action::ThinkingExpand, id) {
        state.toggle_thinking_expanded();
        return Some(ViewKey::Moved);
    }
    if keys.matches(Action::ToolsExpandBodies, id) {
        state.toggle_bodies_expanded();
        return Some(ViewKey::Moved);
    }
    if keys.matches(Action::Newline, id) {
        state.input.insert_newline();
        return Some(ViewKey::Edited(true));
    }
    if keys.matches(Action::ExpandPaste, id) {
        state.input.expand_pastes();
        return Some(ViewKey::Edited(true));
    }
    if let Some(changed) = id.and_then(|name| super::Ui::edit(keys, &mut state.input, name)) {
        return Some(ViewKey::Edited(changed));
    }
    if let Some(c) = typed_char(key) {
        state.input.insert_char(c);
        return Some(ViewKey::Edited(true));
    }
    None
}

/// Routes one key through the input's vim state machine when `tui.vimMode` is on. `false` leaves
/// the key to the caller: vim off, a control chord, `Enter`, `Tab`, or a quiet Normal mode's
/// Escape, which is still the interrupt. The slash popup is not reopened from Normal mode, so
/// `j` and `k` stay motions there.
pub(crate) fn vim_key(enabled: bool, input: &mut InputBuffer, key: &KeyEvent) -> bool {
    if !enabled {
        return false;
    }
    let Some(vim_key) = VimKey::of(key) else {
        return false;
    };
    input.vim_key(vim_key)
}

/// The old column's key for a v2 panel action, or the key's own code when it matches none: the
/// column walks tabs on `]`/`[` and rows on `j`/`k`, so a rebound action still walks the column.
fn panel_column_code(keys: &ChatKeys, id: Option<&str>) -> Option<KeyCode> {
    [
        (Action::PanelNextTab, KeyCode::Char(']')),
        (Action::PanelPrevTab, KeyCode::Char('[')),
        (Action::PanelNextRow, KeyCode::Char('j')),
        (Action::PanelPrevRow, KeyCode::Char('k')),
    ]
    .into_iter()
    .find(|(action, _)| keys.matches(*action, id))
    .map(|(_, code)| code)
}

/// Routes non-printing panel tab keys while the input holds text.
pub(super) fn text_tab_key(
    state: &mut ChatState,
    keys: &ChatKeys,
    key: &KeyEvent,
    id: Option<&str>,
    hud_ids: &[String],
) -> Option<Flow> {
    if !state.sidebar.mode.open() || typed_char(key).is_some() {
        return None;
    }
    if keys.matches(Action::PanelNextTab, id) {
        if state.sidebar.step_tab(true, hud_ids) {
            frank_sidebar::key(ratatui::crossterm::event::KeyCode::Char(']'));
        }
    } else if keys.matches(Action::PanelPrevTab, id) {
        if state.sidebar.step_tab(false, hud_ids) {
            frank_sidebar::key(ratatui::crossterm::event::KeyCode::Char('['));
        }
    } else {
        return None;
    }
    frank_panel::tabs::models::roles_edit_table::editor().close();
    Some(Flow::Continue)
}

/// The character a key press types. Control and Alt chords type nothing.
pub(super) fn typed_char(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    }
}
