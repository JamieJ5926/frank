use std::time::{Duration, Instant};

use crate::remote::RemoteChat as Chat;
use crate::state::ChatState;
use anyhow::Result;
use frank_tui_chat::chat::{Look, MAIN_VIEW, Viewport, transcript};
use frank_fmt::text::fill;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;
use tokio::task::JoinError;

use super::super::cmd_info;
use super::super::cmd_session;
use super::super::commands::copy;
use super::super::commands::entries::{self, Command, Timing};
use super::Next;
use super::render::startup_palette;
use frank_tui::wordmark::Header;
use frank_tui_chat::chat::StartupBlock;

/// The text `state`'s selection covers in the transcript `viewport` painted under `view`, `None`
/// when nothing is selected or the selection covers no text.
pub(crate) fn selected_text(
    state: &ChatState,
    viewport: &Viewport,
    view: u64,
    look: &Look,
    startup: Option<StartupBlock<'_>>,
    user_label: transcript::UserLabel<'_>,
) -> Option<String> {
    let selection = state.selection?;
    transcript::selection_text(
        view,
        state.drawn_entries(),
        state.entry_revs(),
        state.turn_folds(),
        look,
        transcript::Layout {
            width: viewport.area.width,
            expanded_thinking: state.expanded_thinking,
            expanded_bodies: state.expanded_bodies,
        },
        startup,
        usize::from(viewport.area.height),
        user_label,
        &selection,
    )
    .filter(|text| !text.is_empty())
}

