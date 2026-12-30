mod frame_keep;

use super::super::input;
use super::super::keymap::Action;
use super::super::quit_confirm::Guarded;
use super::super::remote::RemoteChat as Chat;
use super::super::state::{ChatState, Overlay};
use super::clock::phase_frame;
use frame_keep::keep_frame;
use super::stall::HudFacts;
use super::trace::start_trace;
use anyhow::Context;
use anyhow::Result;
use frank_lanes::children::ChildStatus;
use frank_settings::fx::FxPresetsSettings;
use frank_tui::fx::CardLoop;
use frank_tui::terminal;
use frank_tui::utils::fill_template;
use frank_tui::wordmark::{Header, Palette};
use frank_tui_chat::approval_row::ApprovalRow;
use frank_tui_chat::chat::look::PanelBackdrop;
use frank_tui_chat::chat::model::{Entry, ToolStatus};
use frank_tui_chat::chat::panel::chat_area;
use frank_tui_chat::chat::vim::VimMode;
use frank_tui_chat::chat::screen::{draw_pinned, in_view_entry, pinned_card::{LiveChild, cards_of}};
use frank_tui_chat::chat::tsp_parts;
use frank_tui_chat::chat::{Busy, ChatScreen, MAIN_VIEW, PanelMode, StartupBlock, transcript};
use frank_fmt::text::fill;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::Event;
use ratatui::style::Color;
use ratatui::text::Line;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[path = "render_moved.rs"]
mod render_moved;
use render_moved::paint_effects;

/// The startup wordmark's colours from `look`. The frame and a copy both draw the block with these.
pub(super) fn startup_palette(look: &frank_tui_chat::chat::Look) -> Palette {
    let [r, g, b] = look.theme.startup_wordmark;
    Palette {
        mark: Color::Rgb(r, g, b),
        dim: Color::Indexed(look.theme.select_description),
    }
}

thread_local! {
    /// The hash of the buffer the last frame handed to the terminal, from either draw site.
    static LAST_FRAME: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Whether `FRANK_DRAW_IO=1` asks for the draw-path counts, read once per process.
fn draw_io_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("FRANK_DRAW_IO").as_deref() == Ok("1"))
}

/// Counts a frame whose buffer equals the previous frame's (`draw_unchanged`). It only observes:
/// the frame is drawn either way. Nothing is hashed unless `FRANK_DRAW_IO=1`. `counts` is true for
/// a full frame, the frames `frames=` counts; an effect frame replaces the last hash but is not
/// counted, so both counters cover the same frames.
fn note_frame(buffer: &Buffer, counts: bool) {
    if !draw_io_on() {
        return;
    }
    let mut hasher = DefaultHasher::new();
    buffer.hash(&mut hasher);
    let hash = hasher.finish();
    if LAST_FRAME.with(|last| last.replace(Some(hash))) == Some(hash) && counts {
        super::super::state::footer::draw_unchanged();
    }
}

/// The status row hint, the `/add` prompt, the pending-row key labels and the held call of
/// one frame. `render` draws from these and `chat_rows` (panel.rs) counts their rows.
pub(super) struct ChromeInputs {
    pub(super) hint: Option<String>,
    pub(super) add_provider: Option<String>,
    pub(super) dequeue: String,
    pub(super) promote: String,
    /// The approve, deny and interrupt key labels of the approval row.
    approval_keys: [String; 3],
    /// The input box holds a draft.
    draft: bool,
    /// The approval card is open to its full height (the expand key).
    approval_expanded: bool,
    /// The held call's number, the calls behind it, its tool, its argument rows and its requester.
    held_call: Option<(usize, usize, String, Vec<String>, Option<String>)>,
}

impl ChromeInputs {
    /// The lines the composer shows. The `/add` flow owns the composer line while it is
    /// open, so the typed key never reaches the input buffer, where a send or a history entry could
    /// pick it up.
    pub(super) fn composer<'a>(&'a self, input: &'a [String]) -> &'a [String] {
        self.add_provider.as_ref().map_or(input, std::slice::from_ref)
    }

