//! The frame a chat paints while its first connection to the daemon is opening: the startup logo, a
//! status row that spins, and the note that the daemon is busy when a call times out.

use std::pin::pin;
use std::time::{Duration, Instant};

use anyhow::Result;
use frank_chat_remote::daemon_target::{OpenPhase, StartPhase};
use frank_chat_remote::remote::SLOW_NOTE;
use frank_theme::chat_theme;
use frank_tui::fx::{FxRunner, FxSurface};
use frank_tui::terminal::Tui;
use frank_tui::wordmark::Header;
use frank_tui_chat::chat::{
    Busy, BusyPhase, ChatScreen, IssueShape, Look, SelectList, StartupBlock, draw,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind};
use tokio::sync::mpsc;

use super::keys::typed_char;

use super::clock::{frame_timer, spinner_frame};
use super::render::startup_palette;
use super::super::keymap::Action;
use super::super::look_map;
use super::super::prefs::ChatPrefs;
use super::super::state::ChatState;

/// What the starting frame shows while it waits: the startup logo header, the status text, whether
/// the glyph and the effect move, and the effect's frame period (`panel.fxFrameMs`, never faster than
/// `chat.redrawFps`, as the chat's own effects).
pub(in crate::app) struct Starting<'a> {
    pub(in crate::app) text: &'a str,
    /// The start's phase: a daemon call that times out shows `SLOW_NOTE` in place of `text`.
    pub(in crate::app) phase: &'a StartPhase,
    pub(in crate::app) motion: bool,
    pub(in crate::app) fx_frame: Duration,
    pub(in crate::app) header: Header<'a>,
}

/// The parts of a frame drawn before any session exists that differ from screen to screen.
pub(in crate::app) struct Frame<'a> {
    pub(in crate::app) startup: Option<StartupBlock<'a>>,
    pub(in crate::app) input: &'a [String],
    pub(in crate::app) cursor: (usize, usize),
    pub(in crate::app) busy: Option<Busy<'a>>,
    pub(in crate::app) hint: Option<&'a str>,
    pub(in crate::app) popup: Option<&'a SelectList>,
}

/// The throw-away state a frame drawn before any session paints from. It holds no session, and it
/// carries the chat's texts and design.
pub(in crate::app) fn pre_session_state(prefs: &ChatPrefs, texts: &chat_theme::Look) -> ChatState {
    let mut state = ChatState::new(
        prefs.timestamp_zone,
        String::new(),
        prefs.scroll_page_overlap_rows,
        prefs.keys.label(Action::Interrupt),
    );
    state.set_texts(texts.clone());
    state.set_redesign(prefs.design == frank_settings::ChatDesign::Redesign);
    state
}

/// The chat screen a frame drawn before any session paints: the throw-away `state`'s transcript and
/// footer, with the parts of the frame that differ given in `frame`.
pub(in crate::app) fn pre_session_screen<'a>(
    state: &'a ChatState,
    prefs: &ChatPrefs,
    look: &Look,
    frame: Frame<'a>,
) -> ChatScreen<'a> {
    let dequeue = prefs.keys.label(Action::Dequeue);
    let promote = prefs.keys.label(Action::Promote);
    ChatScreen {
        entries: state.drawn_entries(),
        startup: frame.startup,
        entry_revs: state.entry_revs(),
        turn_folds: &[],
        turn_lines: &[],
        input: frame.input,
        input_keywords: state.keyword_ranges(),
        cursor: frame.cursor,
        input_scroll: state.input.view_scroll(),
        vim: None,
        busy: frame.busy,
        hint: frame.hint,
        expanded_thinking: false,
        // No key opens a fold before the session starts, so a long error shows whole.
        expanded_bodies: true,
        footer: state.footer(
            &look_map::footer_token_format(&look.footer),
            look.theme.footer.prefill_floor_ms,
            look.theme.footer.decode_floor_ms,
        ),
        pending: state.pending_rows(&dequeue, &promote),
        popup: frame.popup,
        popup_files: false,
        scroll: &state.scroll,
        earlier: false,
        tree: None,
        ask: None,
        approval: None,
        panel: None,
        btw_card: None,
        issue_card: None,
        issue_shape: IssueShape::default(),
        side_strip: None,
        composer_focused: true,
        fx: frank_tui::fx::FxAnchors::default(),
        selection: None,
    }
}

