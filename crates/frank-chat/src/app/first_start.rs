//! The first screen a person sees when nothing on this machine is signed in: the lines a person can
//! sign in with, a try that asks the chosen model for one reply, and the failures in plain words.

use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use anyhow::Result;
use frank_commands::first_start::{self, Choice, Reply, Trouble, Way};
use frank_ai::oauth::login::Pasted;
use frank_fmt::text::fill;
use frank_runtime::runtime::setup::Setup;
use frank_settings::chat::ChatSettings;
use frank_theme::chat_theme;
use frank_tui::terminal::Tui;
use frank_tui::wordmark::Header;
use frank_tui_chat::chat::{
    Busy, BusyPhase, Entry, Look, SelectItem, SelectList, StartupBlock, draw,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyModifiers};
use tokio::sync::mpsc;

use super::clock::{frame_period, frame_timer, spinner_frame};
use super::render::startup_palette;
use super::starting::{Frame, pre_session_screen, pre_session_state};
use super::super::prefs::ChatPrefs;
use super::super::state::ChatState;
use crate::keys::key_id;

/// Where the first screen is: the list of lines, the key line, or a try that is running.
enum Mode {
    List,
    /// The key line, with the key typed so far. The key is never drawn, only one bullet a character.
    Key { typed: String },
    /// A try in progress; `what` is the status row.
    Working { what: String },
}

/// What a try asks the chosen line for: its own model, a typed key, or the browser or code sign-in.
enum Attempt {
    Take,
    Key(String),
    SignIn,
}

/// How a try ended.
enum Ended {
    Result(Result<Reply, Trouble>),
    /// Esc during the try: the list comes back.
    Back,
    /// Ctrl-C or Ctrl-D during the try, or the input closed.
    Quit,
}

