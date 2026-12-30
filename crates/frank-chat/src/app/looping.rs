use std::time::Instant;

use anyhow::Result;
use frank_tui::fx::FxSurface;
use frank_fmt::text::fill;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::super::loop_mode::{self, ActiveLoop, Ended, Request};
use super::super::remote::RemoteChat as Chat;
use super::{Next, Prompt};

impl super::Ui<'_> {
    /// Runs `/loop`: starts a loop, replaces the running one, reports it or stops it. A refused
    /// line is one error row and leaves the running loop as it was. The first run of a new loop is
    /// due at once, so the idle loop takes it on its next pass.
    pub(in crate) fn loop_command(&mut self, rest: &str) {
        let app = self.app;
        let text = &app.text_table.tui.r#loop;
        match loop_mode::parse(rest, &self.loop_limits) {
            Err(refusal) => {
                let message = loop_mode::refusal_text(&refusal, &self.loop_limits, text);
                self.state.push_error(message);
            }
            Ok(Request::Status) => {
                let notice = match &self.active_loop {
                    Some(active) => active.status(text, Instant::now()),
                    None => text.not_running_notice.clone(),
                };
                self.state.push_notice(notice);
            }
            Ok(Request::Stop) => match self.active_loop.take() {
                Some(active) => {
                    self.state.push_notice(active.stopped_text(text));
                    self.sync_loop_label();
                }
                None => self.state.push_notice(text.not_running_notice.clone()),
            },
            Ok(Request::Start { every, prompt }) => {
                if let Some(old) = &self.active_loop {
                    let every = loop_mode::format_interval(old.every());
                    let notice = fill(&text.replaced_notice, &[("every", &every)]);
                    self.state.push_notice(notice);
                }
                self.active_loop = Some(ActiveLoop::start(
                    every,
                    prompt,
                    &self.loop_limits,
                    Instant::now(),
                ));
                let every = loop_mode::format_interval(every);
                let notice = fill(&text.started_notice, &[("every", &every)]);
                self.state.push_notice(notice);
                self.sync_loop_label();
            }
        }
    }

    /// Runs the loop's due turn as a typed message, through the same path an Enter takes, then
    /// schedules the next run from the moment it ends. The turn is awaited here, so a run never
    /// overlaps another and an interval that passed during it is not owed.
    pub(super) async fn loop_run(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let Some(active) = self.active_loop.as_mut() else {
            return Ok(Next::Idle);
        };
        let prompt = match active.fire(Instant::now()) {
            Ok(prompt) => prompt,
            Err(ended) => {
                self.loop_ended(ended);
                return Ok(Next::Idle);
            }
        };
        self.sync_loop_label();
        self.state.push_harness_user(&prompt);
        self.state.fx_on_newest(FxSurface::NewMessage);
        if let Some(on) =
            frank_runtime::runtime::orchestrate_send(&prompt, &self.prefs.orchestrate_prompt)
        {
            self.state.set_orchestrated(on);
        }
        let attached = frank_headless::run::expand_chat_mentions(
            &prompt,
            self.prefs.folder_mention_max_entries,
            &self.prefs.read,
            self.prefs.tools,
        );
        let result = self
            .turn(
                chat,
                Prompt::Text(
                    attached.text,
                    attached.images,
                    frank_types::hook::PromptSource::Command,
                ),
                keys,
            )
            .await;
        if matches!(&result, Ok(Next::Quit)) {
            return Ok(Next::Quit);
        }
        // Settle on error too, before the error propagates: fire leaves the deadline in the
        // past and only settle advances it, so an unsettled failure would refire this prompt
        // at once on the next idle pass and duplicate the run.
        let ended = self
            .active_loop
            .as_mut()
            .and_then(|active| active.settle(Instant::now()));
        if let Some(ended) = ended {
            self.loop_ended(ended);
        }
        result.map(|_| Next::Idle)
    }

    /// Clears the loop that reached a cap and says why.
    fn loop_ended(&mut self, ended: Ended) {
        if let Some(active) = self.active_loop.take() {
            let notice = active.ended_text(ended, &self.app.text_table.tui.r#loop);
            self.state.push_notice(notice);
        }
        self.sync_loop_label();
    }

    /// Puts the active loop's status in the footer, or clears it when none is active.
    fn sync_loop_label(&mut self) {
        let text = &self.app.text_table.tui.r#loop;
        let label = self.active_loop.as_ref().map(|active| active.label(text));
        self.state.set_loop_label(label);
    }
}