/// Applies one event that arrives while the start screen waits. The input line shows what a typed
/// character, a backspace, a paste, Enter or a newline key does to it. Every event is also kept in `taken`,
/// in arrival order: the chat replays them through its own key handling once the session attaches, so each
/// one does what it does on the chat (a command runs, a newline key inserts a newline, an edit lands in order).
fn start_key(state: &mut ChatState, taken: &mut Vec<Event>, event: Event) {
    match &event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if let Some(c) = typed_char(key) {
                state.input.insert_char(c);
            } else {
                match key.code {
                    KeyCode::Backspace => state.input.backspace(),
                    KeyCode::Enter if key.modifiers.is_empty() => {
                        state.take_input_text();
                    }
                    KeyCode::Enter => state.input.insert_newline(),
                    _ => {}
                }
            }
        }
        Event::Paste(text) => state.input.insert_text(text),
        _ => {}
    }
    taken.push(event);
}

/// Paints the frame a chat opens on while `work` runs: no transcript, the input box, the footer and a
/// status row that spins with `waiting.text`. The daemon can take seconds to start, or to be replaced
/// on a new build, and a frame that never moves reads as a dead terminal. The glyph steps every
/// `spinnerIntervalMs` on the runtime's timer, like the turn's spinner, and `panel.motion` off freezes
/// the glyph and the effect. The frame repaints every `waiting.fx_frame`: the glyph follows the clock, so it still
/// steps every `spinnerIntervalMs`, and the startup effect on the logo rows moves at the effect's period.
/// With `panel.motion` off it still repaints whenever the status text changes, because the note that the
/// daemon is busy is information and not animation, and a start that waits would otherwise show the old text.
/// The runner comes back with what `work` returns, so the chat's first frame carries on the same effect.
/// The session's own frame replaces this one after it. Keys typed while it waits go to the input line as they
/// are typed, and the line is drawn once per batch of keys that arrived together. The events come back in
/// arrival order for the chat to replay.
/// Sources: jcode `crates/jcode-tui/src/tui/app/remote/reconnect.rs` (the WaitingForReload status) and
/// oh-my-pi `packages/coding-agent/src/modes/interactive-mode.ts` (Loader).
pub(in crate::app) async fn while_starting<T>(
    terminal: &mut Tui,
    look: &Look,
    prefs: &ChatPrefs,
    texts: &chat_theme::Look,
    waiting: Starting<'_>,
    mut fx: FxRunner,
    keys: &mut mpsc::UnboundedReceiver<Event>,
    work: impl std::future::Future<Output = T>,
) -> Result<(T, FxRunner, Vec<Event>)> {
    let mut state = pre_session_state(prefs, texts);
    let began = Instant::now();
    let mut tick = frame_timer(waiting.fx_frame);
    let startup = prefs.startup_wordmark.then(|| StartupBlock {
        header: waiting.header,
        palette: startup_palette(look),
    });
    fx.trigger(FxSurface::Startup);
    let mut work = pin!(work);
    // What is on the terminal now. The phase is information, not animation, so `panel.motion` off still
    // repaints when it changes; only the glyph and the effect stay frozen.
    let mut drawn: Option<OpenPhase> = None;
    let mut taken = Vec::new();
    let mut typed = false;
    loop {
        let phase = waiting.phase.get();
        if waiting.motion || drawn != Some(phase) || typed {
            typed = false;
            drawn = Some(phase);
            let hint = match phase {
                OpenPhase::Opening => waiting.text,
                OpenPhase::DaemonBusy => SLOW_NOTE,
            };
            let elapsed = if waiting.motion {
                began.elapsed()
            } else {
                Duration::ZERO
            };
            let screen = pre_session_screen(
                &state,
                prefs,
                look,
                Frame {
                    startup,
                    input: state.input.lines(),
                    cursor: state.input.cursor(),
                    busy: Some(Busy {
                        frame: spinner_frame(elapsed, look),
                        elapsed_secs: 0,
                        phase: BusyPhase::Thinking,
                        stops_reply: true,
                        hint: "",
                        live: None,
                    }),
                    hint: Some(hint),
                    popup: None,
                },
            );
            terminal.draw(|frame| {
                if let Some(view) = draw(frame, &screen, look, "", "", "") {
                    fx.process(frame.buffer_mut(), &view.fx, Instant::now());
                }
            })?;
        }
        tokio::select! {
            out = &mut work => {
                // Keys still queued were typed after the ones read, so they follow those in order.
                while let Ok(event) = keys.try_recv() {
                    taken.push(event);
                }
                return Ok((out, fx, taken));
            }
            Some(event) = keys.recv() => {
                start_key(&mut state, &mut taken, event);
                while let Ok(event) = keys.try_recv() {
                    start_key(&mut state, &mut taken, event);
                }
                typed = true;
            }
            _ = tick.tick() => {}
        }
    }
}
