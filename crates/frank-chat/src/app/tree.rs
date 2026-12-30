use std::pin::{Pin, pin};

use crate::remote::RemoteChat as Chat;
use anyhow::{Result, bail};
use frank_rpc::port::TreeError;
use frank_ext_wire::ext::CommandReply;
use frank_fmt::text::fill;
use frank_tui_chat::chat::Entry;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::commands::entries::{self, Command, Timing};
use crate::state::{Pick, TreeMove};
use crate::{bash, cmd_session, cmd_tree};

use super::{Flow, Next, Prompt, Waiting};

/// Most characters of a chat's name the waiting-jump notice shows.
const JUMP_NAME_CHARS: usize = 60;

/// What holds the chat while `await_run` draws: a plain run, a compaction, or a reattach to a
/// daemon that restarted. The hold picks the busy phase and where a sent line waits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate) enum Hold {
    Run,
    Compacting,
    Reattaching,
}

impl super::Ui<'_> {
    /// Pushes the `!` refusal again when the run cleared the rows above it and the input still holds
    /// the bash line the guard refused.
    pub(in crate) fn repush_refusal(&mut self, refused: Option<String>) {
        if let Some(notice) = refused
            && bash::parse(self.state.input.expanded().trim()).is_some()
        {
            self.push_refusal_row(notice);
        }
    }

    /// The interrupt key beside a `/btw` side question while a run holds the chat: it ends the side
    /// question only. The cancel goes beside the loop, since the daemon does not read this connection
    /// while it compacts and refuses the request during a `!` (the answer then ends unseen).
    fn end_side_question(&mut self, chat: &Chat) {
        let chat = Chat::clone(chat);
        tokio::task::spawn_local(async move { chat.btw_cancel().await });
        self.state.close_btw();
    }

    /// A picker choice or browser move made while a run holds the chat acts here as it does beside a
    /// reply. One that moves the chat waits for the run to end. Other flows do nothing.
    /// A jump to another chat replaces the one already waiting, and returns the notice to draw,
    /// which ends in `until`.
    async fn choose_beside_run(&mut self, chat: &Chat, flow: Flow, until: &str) -> Option<String> {
        if matches!(
            flow,
            Flow::Choose(..)
                | Flow::SaveDefault(..)
                | Flow::Tree(_)
                | Flow::HomeNew
                | Flow::ExecutePlan
                | Flow::HomeAttach(_)
        ) && let Some(flow) = self.act_on_choice(chat, flow).await
        {
            let notice = match &flow {
                Flow::Choose(Pick::Session, session) | Flow::HomeAttach(session) => {
                    Some(self.replace_waiting_jump(chat, session, until).await)
                }
                _ => None,
            };
            self.queue_choice(flow, None);
            return notice;
        }
        None
    }

    /// Drops the jump that already waits, and returns the line that says the jump to `session`
    /// waits until `until`. The names come from this machine's session files, since the daemon
    /// takes no other request from this chat during a `!` or a compaction; a chat they do not hold
    /// is named by its id.
    async fn replace_waiting_jump(&mut self, chat: &Chat, session: &str, until: &str) -> String {
        let mut replaced = None;
        self.waiting.retain(|next| match next {
            Waiting::Choice {
                flow: Flow::Choose(Pick::Session, old) | Flow::HomeAttach(old),
                ..
            } => {
                replaced = Some(old.clone());
                false
            }
            _ => true,
        });
        // Not `sessions`: a compacting daemon refuses a listing as busy.
        let listed = chat.local_sessions(false).await.unwrap_or_default();
        let name = |id: &str| {
            let line = listed
                .iter()
                .find(|listing| listing.id == id)
                .map_or_else(|| id.to_owned(), cmd_session::chat_title);
            match line.char_indices().nth(JUMP_NAME_CHARS) {
                Some((cut, _)) => format!("{}…", &line[..cut]),
                None => line,
            }
        };
        match replaced.filter(|old| old != session) {
            Some(old) => format!(
                "switching to {} instead of {} {until}",
                name(session),
                name(&old)
            ),
            None => format!("switching to {} {until}", name(session)),
        }
    }

    /// Draws `notice` while a `!` command runs. Output chunks join the last notice row, and the
    /// command's end rewrites it, so the notice goes above that row. Before the first chunk an
    /// empty row takes the output, below the notice.
    fn push_above_bash_output(&mut self, notice: String) {
        if matches!(self.state.entries.last(), Some(Entry::Notice(_))) {
            let at = self.state.entries.len() - 1;
            self.state.entries.insert(at, Entry::Notice(notice));
        } else {
            self.state.push_row_notice(notice);
            self.state.push_row_notice(String::new());
        }
    }

    /// A line a key pushed while a `!` command runs sits last, where the command's next output
    /// would join it and its end rewrite it, so it moves above the output. `rows` counts the
    /// transcript before the key.
    fn lift_above_bash_output(&mut self, rows: usize) {
        if self.state.entries.len() == rows + 1
            && matches!(self.state.entries.last(), Some(Entry::Notice(_)))
            && let Entry::Notice(notice) = self.state.entries.remove(rows)
        {
            self.push_above_bash_output(notice);
        }
    }

    /// Draws the busy row and handles keys until `run` ends, as `/compact`, a tree summary and a
    /// reattach do. Interrupt cancels `token`, which `run` watches. `None` when the user quit or the
    /// app was cancelled, and then `token` is cancelled too. A `!` line sent while the run was busy
    /// comes back as the last item, for the caller to show again once its own rows are in. Under a
    /// `hold` other than `Run` the row says what holds the chat, and a message sent while the run
    /// holds the chat leaves the input and waits in `held` for the next turn.
    pub(in crate) async fn await_run<T, E>(
        &mut self,
        chat: &Chat,
        token: &CancellationToken,
        run: &mut Pin<&mut impl Future<Output = Result<T, E>>>,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        hold: Hold,
    ) -> Result<Option<(Result<T, E>, Option<String>)>> {
        let cancel = self.cancel;
        match hold {
            Hold::Run => self.state.mark_busy(),
            Hold::Compacting => self.state.mark_busy_compacting(),
            Hold::Reattaching => self.state.mark_busy_reattaching(),
        }
        self.publish_program_status();
        let mut tick = super::frame_timer(super::clock::spinner_tick(
            &self.look,
            self.prefs.static_tick,
        ));
        let mut activity_tick = super::clock::activity_timer(&self.look);
        let mut refused = None;
        let finished = loop {
            tokio::select! {
                result = &mut *run => break Some(result),
                _ = tick.tick() => {
                    if super::clock::animated(&self.look) {
                        self.state.advance_spinner();
                    }
                    if self.tick_changed() || self.panel_due_now() {
                        self.publish_panel(chat, false);
                    }
                }
                _ = activity_tick.tick(), if super::clock::animated(&self.look) => self.state.advance_activity_spinner(),
                state = self.feed.take_state() => self.apply_feed_state(chat, state),
                // The animation's next frame; the pass after it draws the frame.
                () = super::due_at(self.state.sidebar.next_tick()) => {}
                () = crate::tab_mode::lane_view::frame_wanted(std::time::Instant::now() + self.frame) => {}
                maybe = keys.recv() => {
                    let Some(event) = maybe else {
                        bail!("the terminal input closed");
                    };
                    match event {
                        Event::Key(key) => match self.on_key(chat, &key).await {
                            Flow::Send | Flow::FollowUp | Flow::Steer if self.refuse_bash_compacting(hold) => {
                                refused = Some(self.hold_refusal(hold));
                            }
                            Flow::Send | Flow::FollowUp | Flow::Steer if hold != Hold::Run => {
                                let typed = self.state.input.expanded().trim().to_owned();
                                let command = entries::parse(&typed);
                                let is_command_line = command.is_some() || typed.starts_with('/');
                                match command {
                                    // A built-in runs beside the hold, as it runs beside a reply. One that stops the
                                    // reply or queues behind it waits for the hold to end, through the idle loop: a
                                    // hold has no reply to stop, but it is what such a command would wait for.
                                    Some((command, rest)) => match self.line_timing(chat, command, rest) {
                                        Timing::Immediate => {
                                            self.state.input.take();
                                            if !self.run_now(chat, command, rest, keys).await? {
                                                self.state.set_input_text(&typed);
                                            }
                                        }
                                        // Leaves the chat, as the quit key does in a hold (`Flow::Quit` above).
                                        Timing::Leaves => {
                                            self.state.input.take();
                                            break None;
                                        }
                                        Timing::StopsReply { .. } | Timing::Queues { .. } => {
                                            self.state.input.take();
                                            self.waiting.push_back(Waiting::Command {
                                                line: typed.clone(),
                                                stopped: false,
                                            });
                                        }
                                    },
                                    // An extension command or an unknown `/x` stays editable in the input box.
                                    _ if is_command_line => {}
                                    // A plain line runs as the next turn once the compaction ends.
                                    _ => {
                                        if let Some((text, images)) = self.state.take_message() {
                                            self.state.persist_prompt(&text);
                                            self.hold_line(text, images);
                                        }
                                    }
                                }
                            }
                            Flow::Interrupt if self.state.btw_running() => self.end_side_question(chat),
                            Flow::Interrupt if !token.is_cancelled() => token.cancel(),
                            Flow::Quit => break None,
                            other => {
                                let until = match hold {
                                    Hold::Run => "when the command ends",
                                    Hold::Compacting => "when compaction ends",
                                    Hold::Reattaching => "once the chat reattaches",
                                };
                                if let Some(notice) = self.choose_beside_run(chat, other, until).await {
                                    self.state.push_notice(notice);
                                }
                            }
                        }
                        Event::Paste(text) => self.paste(&text),
                        Event::Mouse(mouse) => {
                            self.mouse_event(chat, mouse);
                        }
                        // The frame this pass draws clears first, so the screen holds nothing of
                        // the frame from before the terminal changed size.
                        Event::Resize(..) => self.resized = true,
                        _ => {}
                    }
                }
                _ = cancel.cancelled() => break None,
            }
            self.render(chat)?;
            self.load_opened_inbox_item();
        };
        let Some(result) = finished else {
            token.cancel();
            return Ok(None);
        };
        self.state.end_turn();
        Ok(Some((result, refused)))
    }

    /// Reattaches the idle chat to `session` after the daemon replaced it or the connection closed.
    /// The busy row shows the reattach and keys are handled meanwhile. A failed reattach warns and
    /// puts the lines sent during it back in the input.
    pub(in crate) async fn reattach_idle(
        &mut self,
        chat: &Chat,
        session: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let token = self.cancel.child_token();
        // The drawn rows are the session's being left.
        self.sync_report_session(chat);
        let mut run = pin!(chat.reattach(session));
        let Some((result, refused)) = self
            .await_run(chat, &token, &mut run, keys, Hold::Reattaching)
            .await?
        else {
            return Ok(Next::Quit);
        };
        if let Err(error) = result {
            self.state
                .push_warning(format!("reattaching to {session}: {error:#}"));
            self.restore_held();
        }
        // Before any row of the session the chat may now hold.
        self.sync_report_session(chat);
        self.repush_refusal(refused);
        for warning in chat.take_warnings() {
            self.state.push_warning(warning);
        }
        Ok(Next::Idle)
    }

    /// `/tree` to `id`, without a summary. Leaving messages behind asks for a summary first, as pi's
    /// `/tree` does, unless `branchSummary.skipPrompt` is set. The answer then runs through `tree_choice`.
    pub(super) async fn tree_start(&mut self, chat: &Chat, id: &str) {
        let max_visible = self.look.picker_max_visible;
        if cmd_tree::is_earlier_row(id) {
            return;
        }
        if cmd_tree::is_session_row(id) {
            cmd_tree::navigate(chat, &mut self.state, id).await;
            return;
        }
        match chat.leaves_messages(id).await {
            Ok(true) if !chat.branch_summary_settings().skip_prompt => {
                // The choices borrow the input, so the draft waits aside.
                self.state.input.park();
                cmd_tree::open_choices(&mut self.state, id, max_visible);
            }
            Ok(_) => cmd_tree::navigate(chat, &mut self.state, id).await,
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }

    /// A `/tree` choice. `No summary` moves the branch. The summary choices
    /// summarise the branch, or open the custom prompt.
    pub(super) async fn tree_choice(
        &mut self,
        chat: &Chat,
        choice: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let Some(TreeMove::Choose(id)) = self.state.tree_move.take() else {
            return Ok(Next::Idle);
        };
        // The custom prompt still borrows the input; the other choices are done with it.
        if choice != cmd_tree::CHOOSE_CUSTOM {
            self.state.input.unpark();
        }
        match choice {
            cmd_tree::CHOOSE_SUMMARIZE => return self.tree_summary(chat, &id, None, keys).await,
            cmd_tree::CHOOSE_CUSTOM => cmd_tree::open_custom(&mut self.state, &id),
            _ => cmd_tree::navigate(chat, &mut self.state, &id).await,
        }
        self.sync_model_view(chat);
        Ok(Next::Idle)
    }

    /// Enter in the custom prompt: the typed text is the summary's instructions. A blank line goes
    /// back to the choices.
    pub(super) async fn tree_instructions(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let Some(TreeMove::Custom(id)) = self.state.tree_move.take() else {
            return Ok(Next::Idle);
        };
        match self.state.take_input_text() {
            Some(text) => {
                self.state.input.unpark();
                self.tree_summary(chat, &id, Some(text.as_str()), keys)
                    .await
            }
            None => {
                cmd_tree::open_choices(&mut self.state, &id, self.look.picker_max_visible);
                self.sync_model_view(chat);
                Ok(Next::Idle)
            }
        }
    }

    /// Enter in the `/tree` label prompt: the typed text labels the entry, and a blank line clears
    /// it. The browser then reopens on that row, so the next pick starts where this one was.
    pub(super) async fn tree_label(&mut self, chat: &Chat) -> Result<Next> {
        let Some(TreeMove::Label(id)) = self.state.tree_move.take() else {
            return Ok(Next::Idle);
        };
        let label = self.state.take_input_text().unwrap_or_default();
        let label = label.trim();
        let label = (!label.is_empty()).then_some(label);
        match chat.set_label(&id, label).await {
            Ok(()) => {
                let notice = match label {
                    Some(label) => fill(&self.state.texts().tree_label_set, &[("label", label)]),
                    None => self.state.texts().tree_label_cleared.clone(),
                };
                self.state.push_notice(notice);
            }
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
        cmd_tree::open_at(chat, &mut self.state, Some(&id));
        self.sync_model_view(chat);
        Ok(Next::Idle)
    }

    /// Summarises the branch a `/tree` move leaves, then moves to `id`. Interrupt cancels the
    /// summary and the branch stays where it was.
    async fn tree_summary(
        &mut self,
        chat: &Chat,
        id: &str,
        instructions: Option<&str>,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let summarizing = self.state.texts().tree_summarizing.clone();
        self.state.push_notice(summarizing);
        let token = self.cancel.child_token();
        let images = cmd_session::picked_images(chat, id);
        let mut run = pin!(chat.navigate_summarized(id, instructions, &token));
        let Some((result, refused)) = self
            .await_run(chat, &token, &mut run, keys, Hold::Run)
            .await?
        else {
            return Ok(Next::Quit);
        };
        match result {
            Ok(navigated) => {
                cmd_tree::landed(chat, &mut self.state, navigated.editor_text, images)
            }
            Err(TreeError::Cancelled) => {
                let notice = self.state.texts().tree_summary_cancelled.clone();
                self.state.push_notice(notice);
            }
            Err(TreeError::Failed(reason)) => self.state.push_error(reason),
        }
        self.repush_refusal(refused);
        self.sync_model_view(chat);
        self.publish_panel(chat, false);
        Ok(Next::Idle)
    }

    /// Runs a `!` or `!!` command and draws its output as it arrives. Interrupt kills the command.
    pub(super) async fn bash_run(
        &mut self,
        chat: &Chat,
        line: bash::Run,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let cancel = self.cancel;
        self.state.mark_busy();
        self.publish_program_status();
        let token = cancel.child_token();
        self.state.hold_agent_messages();
        let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<String>();
        let mut on_chunk = |text: &str| {
            let _ = chunk_tx.send(text.to_owned());
        };
        let mut exec = pin!(chat.run_bash(
            &line.command,
            line.exclude_from_context,
            &mut on_chunk,
            &token,
        ));
        let mut redraw = super::frame_timer(self.frame);
        let mut tick = super::frame_timer(super::clock::spinner_tick(
            &self.look,
            self.prefs.static_tick,
        ));
        let mut activity_tick = super::clock::activity_timer(&self.look);
        // The submitted line and busy row must paint on the first frame, before any chunk.
        let mut dirty = true;
        let finished = loop {
            let wake = tokio::select! {
                biased;
                result = &mut exec => break Some(result),
                _ = cancel.cancelled() => break None,
                _ = redraw.tick() => {
                    self.load_opened_inbox_item();
                    let mut drained = false;
                    while let Ok(text) = chunk_rx.try_recv() {
                        bash::chunk(&mut self.state, &text);
                        drained = true;
                    }
                    dirty |= drained;
                    // A lane chat in the panel is revealing text or has new text to show.
                    dirty |= crate::tab_mode::lane_view::take_frame();
                    BashWake::Tick
                }
                _ = tick.tick() => {
                    if super::clock::animated(&self.look) {
                        self.state.advance_spinner();
                    }
                    // The elapsed seconds are in the tick key, so motion off still draws when they move.
                    let changed = self.tick_changed();
                    dirty |= changed;
                    if changed || self.panel_due_now() {
                        self.publish_panel(chat, false);
                    }
                    BashWake::Tick
                }
                _ = activity_tick.tick(), if super::clock::animated(&self.look) => {
                    self.state.advance_activity_spinner();
                    dirty |= self.tick_changed();
                    BashWake::Tick
                }
                state = self.feed.take_state() => {
                    self.apply_feed_state(chat, state);
                    dirty = true;
                    BashWake::Tick
                }
                maybe = keys.recv() => {
                    let Some(event) = maybe else {
                        bail!("the terminal input closed");
                    };
                    match event {
                        Event::Key(key) => {
                            let rows = self.state.entries.len();
                            let flow = self.on_key(chat, &key).await;
                            self.lift_above_bash_output(rows);
                            match flow {
                                Flow::Interrupt if self.state.btw_running() => self.end_side_question(chat),
                                Flow::Interrupt if !token.is_cancelled() => token.cancel(),
                                Flow::Quit => break None,
                                // A typed `/resume` opens the picker as its key does; other sent lines stay in the box.
                                Flow::Send if matches!(entries::parse(self.state.input.expanded().trim()), Some((Command::Resume, ""))) => {
                                    self.state.input.take();
                                    let rows = self.state.entries.len();
                                    cmd_session::resume(chat, &mut self.state, self.look.picker_max_visible).await;
                                    self.lift_above_bash_output(rows);
                                    self.sync_model_view(chat);
                                }
                                other => {
                                    if let Some(notice) = self.choose_beside_run(chat, other, "when the command ends").await {
                                        self.push_above_bash_output(notice);
                                    }
                                }
                            }
                        }
                        Event::Paste(text) => self.paste(&text),
                        Event::Mouse(mouse) => {
                            self.mouse_event(chat, mouse);
                        }
                        // The frame this pass draws clears first, so the screen holds nothing of
                        // the frame from before the terminal changed size.
                        Event::Resize(..) => self.resized = true,
                        _ => {}
                    }
                    BashWake::Input
                }
                Some(text) = chunk_rx.recv() => {
                    bash::chunk(&mut self.state, &text);
                    BashWake::Chunk
                }
            };
            if bash_stream_draws(wake, &mut dirty) {
                self.render(chat)?;
            }
        };
        let Some(result) = finished else {
            token.cancel();
            return Ok(Next::Quit);
        };
        while let Ok(text) = chunk_rx.try_recv() {
            bash::chunk(&mut self.state, &text);
        }
        match result {
            Ok(run) => bash::finish(&mut self.state, &run),
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
        self.state.release_agent_messages();
        self.state.end_turn();
        self.publish_panel(chat, false);
        Ok(Next::Idle)
    }

    /// Runs the extension command `/name` with `args` and draws keys until it answers. Interrupt
    /// cancels the wait. A `Text` reply shows as a notice; a `Turn` reply runs as a turn with its
    /// prompt.
    pub(super) async fn extension_command(
        &mut self,
        chat: &Chat,
        name: &str,
        args: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let cancel = self.cancel;
        self.state.mark_busy();
        self.publish_program_status();
        let token = cancel.child_token();
        let mut run = pin!(chat.run_extension_command(name, args, &token));
        let mut tick = super::frame_timer(super::clock::spinner_tick(
            &self.look,
            self.prefs.static_tick,
        ));
        let mut activity_tick = super::clock::activity_timer(&self.look);
        let finished = loop {
            tokio::select! {
                result = &mut run => break Some(result),
                _ = tick.tick() => {
                    if super::clock::animated(&self.look) {
                        self.state.advance_spinner();
                    }
                    if self.tick_changed() || self.panel_due_now() {
                        self.publish_panel(chat, false);
                    }
                }
                _ = activity_tick.tick(), if super::clock::animated(&self.look) => self.state.advance_activity_spinner(),
                state = self.feed.take_state() => self.apply_feed_state(chat, state),
                maybe = keys.recv() => {
                    let Some(event) = maybe else {
                        bail!("the terminal input closed");
                    };
                    match event {
                        Event::Key(key) => match self.on_key(chat, &key).await {
                            Flow::Interrupt if self.state.btw_running() => self.end_side_question(chat),
                            Flow::Interrupt if !token.is_cancelled() => token.cancel(),
                            Flow::Quit => break None,
                            other => {
                                if let Some(notice) = self.choose_beside_run(chat, other, "when the command ends").await {
                                    self.state.push_notice(notice);
                                }
                            }
                        },
                        Event::Paste(text) => self.paste(&text),
                        Event::Mouse(mouse) => {
                            self.mouse_event(chat, mouse);
                        }
                        // The frame this pass draws clears first, so the screen holds nothing of
                        // the frame from before the terminal changed size.
                        Event::Resize(..) => self.resized = true,
                        _ => {}
                    }
                }
                _ = cancel.cancelled() => break None,
            }
            self.render(chat)?;
            self.load_opened_inbox_item();
        };
        let Some(result) = finished else {
            token.cancel();
            return Ok(Next::Quit);
        };
        match result {
            Ok(CommandReply::Text { text }) => self.state.push_notice(text),
            Ok(CommandReply::Turn { prompt }) => {
                return self
                    .turn(
                        chat,
                        Prompt::Text(prompt, Vec::new(), frank_types::hook::PromptSource::Command),
                        keys,
                    )
                    .await;
            }
            Err(error) if token.is_cancelled() => self.state.push_warning(format!("{error:#}")),
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
        self.state.end_turn();
        self.publish_panel(chat, false);
        Ok(Next::Idle)
    }
}

/// Why a `bash_run` select arm woke. A chunk is streamed command output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BashWake {
    Chunk,
    Tick,
    Input,
}

/// A streamed chunk dirties the screen and does not draw. The frame tick draws
/// at most once for every chunk since the last tick. Input still draws at once.
fn bash_stream_draws(wake: BashWake, dirty: &mut bool) -> bool {
    match wake {
        BashWake::Chunk => {
            *dirty = true;
            false
        }
        BashWake::Tick => {
            let draw = *dirty;
            *dirty = false;
            draw
        }
        BashWake::Input => {
            *dirty = false;
            true
        }
    }
}

