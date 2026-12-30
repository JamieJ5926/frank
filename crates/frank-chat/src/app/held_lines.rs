//! The lines that wait for the link: one typed while the daemon was down or reloading, one a draining
//! daemon refused, and one a compaction held. One ordered queue keeps them in typed order, and the
//! idle loop sends the first the link can take.

use anyhow::Result;
use frank_tui::fx::FxSurface;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::super::remote::{Link, RemoteChat as Chat};
use super::{Next, Prompt};
use crate::state::composer::Message;

/// One line waiting for the link, and whether its user row is already drawn: a line a draining
/// daemon refused was drawn by the send that was refused, so it goes out again without a second row.
pub(in crate::app) struct Held {
    pub(in crate::app) message: Message,
    pub(in crate::app) drawn: bool,
    /// The line's number: one more than the line typed before it. A refused line goes back into the
    /// queue at this number, not at the queue's end, so a drain that answers the first of two lines
    /// last does not send the second one first.
    pub(in crate::app) line: u64,
    /// Where the prompt came from: a command's own prompt (`/loop`, an extension command) stays a
    /// command when it goes out again, so the daemon never reads it as text the user typed.
    pub(in crate::app) source: frank_types::hook::PromptSource,
}

impl super::Ui<'_> {
    /// The number the next line typed takes: one more than every line before it.
    pub(in crate::app) fn next_line(&mut self) -> u64 {
        self.line_seq += 1;
        self.line_seq
    }

    /// Holds a line typed while the link is down, with its pictures, until the idle loop sends it on the
    /// link's return. Its user row goes up when the line is sent.
    pub(in crate::app) fn hold_line(&mut self, text: String, images: Vec<frank_types::ImageContent>) {
        self.hold_message(Message::from_images(&text, images));
    }

    /// `hold_line` for a line that is already a message.
    pub(in crate::app) fn hold_message(&mut self, message: Message) {
        let line = self.next_line();
        self.held.push(Held {
            message,
            drawn: false,
            line,
            source: frank_types::hook::PromptSource::Interactive,
        });
    }

    /// Holds a line the draining daemon refused. Its user row is already up, so it goes out again on the
    /// link's return without a second row. It goes back at the number it was typed with, so a refusal
    /// that arrives after a later line was typed does not put it behind that line; a line sent without
    /// a number takes the next one, as the newest line.
    pub(in crate::app) fn resend_line(
        &mut self,
        text: String,
        images: Vec<frank_types::ImageContent>,
        line: Option<u64>,
        source: frank_types::hook::PromptSource,
    ) {
        let line = line.unwrap_or_else(|| self.next_line());
        let at = self.held.partition_point(|held| held.line < line);
        let message = Message::from_images(&text, images);
        self.held.insert(at, Held { message, drawn: true, line, source });
    }

    /// Holds the line the user typed into a box the link cannot take: the box clears, so the next line
    /// can be typed, and one warning says what happened. Its row goes up when the line is sent.
    pub(in crate::app) fn hold_typed(&mut self) {
        if let Some((text, images)) = self.state.take_message() {
            self.state.persist_prompt(&text);
            if !self.held.iter().any(|held| held.message.text() == text) {
                self.state.push_warning(
                    "the daemon is down; the line is held and sends when it answers".to_owned(),
                );
            }
            self.hold_line(text, images);
        }
    }

    /// Sends the first held line the link can take, one per pass, in typed order. Returns the step a
    /// turn the line led into ended with, so the caller spends that pass; `None` means the line waits
    /// and the pass carries on.
    pub(in crate::app) async fn send_held(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Option<Next>> {
        // A message sent while a compaction held the chat runs now, before anything else the
        // pass would do: a deferred `/new` typed during the same compaction must not switch
        // the session out from under the line it held. A reattach may find the daemon still
        // running a turn, and a plain prompt is refused during one, so the line probes first, as a
        // typed line does: a busy session takes it into that turn. A failed probe or queue keeps
        // the line in `held`, with its pictures, and shows the error; the box is not touched.
        if self.held.is_empty() {
            self.resend_at = None;
            self.drain_noted = false;
            return Ok(None);
        }
        // A held line goes out only while the link is attached: a rejoin runs with the link
        // reconnecting, and its connection has no session bound yet, so a send in that window
        // answers `no session is open on this connection`.
        if chat.link() != Link::Attached
            || chat.is_cut()
            || self.resend_at.is_some_and(|at| std::time::Instant::now() < at)
        {
            return Ok(None);
        }
        let probed = chat.is_streaming().await;
        // A rejoin the probe made is drawn here, where it happened, not by the turn the line leads into.
        self.draw_taken_rejoin(chat);
        match probed {
            Err(error) => {
                self.state.push_error(format!("{error:#}"));
                Ok(None)
            }
            Ok(true) => {
                // A command's own prompt (`/loop`, an extension command) waits for the turn to end:
                // a steer into a running turn carries no source, so the daemon would read it as
                // text the user typed.
                if self.held[0].source != frank_types::hook::PromptSource::Interactive {
                    return Ok(None);
                }
                let message = self.held[0].message.clone();
                let (text, images) = (message.text(), message.into_images());
                match self
                    .queue_text(chat, &text, images, self.prefs.busy_enter)
                    .await
                {
                    Ok(()) => {
                        self.held.remove(0);
                        self.state.follow_foreign_turn();
                        self.turn(chat, Prompt::Notice(Vec::new()), keys)
                            .await
                            .map(Some)
                    }
                    Err(error) => {
                        self.state.push_error(error);
                        Ok(None)
                    }
                }
            }
            Ok(false) => {
                let Held { message, drawn, line, source } = self.held.remove(0);
                let (text, images) = (message.text(), message.into_images());
                if !drawn {
                    // A line he typed is his; a command's own prompt held while the link was down is not.
                    if source == frank_types::hook::PromptSource::Interactive {
                        self.state.push_user(&text);
                    } else {
                        self.state.push_harness_user(&text);
                    }
                    self.state.attach_pasted_images(&images);
                }
                self.state.fx_on_newest(FxSurface::NewMessage);
                // The line keeps the number it was typed with, so a drain that refuses it puts it
                // back ahead of the later lines typed while it was out.
                self.sending_line = Some(line);
                let attached = frank_headless::run::expand_chat_mentions(
                    &text,
                    self.prefs.folder_mention_max_entries,
                    &self.prefs.read,
                    self.prefs.tools,
                );
                let mut images = images;
                images.extend(attached.images);
                self.turn(
                    chat,
                    Prompt::Text(
                        attached.text,
                        images,
                        source,
                    ),
                    keys,
                )
                .await
                .map(Some)
            }
        }
    }

    /// A run that did not land puts the messages sent during it back into the input box, ahead of
    /// any draft the user started since, joined the way the dequeue restore joins queued lines, so
    /// nothing typed is lost or glued on, even while a picker's query holds the box. A line a
    /// draining daemon refused already has its row, so it keeps its place in the queue instead of
    /// going back into the box as a second row.
    pub(in crate) fn restore_held(&mut self) {
        let (typed, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|held| !held.drawn);
        self.held = kept;
        if !typed.is_empty() {
            self.state.edit_draft(|state| {
                let messages = typed.into_iter().map(|held| held.message).collect();
                state.put_back(messages, "\n\n");
            });
        }
    }
}