impl super::Ui<'_> {
    /// The error line for a typed `/word` that no built-in, extension command, prompt template or
    /// skill holds, with its close names. `None` for any other text. The model is not called for
    /// it, as old Frank's `unknown command` line did not.
    pub(super) fn unknown_slash(&self, chat: &Chat, typed: &str) -> Option<String> {
        if !typed.trim_start().starts_with('/') {
            return None;
        }
        let ext = chat.extension_commands(&entries::names());
        let templates = chat.templates();
        let skills: Vec<String> = chat
            .skills()
            .into_iter()
            .map(|(name, _)| format!("skill:{name}"))
            .collect();
        let known: Vec<&str> = entries::names()
            .into_iter()
            .chain(ext.iter().map(|spec| spec.name.as_str()))
            .chain(templates.iter().map(|template| template.name.as_str()))
            .chain(skills.iter().map(String::as_str))
            .collect();
        frank_runtime::templates::unknown_command(typed, &known)
    }

    /// Asks for the branch view `command` reads and refreshes so the command reads it. `false` when
    /// the refresh failed, which is reported and ends the command.
    pub(in crate::app) async fn fetch_branch_view(
        &mut self,
        chat: &Chat,
        command: Command,
    ) -> bool {
        match cmd_session::load_branch_view(chat, command).await {
            Ok(()) => true,
            Err(error) => {
                self.state.push_error(format!("{error:#}"));
                false
            }
        }
    }

    /// Runs a slash command. Commands act on an idle chat, as pi's do; the footer and the
    /// thinking completions then follow the model and level the chat runs.
    pub(super) async fn run_command(
        &mut self,
        chat: &mut Chat,
        command: Command,
        rest: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        if !self.fetch_branch_view(chat, command).await {
            return Ok(Next::Idle);
        }
        if entries::timing(command, rest) == Timing::Immediate {
            entries::run_immediate(self, chat, command, rest, keys).await?;
            self.sync_model_view(chat);
            return Ok(Next::Idle);
        }
        entries::run_deferred(self, chat, command, rest, keys).await
    }

    /// Sends the text the selection covers to `chat.copyCommand` on a blocking thread, as `/copy`
    /// does, and leaves the selection painted. A selection that covers no text copies nothing.
    pub(super) fn copy_selection(&mut self) {
        let Some(viewport) = self.viewport.as_ref() else {
            return;
        };
        let wordmark = self.startup_block_strings();
        let startup = wordmark.as_ref().map(|(first, second)| StartupBlock {
            header: Header { first, second },
            palette: startup_palette(&self.look),
        });
        let Some(text) =
            selected_text(&self.state, viewport, MAIN_VIEW, &self.look, startup, None)
        else {
            return;
        };
        let command = self.prefs.copy_command.clone();
        self.copying_selection = true;
        self.copy_task = Some(tokio::task::spawn_blocking(move || {
            copy::to_clipboard(&text, &command)
        }));
    }

    /// Reports how a copy ended, `/copy` or a selection.
    pub(super) fn copy_finished(&mut self, joined: Result<Result<(), String>, JoinError>) {
        self.copy_task = None;
        let selection = std::mem::take(&mut self.copying_selection);
        let done = self.look.theme.copy_done_notice.clone();
        match joined {
            Ok(Ok(())) if selection => {
                let shown = Duration::from_millis(self.prefs.copy_notice_ms);
                self.copy_flash = (!shown.is_zero()).then(|| {
                    (
                        self.look.theme.copy_selection_done_notice.clone(),
                        Instant::now() + shown,
                    )
                });
            }
            Ok(Ok(())) => self.state.push_notice(done),
            Ok(Err(error)) => self.state.push_error(fill(
                &self.look.theme.copy_failed_notice,
                &[("error", &error)],
            )),
            Err(join) => {
                let reason = fill(
                    &self.state.texts().copy_task_failed_reason,
                    &[("error", &join.to_string())],
                );
                self.state.push_error(fill(
                    &self.look.theme.copy_failed_notice,
                    &[("error", &reason)],
                ));
            }
        }
    }

    /// Sends a typed line to a running `/login` as the pasted address it waits for, and takes the line
    /// from the composer. `false` when no `/login` waits or the line does not look like its answer, so
    /// the caller runs it as usual.
    pub(super) fn paste_to_info(&mut self, typed: &str) -> bool {
        let line = typed.trim();
        let Some(paste) = &self.info_paste else {
            return false;
        };
        if !frank_ai::oauth::callback::looks_like_answer(line) {
            return false;
        }
        let _ = paste.send(line.to_owned());
        self.state.input.take();
        true
    }

    /// Whether a background report is still running.
    pub(in crate) fn info_running(&self) -> bool {
        self.info_task.is_some()
    }

    /// Starts a report on a task. One runs at a time: while one still runs, the command is refused.
    pub(in crate) fn start_info(&mut self, chat: &Chat, info: cmd_info::Info) {
        if self.info_task.is_some() {
            let busy = self.state.texts().info_busy_notice.clone();
            self.state.push_error(busy);
            return;
        }
        let (urls, received) = mpsc::unbounded_channel();
        self.info_urls = Some(received);
        let (paste_tx, paste) = mpsc::unbounded_channel();
        self.info_paste = matches!(info, cmd_info::Info::Login(_)).then_some(paste_tx);
        self.info_task = Some(cmd_info::start(
            info,
            chat.trust_override(),
            self.session_dir.clone(),
            urls,
            paste,
        ));
    }

    /// Reports how an info report ended, after the sign-in URLs still queued from it.
    pub(super) fn info_finished(&mut self, joined: Result<cmd_info::Output, JoinError>) {
        self.info_task = None;
        self.info_paste = None;
        if let Some(mut urls) = self.info_urls.take() {
            while let Ok(url) = urls.try_recv() {
                self.state.push_row_notice(url);
            }
        }
        cmd_info::finish(&mut self.state, joined);
    }

    /// Starts the report `/review` leaves for its reviewer lanes, one line per lane when they settle.
    pub(in crate) fn start_review(&mut self, chat: &Chat, lanes: Vec<String>, timeout: std::time::Duration) {
        self.info_task = Some(crate::commands::review::wait_for(
            chat.trust_override(),
            lanes,
            timeout,
        ));
    }
}