/// Runs the first screen until a line answers with a reply, or the person leaves. `None` is the
/// person leaving: Esc on the list, or Ctrl-C or Ctrl-D anywhere.
pub(in crate::app) async fn run(
    terminal: &mut Tui,
    keys: &mut mpsc::UnboundedReceiver<Event>,
    look: &Look,
    prefs: &ChatPrefs,
    texts: &chat_theme::Look,
    header: Header<'_>,
    setup: &Setup,
) -> Result<Option<Reply>> {
    let mut choices = first_start::choices(setup).await?;
    let mut state = pre_session_state(prefs, texts);
    state.push_notice(texts.first_start_welcome.clone());
    let welcome = state.entries.len();
    let began = Instant::now();
    let mut tick = frame_timer(frame_period(setup.loaded.settings.get::<ChatSettings>()));
    let startup = prefs.startup_wordmark.then(|| StartupBlock {
        header,
        palette: startup_palette(look),
    });
    let max_visible = look.picker_max_visible;
    let mut at = 0;
    let mut list = choice_list(&choices, max_visible, at, &texts.first_start_list_hint);
    let mut mode = Mode::List;
    let mut attempt = Attempt::Take;
    loop {
        let key_line = match &mode {
            Mode::Key { typed } => vec![format!(
                "{}{}",
                texts.first_start_key_prompt,
                "\u{2022}".repeat(typed.chars().count())
            )],
            _ => Vec::new(),
        };
        let cursor = (0, key_line.first().map_or(0, |line| line.chars().count()));
        let working = match &mode {
            Mode::Working { what } => Some(what.clone()),
            _ => None,
        };
        let busy = working.as_ref().map(|_| busy_frame(began, look));
        paint(
            terminal,
            look,
            &state,
            prefs,
            Frame {
                startup,
                input: &key_line,
                cursor,
                busy,
                hint: working.as_deref(),
                popup: matches!(mode, Mode::List).then_some(&list),
            },
        )?;
        match &mode {
            Mode::List | Mode::Key { .. } => {
                let Some(event) = keys.recv().await else {
                    return Ok(None);
                };
                match event {
                    Event::Key(key) => {
                        let id = key_id(&key);
                        if matches!(id.as_deref(), Some("ctrl+c" | "ctrl+d")) {
                            return Ok(None);
                        }
                        if matches!(mode, Mode::List) {
                            match id.as_deref() {
                                Some("escape") => return Ok(None),
                                Some("up") => list.move_up(),
                                Some("down") => list.move_down(),
                                Some("enter") => {
                                    at = list.selected_index();
                                    state.entries.truncate(welcome);
                                    let choice = &choices[at];
                                    if choice.found.is_some() || matches!(choice.way, Way::Local) {
                                        attempt = Attempt::Take;
                                        mode = Mode::Working {
                                            what: fill(
                                                &texts.first_start_asking,
                                                &[("title", choice.title.as_str())],
                                            ),
                                        };
                                    } else if let Way::Key { page } = &choice.way {
                                        if let Some(page) = page {
                                            state.push_notice(fill(
                                                &texts.first_start_key_page,
                                                &[("page", page.as_str())],
                                            ));
                                        }
                                        mode = Mode::Key {
                                            typed: String::new(),
                                        };
                                    } else {
                                        attempt = Attempt::SignIn;
                                        mode = Mode::Working {
                                            what: texts.first_start_browser.clone(),
                                        };
                                    }
                                }
                                _ => {}
                            }
                        } else if let Mode::Key { typed } = &mut mode {
                            if let KeyCode::Char(c) = key.code
                                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                            {
                                typed.push(c);
                            } else {
                                match id.as_deref() {
                                    Some("escape") => {
                                        state.entries.truncate(welcome);
                                        mode = Mode::List;
                                    }
                                    Some("backspace") => {
                                        typed.pop();
                                    }
                                    Some("enter") if !typed.is_empty() => {
                                        attempt = Attempt::Key(typed.trim().to_owned());
                                        at = list.selected_index();
                                        mode = Mode::Working {
                                            what: fill(
                                                &texts.first_start_asking,
                                                &[("title", choices[at].title.as_str())],
                                            ),
                                        };
                                    }
                                    Some("enter") => {
                                        replace_error(&mut state, first_start::NO_KEY.to_owned());
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Event::Paste(text) => {
                        if let Mode::Key { typed } = &mut mode {
                            typed.extend(text.chars().filter(|c| !matches!(c, '\r' | '\n')));
                        }
                    }
                    _ => {}
                }
            }
            Mode::Working { what } => {
                let what = what.clone();
                let (notice_tx, mut notices) = mpsc::unbounded_channel::<String>();
                let mut on_notice = move |line: &str| {
                    let _ = notice_tx.send(line.to_owned());
                };
                // The lines typed while a sign-in waits go to the sign-in, which takes a pasted address or code.
                let (paste_tx, mut pasted) = mpsc::unbounded_channel::<String>();
                let mut typed = String::new();
                let mut trial = attempt_future(
                    setup,
                    &choices[at],
                    &attempt,
                    &mut on_notice,
                    &mut pasted,
                );
                let ended = loop {
                    let input = match &attempt {
                        Attempt::SignIn => vec![typed.clone()],
                        _ => Vec::new(),
                    };
                    let cursor = (0, input.first().map_or(0, |line| line.chars().count()));
                    paint(
                        terminal,
                        look,
                        &state,
                        prefs,
                        Frame {
                            startup,
                            input: &input,
                            cursor,
                            busy: Some(busy_frame(began, look)),
                            hint: Some(what.as_str()),
                            popup: None,
                        },
                    )?;
                    tokio::select! {
                        out = trial.as_mut() => break Ended::Result(out),
                        event = keys.recv() => match event {
                            None => break Ended::Quit,
                            Some(Event::Key(key)) => {
                                let id = key_id(&key);
                                let signing_in = matches!(attempt, Attempt::SignIn);
                                match id.as_deref() {
                                    Some("escape") => break Ended::Back,
                                    Some("ctrl+c" | "ctrl+d") => break Ended::Quit,
                                    Some("enter") if signing_in && !typed.is_empty() => {
                                        let _ = paste_tx.send(std::mem::take(&mut typed));
                                    }
                                    Some("backspace") => {
                                        typed.pop();
                                    }
                                    _ => {
                                        if let KeyCode::Char(c) = key.code
                                            && signing_in
                                            && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                                        {
                                            typed.push(c);
                                        }
                                    }
                                }
                            }
                            Some(Event::Paste(text)) => {
                                if matches!(attempt, Attempt::SignIn) {
                                    typed.extend(text.chars().filter(|c| !matches!(c, '\r' | '\n')));
                                }
                            }
                            Some(_) => {}
                        },
                        Some(line) = notices.recv() => state.push_notice(line),
                        _ = tick.tick() => {}
                    }
                };
                // The try's borrows of the choices end here, before a refusal changes one.
                drop(trial);
                match ended {
                    Ended::Quit => return Ok(None),
                    Ended::Back => {
                        state.entries.truncate(welcome);
                        mode = Mode::List;
                    }
                    Ended::Result(Ok(reply)) => return Ok(Some(reply)),
                    Ended::Result(Err(trouble)) => {
                        replace_error(&mut state, trouble.message);
                        let retry_key = match &attempt {
                            Attempt::Key(typed) => Some(typed.clone()),
                            _ => None,
                        };
                        mode = match retry_key {
                            Some(typed) if !trouble.refused => Mode::Key { typed },
                            Some(_) => Mode::Key {
                                typed: String::new(),
                            },
                            None => {
                                if trouble.refused && choices[at].found.is_some() {
                                    choices[at].found = None;
                                }
                                list = choice_list(&choices, max_visible, at, &texts.first_start_list_hint);
                                Mode::List
                            }
                        };
                    }
                }
            }
        }
    }
}

/// The lines of the first screen: one row a choice, with its title and the words beside it, and the
/// hint row under them. The line at `at` is selected.
fn choice_list(choices: &[Choice], max_visible: usize, at: usize, hint: &str) -> SelectList {
    let items = choices
        .iter()
        .map(|choice| SelectItem {
            value: choice.id.clone(),
            label: choice.title.clone(),
            description: Some(choice.note()),
            hint: None,
            directory: false,
        })
        .collect();
    let mut list = SelectList::new(items, max_visible).with_hint(hint.to_owned());
    list.select_index(at);
    list
}

/// The try a line runs for `attempt`, boxed because the three kinds differ.
fn attempt_future<'a>(
    setup: &'a Setup,
    choice: &'a Choice,
    attempt: &'a Attempt,
    on_notice: &'a mut (dyn FnMut(&str) + Send),
    paste: &'a mut Pasted,
) -> Pin<Box<dyn Future<Output = Result<Reply, Trouble>> + 'a>> {
    match attempt {
        Attempt::Take => Box::pin(first_start::take(setup, choice)),
        Attempt::Key(key) => Box::pin(first_start::with_key(setup, choice, key)),
        Attempt::SignIn => Box::pin(first_start::sign_in(setup, choice, on_notice, paste)),
    }
}

/// The spinner of the status row, timed from when the screen opened.
fn busy_frame(began: Instant, look: &Look) -> Busy<'static> {
    Busy {
        frame: spinner_frame(began.elapsed(), look),
        elapsed_secs: 0,
        phase: BusyPhase::Thinking,
        stops_reply: true,
        hint: "",
        live: None,
    }
}

/// Replaces the newest error row, so only one error shows on the screen.
fn replace_error(state: &mut ChatState, text: String) {
    if let Some(at) = state
        .entries
        .iter()
        .rposition(|entry| matches!(entry, Entry::Error { .. }))
    {
        state.entries.remove(at);
    }
    state.push_error(text);
}

/// Draws one frame of the first screen.
fn paint(
    terminal: &mut Tui,
    look: &Look,
    state: &ChatState,
    prefs: &ChatPrefs,
    frame: Frame<'_>,
) -> Result<()> {
    let screen = pre_session_screen(state, prefs, look, frame);
    terminal.draw(|out| {
        draw(out, &screen, look, "", "", "");
    })?;
    Ok(())
}