    /// The approval row above the input box, `None` while no call waits.
    pub(super) fn approval_row(&self) -> Option<ApprovalRow<'_>> {
        self.held_call
            .as_ref()
            .map(|(number, queued, tool_name, body, requester)| ApprovalRow {
                number: *number,
                queued: *queued,
                tool_name,
                body,
                requester: requester.as_deref(),
                draft: self.draft,
                approve_key: &self.approval_keys[0],
                deny_key: &self.approval_keys[1],
                interrupt_key: &self.approval_keys[2],
                expanded: self.approval_expanded,
            })
    }
}

/// The effect state one frame paints with: the card loops, the ask picker's preview loop, and the
/// settings they start from.
struct CardFx<'a> {
    loops: &'a mut Vec<(String, CardLoop)>,
    preview: &'a mut Option<(String, CardLoop)>,
    motion: bool,
    frame: Duration,
    presets: &'a FxPresetsSettings,
    colour: u8,
}

impl super::Ui<'_> {
    /// `busy` is whether the chat is busy, so the status row carries the busy line.
    pub(super) fn chrome_inputs(&self, busy: bool) -> ChromeInputs {
        let now = Instant::now();
        let hint = self
            .quit
            .armed(now)
            .then(|| {
                let texts = self.state.texts();
                let hint = if busy {
                    &texts.quit_busy_hint
                } else {
                    &texts.quit_hint
                };
                fill(hint, &[("key", &self.prefs.keys.label(Action::Quit))])
            })
            .or_else(|| {
                self.child_flash
                    .as_ref()
                    .filter(|(_, until)| now < *until && self.state.read_only_mark().is_some())
                    .map(|(text, _)| text.clone())
            })
            .or_else(|| {
                self.copy_flash
                    .as_ref()
                    .filter(|(_, until)| now < *until)
                    // An approval that opened inside the interrupt key's two-press window takes the
                    // next press to deny its call, so the hint that the press stops the reply is not drawn.
                    .filter(|_| {
                        self.state.approval_view().is_none()
                            || !self.quit.waits_for(Guarded::Cancel, now)
                    })
                    .map(|(text, _)| text.clone())
            })
            .or_else(|| {
                // The key-hints row is the idle hint row: while the chat is busy the status row
                // carries the busy line (`{spinner} {label} {seconds}s`), which the hint would
                // otherwise replace.
                if busy || !self.prefs.key_hints {
                    return None;
                }
                let texts = self.state.texts();
                self.prefs
                    .keys
                    .hint_row(&texts.key_hints, &texts.key_hint_separator)
            });
        ChromeInputs {
            hint,
            add_provider: self.state.add_provider.as_ref().map(|flow| flow.prompt_line()),
            dequeue: self.prefs.keys.label(Action::Dequeue),
            promote: self.prefs.keys.label(Action::Promote),
            approval_keys: [
                self.prefs.keys.label(Action::ApprovalApprove),
                self.prefs.keys.label(Action::ApprovalDeny),
                self.prefs.keys.label(Action::Interrupt),
            ],
            draft: !self.state.input.lines().iter().all(String::is_empty),
            approval_expanded: self.state.approval_expanded,
            held_call: self.state.approval_view().map(|view| {
                (
                    view.number,
                    view.queued,
                    view.tool_name.to_owned(),
                    view.body(&self.look.theme.approval_write_summary),
                    view.requester.map(str::to_owned),
                )
            }),
        }
    }

    /// The `/btw` card's lines and the `/issue` card's lines. An `/issue` card and a `/btw` card share one
    /// state and one builder; only the placement differs, so the lines go to the slot the card's kind names.
    #[allow(clippy::type_complexity)]
    pub(super) fn side_cards(&self) -> (Option<Vec<Line<'static>>>, Option<Vec<Line<'static>>>) {
        let card_lines = self.state.btw_card(&self.look.panel);
        if self.state.btw.as_ref().is_some_and(|card| card.issue) {
            (None, card_lines)
        } else {
            (card_lines, None)
        }
    }

    /// Whether the next press of the bound interrupt key closes the side panel popup. Mirrors the
    /// routing of `on_key` (keys.rs) up to the popup close in `panel_key` (panel.rs): each test is a
    /// step that takes the key first. Call it before the frame takes the plan review or annotate view.
    fn interrupt_closes_popup(&self) -> bool {
        let Some(id) = self.prefs.keys.keys(Action::Interrupt).first().map(String::as_str) else {
            return false;
        };
        // The `/add` flow, these overlays and the lane view come before the column.
        if self.state.add_provider.is_some()
            || !matches!(self.state.overlay, Overlay::Closed | Overlay::Settings(_) | Overlay::Complete { .. } | Overlay::Scanning { .. })
            || frank_sidebar::lane_detail::is_open()
        {
            return false;
        }
        // An open ask picker takes the key before the focused column does (on_key skips the column
        // while an ask is open), so nothing here closes under it.
        if self.state.ask.is_some() {
            return false;
        }
        // The focused column keeps a key with no ctrl or alt: Esc backs out or blurs, the rest drive
        // the column. Only the redesign Config page hands its filter keys to `panel_key` first.
        let chord = id.contains("ctrl+") || id.contains("alt+");
        if !chord && frank_sidebar::focused() && super::panel::paints_rows(self.state.sidebar.mode) {
            return self.config_page()
                && matches!(id, "escape" | "backspace" | "enter" | "shift+enter" | "[" | "]");
        }
        // `settings_key`, `ask_key`, `approval_key`, `sidechat_key`, the tree prompts, `popup_key`
        // and `vim_key`, all ahead of `panel_key`.
        let vim_takes = id == "escape" && self.prefs.vim_mode && {
            let vim = self.state.input.vim_view();
            vim.mode != VimMode::Normal || !vim.pending.is_empty()
        };
        !(vim_takes
            || matches!(
                self.state.overlay,
                Overlay::Settings(_)
                    | Overlay::Complete { drawer: false, .. }
                    | Overlay::Scanning { drawer: false, .. }
            )
            || self.state.approval_view().is_some()
            || (self.state.side.focus && self.state.btw.as_ref().is_none_or(|card| card.issue))
            || self.state.tree_custom_pending()
            || self.state.tree_label_pending())
    }

    pub(in crate) fn render(&mut self, chat: &Chat) -> Result<()> {
        // Every loop draws through here, so the Tern events are applied before each draw.
        if frank_tui::tsp::surface_open() {
            self.apply_tern_events();
        }
        // A Tern `earlier` action asked for the older page; `start_load_earlier` needs the chat, which only this has.
        if std::mem::take(&mut self.tern_earlier) {
            self.start_load_earlier(chat);
        }
        let _draw = super::super::state::footer::enter_draw();
        let trace_at = std::time::Instant::now();
        let mut mark = trace_at;
        self.state.set_loaded_keep(self.prefs.transcript_keep_rows);
        if self.state.tail_clipped() && self.state.scroll.is_following() {
            self.state.note_compactions(&chat.control_entries());
            self.state
                .replace_history_with_floor(
                    &chat.history(),
                    None,
                    chat.earlier_messages(),
                    crate::cmd_session::local_message_floor(chat),
                    chat.history_round(),
                );
            self.state.clear_tail_clipped();
        }
        super::stall::step_layout("replace_history", &mut mark);
        // A read-only child's rows are not this chat's.
        let pinned = if !self.pin_task_card || self.state.read_only_session().is_some() {
            Vec::new()
        } else {
            // The roster is settled from the ledger on resume, where a replayed card still says running.
            let running: Vec<LiveChild> = self.state.panel_subagents().iter()
                .filter(|child| child.status == ChildStatus::Running)
                .map(|child| LiveChild { id: child.id.as_str(), lane: child.lane.as_deref(), name: child.name.as_deref() })
                .collect();
            cards_of(self.state.drawn_entries(), &running)
        };
        // A card that settles goes back above a reader who scrolled up, so the reader's rows move down with it.
        if !self.state.scroll.is_following()
            && let Some(view) = &self.viewport
        {
            let offset = self.state.scroll.offset();
            let anchor = view.tops.partition_point(|top| *top <= offset).saturating_sub(1);
            let returned = transcript::rows_returning(MAIN_VIEW, self.state.drawn_entries(), &pinned, anchor);
            if returned > 0 {
                self.state.scroll.set_offset(offset + returned);
            }
        }
        let waiting = self.held.len();
        let link = chat.link().label().map(|label| match waiting {
            0 => label,
            1 => format!("{label}; 1 line waits to send"),
            n => format!("{label}; {n} lines wait to send"),
        });
        self.state.set_daemon_label(link.or_else(|| chat.peer_name()));
        super::stall::step_layout("daemon_label", &mut mark);
        self.refresh_home(chat);
        super::stall::step_layout("refresh_home", &mut mark);
        start_trace("render: home", trace_at);
        // The view is taken first: it writes the Agents cursor, so it needs the chat mutably.
        let panel = self.panel_view();
        super::stall::step_layout("panel_view", &mut mark);
        // While a `/settings` value is typed inline, the input box titles itself with the key.
        let edit_key = match &self.state.overlay {
            Overlay::Settings(picker) => picker.editing_key(),
            _ => None,
        };
        let edit_look;
        let look = match edit_key {
            Some(key) => {
                edit_look = frank_tui_chat::chat::Look {
                    input_edit_key: Some(key.to_owned()),
                    ..self.look.clone()
                };
                &edit_look
            }
            None => &self.look,
        };
        let size = self.terminal.size()?;
        super::stall::note_terminal_size(size, self.layout_log_per_minute);
        super::stall::step_layout("size", &mut mark);
        // The `/issue` popup card paints with the side panel closed too, so it has no view to read.
        let issue_reserve = self.popup_reserve(ratatui::layout::Rect::new(0, 0, size.width, size.height), panel.as_ref());
        let width = size.width;
        let busy_hint = self.state.busy_hint();
        let live = self.state.live_row();
        let busy = self.state.busy_elapsed().map(|elapsed| {
            let phase = self.state.busy_phase();
            Busy {
                frame: phase_frame(elapsed, look, phase),
                elapsed_secs: elapsed.as_secs(),
                phase,
                stops_reply: self.state.stops_reply(),
                hint: &busy_hint,
                live: live.as_ref(),
            }
        });
        super::stall::step_layout("busy", &mut mark);
        // The tree lays out its own header, window and counter row inside the screen's height.
        let tree = self
            .state
            .tree_lines(width, usize::from(size.height))
            .or_else(|| self.state.home_lines(width, look));
        super::stall::step_layout("tree_lines", &mut mark);
        let (btw_card, issue_card) = self.side_cards();
        let popup_closes = self.interrupt_closes_popup();
        let words = chat.magic_words();
        self.state.sync_keywords(&words);
        let mut plan = self.state.take_plan_review();
        let mut annotate = self.state.take_annotate();
        // A clone: the frame paints the view's preview from a copy, so the stored look is never
        // touched and Esc drops the preview with the overlay.
        let studio = match &self.state.overlay {
            Overlay::Studio(view) => Some((**view).clone()),
            _ => None,
        };
        super::stall::step_layout("frame_data", &mut mark);
        let plan_words = &self.app.text_table.tui.plan;
        let chrome = self.chrome_inputs(busy.is_some());
        // While a call waits for approval it is not running and Esc denies it, so the busy row keeps only its
        // spinner and time: a hint drops the phase label and the interrupt cue in both looks.
        let held_seconds = busy
            .filter(|_| chrome.held_call.is_some())
            .map(|busy| tsp_parts::busy_time(busy.elapsed_secs, look));
        let mut fx = self.state.sidebar.fx_take();
        let plan_text = self.state.plan_text();
        let composer = chrome.composer(self.state.input.lines());
        let cursor = match &chrome.add_provider {
            Some(line) => (0, line.chars().count()),
            None => self.state.input.cursor(),
        };
        // The startup wordmark is leading transcript rows, drawn before any card, and it is due only
        // while the chat has no row but notices. The header strings live as long as the screen.
        let wordmark = self.startup_block_strings();
        let startup = wordmark.as_ref().map(|(first, second)| StartupBlock {
            header: Header { first, second },
            palette: startup_palette(look),
        });
        super::stall::step_layout("composer", &mut mark);
        let screen = ChatScreen {
            entries: self.state.drawn_entries(),
            startup,
            // Older messages the daemon holds are offered when none is drawn from a read-only child.
            earlier: self.state.drawn_from() > 0 && self.state.read_only_path().is_none(),
            entry_revs: self.state.entry_revs(),
            turn_folds: self.state.turn_folds(),
            // A read-only child draws no turn lines; the parent's would key to the wrong entries.
            turn_lines: if self.state.read_only_session().is_some() { &[] } else { self.state.entries.turn_lines() },
            input: composer,
            input_keywords: self.state.keyword_ranges(),
            cursor,
            input_scroll: self.state.input.view_scroll(),
            vim: self.prefs.vim_mode.then(|| self.state.input.vim_view()),
            busy,
            hint: chrome.hint.as_deref().or(held_seconds.as_deref()),
            expanded_thinking: self.state.expanded_thinking,
            expanded_bodies: self.state.expanded_bodies,
            footer: self.footer_data(),
            pending: self.state.pending_rows(&chrome.dequeue, &chrome.promote),
            popup: self.state.popup_for_focus(),
            popup_files: self.state.popup_is_files(),
            ask: self.state.ask_view(),
            approval: chrome.approval_row(),
            scroll: &self.state.scroll,
            tree: tree.as_deref(),
            panel: panel.as_ref(),
            btw_card: btw_card.as_deref(),
            issue_card: issue_card.as_deref(),
            issue_shape: self.limits.issue_shape,
            side_strip: self.state.side_strip(&self.look.panel, &self.limits),
            composer_focused: !(frank_sidebar::focused() && super::panel::paints_rows(self.state.sidebar.mode)),
            fx: fx.anchors(),
            selection: self.state.selection,
        };
        super::stall::step_layout("screen", &mut mark);
        // A zero cap writes no line, so the facts are not built at all.
        let hud_facts = panel
            .as_ref()
            .filter(|_| self.layout_log_per_minute > 0)
            .map(|view| {
                (
                    view.mode,
                    view.hud_place,
                    view.hud_cols,
                    view.hud_tabs.join(","),
                )
            });
        let mut painted = None;
        // The latch decides, and a probe that runs again does not change it.
        let native = frank_tui::tsp::surface_open();
        if self.prefs.vim_mode && !native {
            terminal::set_cursor_shape(self.state.input.vim_view().mode.cursor_shape());
        }
        let close_key = self.prefs.keys.label(Action::Interrupt);
        let newline_key = self.prefs.keys.label(Action::Newline);
        let confirm_key = self.prefs.keys.label(Action::Send);
        let cancel_key = self.prefs.keys.label(Action::Interrupt);
        super::stall::step_layout("hud_facts", &mut mark);
        start_trace("render: screen", trace_at);
        // While native, no byte reaches the tty: painted off-screen; resize deferred (`resized` stays pending).
        self.feed_paint();
        super::stall::step_layout("feed_paint", &mut mark);
        // The regular-mode viewport is fixed, so ratatui never resizes it on its own. A size that changed before its
        // resize event arrived counts too: a frame drawn at the old size would move the cursor off its line.
        if !native
            && (std::mem::take(&mut self.resized)
                || self.terminal.get_frame().area().as_size() != size)
        {
            terminal::resize_viewport(&mut self.terminal)?;
        }
        start_trace("render: clear", trace_at);
        super::stall::step_layout("clear_resize", &mut mark);
        self.phase_layout_ms = trace_at.elapsed().as_millis();
        let paint_at = std::time::Instant::now();
        mark = paint_at;
        super::stall::begin_paint();
        // A click moves the strip before the state selection syncs, so a built-in tab painted that is not the
        // one the view was built for gets no rows rather than the previous tab's.
        let view_is_painted =
            frank_sidebar::active_builtin().is_none_or(|id| id == self.state.sidebar.selected_id());
        let panel_footer = !look.footer.segments.is_empty();
        let users: Vec<usize> = screen
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| matches!(entry, Entry::User { .. }).then_some(index))
            .collect();
        super::stall::step_paint("prepare", &mut mark);
        let mut paint = |frame: &mut ratatui::Frame| {
            let step = std::time::Instant::now();
            painted = draw_pinned(
                frame,
                &screen,
                look,
                &newline_key,
                &confirm_key,
                &cancel_key,
                &pinned,
            );
            start_trace("frame: chat", step);
            super::stall::step_paint("chat_body", &mut mark);
            let step = std::time::Instant::now();
            // Painted before the side panel so its popup card stays on top.
            let in_view = painted.as_ref().and_then(|view| {
                in_view_entry(view.top, view.maps.len(), &view.tops, &users)
            });
            frank_tui_chat::chat::sidebar::paint(frame, screen.panel, panel_footer, look, &self.state.sidebar_sections(&chat.tree(), super::panel::workspace_value!(self).as_ref()), in_view);
            if let Some(view) = screen.panel
                && let Some(area) =
                    frank_tui_chat::chat::panel::panel_area(frame.area(), view, panel_footer)
            {
                // Only the docked body ends in the more row; the popup card draws as it did.
                let more = if view.mode == PanelMode::Popup { "" } else { look.panel.theme.panel_todo_card_more.as_str() };
                let dim = ratatui::style::Color::Indexed(look.panel.theme.panel_tab_dim);
                frank_sidebar::set_more_row(more, ratatui::style::Style::default().fg(dim));
                if view.mode == PanelMode::Popup {
                    let card = frank_tui_chat::chat::panel::popup_card(
                        frame.area(),
                        panel_footer,
                        view.chat_rows,
                        view.popup_percent,
                        view.popup_percent,
                    );
                    if look.panel.backdrop == PanelBackdrop::Dim {
                        frank_tui_chat::chat::panel::dim_outside(frame.buffer_mut(), card);
                    }
                    let theme = &look.panel.theme;
                    let template = if popup_closes { &theme.panel_popup_hint } else { &theme.panel_popup_back_hint };
                    let hint = fill_template(
                        &frank_tui_chat::approval_row::drop_unbound(template, &[("close", &close_key)]),
                        &[("close", &close_key)],
                    );
                    frank_sidebar::draw_popup(
                        frame,
                        card,
                        &hint,
                        frank_tui_chat::chat::panel::PANEL_OFFSET,
                        if view_is_painted { &view.rows } else { &[] },
                    );
                } else {
                    let divider =
                        frank_tui_chat::chat::panel::divider_col(frame.area(), view, panel_footer);
                    frame.render_widget(ratatui::widgets::Clear, area);
                    frank_sidebar::draw(frame, area, divider, if view_is_painted { &view.rows } else { &[] });
                }
            } else {
                frank_sidebar::hide();
            }
            // The side panel's popup uses the same centred rect and paints after `draw`, so an
            // `/issue` popup painted inside `draw` would be covered every frame.
            if screen.issue_shape == frank_tui_chat::chat::IssueShape::Popup
                && let Some(lines) = screen.issue_card
            {
                frank_tui_chat::chat::panel::draw_issue_card(
                    frame,
                    frame.area(),
                    lines,
                    &look.panel,
                    screen.issue_shape,
                    panel_footer,
                    issue_reserve,
                );
            }
            start_trace("frame: column", step);
            super::stall::step_paint("side_column", &mut mark);
            let area = chat_area(frame.area(), screen.panel, panel_footer, look);
            if let Some(review) = plan.as_mut() {
                review.paint(
                    frame,
                    area,
                    |width| Self::plan_rows(plan_text, &plan_words.review_empty, look, width),
                    frank_tui_chat::plan_review::PlanWords {
                        title: &plan_words.review_title,
                        position: &plan_words.review_position,
                        footer: &plan_words.review_footer,
                    },
                    look,
                );
            }
            if let Some(view) = &studio {
                view.paint(frame, area, look, &screen.footer);
            }
            if let Some(view) = annotate.as_mut() {
                view.paint(frame, area, look);
            }
            super::stall::step_paint("overlays", &mut mark);
            // The widget frame before any effect: an effect-only frame paints over this copy.
            keep_frame(&mut self.frame_copy, frame.buffer_mut());
            super::stall::step_paint("frame_copy", &mut mark);
            paint_effects(
                frame.buffer_mut(),
                &mut fx,
                painted.as_ref(),
                screen.ask.as_ref().and_then(|ask| ask.preview),
                CardFx {
                    loops: &mut self.running_loops,
                    preview: &mut self.preview_loop,
                    motion: self.preview_motion,
                    frame: self.preview_frame,
                    presets: &self.fx_presets,
                    colour: look
                        .theme
                        .fx_ask_picker
                        .index()
                        .unwrap_or(look.theme.tool_pending),
                },
                |id| {
                    screen.entries.iter().any(|entry| {
                        matches!(entry, Entry::Tool(card) if card.id == id && card.status == ToolStatus::Pending)
                    })
                },
            );
            super::stall::step_paint("effects", &mut mark);
        };
        let drawn = if native {
            // Fresh size: the real terminal's frame area is stale while native (resize deferred).
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(size.width, size.height))?
                .draw(&mut paint)
                .map(|done| note_frame(done.buffer, true))
                .map_err(anyhow::Error::from)
        } else {
            self.terminal
                .draw(&mut paint)
                .map(|done| note_frame(done.buffer, true))
                .map_err(anyhow::Error::from)
        };
        self.state.sidebar.fx_put(fx);
        drawn?;
        if !native {
            terminal::park_cursor(
                &mut self.terminal,
                painted.as_ref().and_then(|view| view.caret),
            )?;
        }
        super::stall::step_paint("terminal_write", &mut mark);
        start_trace("render: draw", trace_at);
        if let Some((mode, place, cols, tabs)) = hud_facts {
            super::stall::layout_log(
                HudFacts {
                    term: (size.width, size.height),
                    mode: mode.id().to_owned(),
                    place: format!(
                        "{:?}",
                        painted
                            .as_ref()
                            .and_then(|view| view.hud_place)
                            .unwrap_or(place)
                    )
                    .to_ascii_lowercase(),
                    cols: usize::from(cols),
                    card: painted.as_ref().and_then(|view| view.hud),
                    unclipped_rows: painted.as_ref().map_or(0, |view| view.hud_unclipped),
                    tabs,
                },
                self.layout_log_per_minute,
            );
        }
        if let (Some(selection), Some(view)) = (self.state.selection, painted.as_ref())
            && selection.generation != view.generation
        {
            self.state.selection = None;
        }
        self.tab_places = painted
            .as_ref()
            .map(|view| view.tabs.clone())
            .unwrap_or_default();
        if let Some(view) = painted.as_ref() {
            self.state.set_jump_tops(view.tops.clone());
        }
        self.viewport = painted;
        self.panel_rect = Some(self.lay_panel(self.column_stamp(size), panel.as_ref()));
        super::stall::step_paint("after_draw", &mut mark);
        self.phase_paint_ms = paint_at.elapsed().as_millis();
        start_trace("render: total", trace_at);
        if !self.hold_stall {
            self.flush_stall();
        }
        if let Some(review) = plan {
            self.state.restore_plan_review(review);
        }
        if let Some(view) = annotate {
            self.state.restore_annotate(view);
        }
        Ok(())
    }
    /// The idle live effect's frame. It paints the effects over the last widget frame, kept before any
    /// effect painted, and runs a full `render` whenever that copy cannot be trusted for this frame: no
    /// copy or view yet, a resize pending, the native surface open, or a terminal size other than the copy's.
    pub(in crate::app) fn render_fx(&mut self, chat: &Chat) -> Result<()> {
        let size = self.terminal.size()?;
        let (Some(kept), Some(view), false) = (
            self.frame_copy.as_ref(),
            self.viewport.as_ref(),
            self.resized,
        ) else {
            return self.render(chat);
        };
        if kept.area.width != size.width
            || kept.area.height != size.height
            || frank_tui::tsp::surface_open()
        {
            return self.render(chat);
        }
        let trace_at = Instant::now();
        let mut fx = self.state.sidebar.fx_take();
        let mut paint = |frame: &mut ratatui::Frame| {
            frame.buffer_mut().content.clone_from_slice(&kept.content);
            if let Some((x, y)) = view.caret {
                frame.set_cursor_position((x, y));
            }
            paint_effects(
                frame.buffer_mut(),
                &mut fx,
                Some(view),
                self.state.ask_view().and_then(|ask| ask.preview),
                CardFx {
                    loops: &mut self.running_loops,
                    preview: &mut self.preview_loop,
                    motion: self.preview_motion,
                    frame: self.preview_frame,
                    presets: &self.fx_presets,
                    colour: self
                        .look
                        .theme
                        .fx_ask_picker
                        .index()
                        .unwrap_or(self.look.theme.tool_pending),
                },
                |id| {
                    self.state.drawn_entries().iter().any(|entry| {
                        matches!(entry, Entry::Tool(card) if card.id == id && card.status == ToolStatus::Pending)
                    })
                },
            );
            // An effect fades a colour across every cell it covers, and most of a card is blank. A
            // blank cell shows no foreground, so one whose glyph, background and modifiers are the
            // kept frame's own takes the kept frame's foreground back: the frame's diff then writes
            // only the cells that can look different, about a third of a full card. jcode's
            // `stream_buffer` repaints only what moved for the same reason.
            let buf = frame.buffer_mut();
            for (cell, clean) in buf.content.iter_mut().zip(&kept.content) {
                if cell.symbol() == " " && cell.bg == clean.bg && cell.modifier == clean.modifier {
                    cell.fg = clean.fg;
                }
            }
        };
        let drawn = self
            .terminal
            .draw(&mut paint)
            .map(|done| note_frame(done.buffer, false))
            .map_err(anyhow::Error::from);
        self.state.sidebar.fx_put(fx);
        drawn?;
        terminal::park_cursor(&mut self.terminal, view.caret)?;
        start_trace("render: fx", trace_at);
        Ok(())
    }

    /// The startup wordmark's header strings, `None` when the wordmark is off or not due. The frame
    /// and a copy both build the block from these, so their rows agree.
    pub(super) fn startup_block_strings(&self) -> Option<(String, String)> {
        (self.prefs.startup_wordmark && self.state.wordmark_due()).then(|| {
            let (name, project, daemon, lanes) = self.state.wordmark_facts();
            (
                format!("F R A N K   /   {name}"),
                format!(
                    "v{} ({})   ·   {project}   ·   {}   ·   {lanes} lane{} running",
                    self.build.version,
                    self.build.sha,
                    daemon.unwrap_or("attached"),
                    if lanes == 1 { "" } else { "s" },
                ),
            )
        })
    }

    /// Opens `$EDITOR` on the draft. A successful edit replaces the draft with the body; a failed
    /// one leaves the draft as it was and shows the reason. `initial` is the draft the editor starts from.
    pub(in crate::app) fn open_editor(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        initial: &str,
    ) -> Result<()> {
        match self.run_editor(chat, keys, initial)? {
            Ok(body) => self.state.input.replace_text(&body),
            Err(line) => self.state.push_error(line),
        }
        Ok(())
    }

    /// Opens the editor on a lane tile's draft. The tile takes the result; the main draft is not touched.
    pub(in crate::app) fn open_lane_editor(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        draft: &str,
    ) -> Result<()> {
        let edited = self.run_editor(chat, keys, draft)?;
        frank_sidebar::lane_detail::edited(edited);
        Ok(())
    }

    /// Hands the terminal to the editor on `initial` and takes it back. The inner result is the
    /// editor's text, or the line that says why there is none.
    fn run_editor(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        initial: &str,
    ) -> Result<Result<String, String>> {
        terminal::suspend();
        let edited = input::edit_draft(initial, &self.prefs.external_editor, terminal::child_stdin());
        let (tx, rx) = mpsc::unbounded_channel::<Event>();
        terminal::resume(
            &mut self.terminal,
            tx,
            self.keyboard_query_timeout,
            self.key_burst_max_bytes,
            self.paste_marker_chars,
            self.native_surface,
        )
        .context("re-entering the terminal")?;
        *keys = rx;
        // `suspend` turned mouse capture off, so the flag is stale until it is pushed again.
        self.mouse = false;
        self.sync_mouse(true);
        // The new terminal holds no previous frame, so a blank cell is never written over the
        // editor's text. Repaint as after a resize, which clears the screen first.
        self.resized = true;
        self.render(chat)?;
        Ok(edited)
    }
}
