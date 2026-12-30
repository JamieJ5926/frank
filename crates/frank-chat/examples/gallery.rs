//! The TUI gallery: every chat component on one screen with sample data, painted by the real
//! painters and the real theme.
//!
//! Shows the side panel with its tabs (old Frank's column), the transcript with tool, todo and
//! agent-message cards, the chat input, the status row, the footer, and the popups (slash-command
//! list, ask picker, approval row). Keys:
//!
//! - `Tab` cycles the focused component; the status row names it and its fx surfaces.
//! - `1`-`4` set the sample state: idle, busy, compacting, error.
//! - `f` cycles the footer's background-activity sample: 0, 1 and 3 kinds running.
//! - `o`, `k` and `v` toggle the popup, the ask picker and the approval row.
//! - `Space` plays the edited surface; `a` plays every component's surface; `s` plays startup.
//! - `[` and `]` step the edited surface through the focused component's surfaces.
//! - `e` and `E` step the edited surface's preset, `p` its part; `c` copies both to every surface;
//!   `l` loops `toolRunning`, the one surface a loop is valid on.
//! - `w` writes each changed surface to its `[fx.<surface>]` row in `settings.toml`.
//! - `i` lists every surface with its preset, part and loop, and the count of unlisted ones.
//! - `r` re-reads the theme and `settings.toml` now. The gallery also polls `<agent dir>/themes/`
//!   and `settings.toml` every key and every tick, so an edit to either repaints without a rebuild.
//!   A file that fails to load keeps what is on screen and shows its error in the transcript.
//!   `r` also restarts the `task` card's replay: its arguments stream in, then its launched rows show.
//! - `q` or `Esc` quits.
//!
//! The theme is the first command-line argument other than `graphs`, or the `theme` setting when none
//! is given. `graphs` starts focus on the graphs component: a line chart and a mermaid flowchart. Run it
//! against a scratch agent directory (`FRANK_CODING_AGENT_DIR`). The keybindings are read once at
//! start. The top bar is drawn in the chat, in the look the theme's `style` names (`pills`, `strip` or `bars`).
//!
//! `COMPONENTS` is the index the theme studio builds on: one row per component with the
//! sample states the gallery shows it in, the theme keys it reads and the fx surfaces it plays.

#![allow(unused_crate_dependencies)]

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use frank_chat::app::sidebar_feed::theme::palette;
use frank_chat::fx_map::fx_config;
use frank_chat::look_map::look_named;
use frank_chat::prefs::ChatPrefs;
use frank_chat::state::stream::painter_body;
use frank_config::text::TextTable;
use frank_lanes::children::{ChildResult, ChildStatus};
use frank_runtime::runtime::setup::Setup;
use frank_settings::Settings;
use frank_settings::fx::{BUILTIN_PRESETS, FxSettings, FxSlotSettings, PART_NAMES};
use frank_settings::panel::PanelSettings;
use frank_settings::save_table_entry;
use frank_sidebar as sidebar;
use frank_theme::chat_theme;
use frank_tui::fx::{FxConfig, FxRunner, FxSurface};
use frank_tui::scroll::ScrollView;
use frank_tui::wordmark::{Header, Palette};
use frank_tui_chat::approval_row::ApprovalRow;
use frank_tui_chat::chat::footer::{
    ActivityKind, FooterActivity, FooterData, GitStatus, UsageBar, UsageReading,
};
use frank_tui_chat::chat::look::BusySpinners;
use frank_tui_chat::chat::model::{
    AgentMessage, AskView, Badge, Busy, BusyPhase, CardBody, ChatScreen, Entry, LaneRow,
    LaneStatus, PendingRows, StartupBlock, TodoRow, TodoStatus, ToolCard, ToolStatus,
};
use frank_tui_chat::chat::panel::{HudPlace, PanelMode, PanelView};
use frank_tui_chat::chat::select_list::{SelectItem, SelectList};
use frank_tui_chat::chat::{Look, screen};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::style::Color;
use ratatui::text::Line;
#[path = "gallery/token_sample.rs"] mod token_sample;
#[path = "gallery/agents_sample.rs"] mod agents_sample;
#[path = "gallery/moved.rs"] mod moved;
const STATES: [&str; 4] = ["idle", "busy", "compacting", "error"];
/// The running background-activity kinds the footer sample shows, cycled with `f`.
const FOOTER_KINDS: [usize; 3] = [0, 1, 3];
/// The `task` call's arguments the `task-spawning` card replays: two items, each with its brief.
const SPAWN_ARGS: &str = "{\"tasks\":[{\"agent\":\"implementer\",\"name\":\"Fix login\",\"task\":\"Read the login handler, find the timeout path and write a test that fails before the fix. Then make the smallest change that passes it and keep the session cookie format unchanged.\"},{\"agent\":\"researcher\",\"name\":\"Trace timeout\",\"task\":\"Trace where a login request waits on the session store, list each timeout it can hit with its file and line, and say which of them the user sees as a hang.\"}]}";
/// Characters of `SPAWN_ARGS` the replay streams per second.
const STREAM_CHARS_PER_SEC: usize = 45;
/// Seconds the finished launch stays on screen before the replay starts again.
const STREAM_HOLD_SECS: u128 = 2;

/// One component the gallery shows: the sample states it is drawn in, the theme keys it reads and
/// the fx surfaces it plays.
struct Component {
    name: &'static str,
    theme_keys: &'static [&'static str],
    states: &'static [&'static str],
    fx: &'static [FxSurface],
}

const COMPONENTS: &[Component] = &[
    Component {
        name: "panel",
        theme_keys: &[
            "panelBorder",
            "panelBody",
            "panelTabDim",
            "panelAgentsProgress",
            "panelHudProgress",
            "panelProgressColour",
            "panelProgressEmptyColour",
            "panelProgressFilledGlyph",
            "panelProgressEmptyGlyph",
            "panelProgressBarWidth",
            "panelProgressRailCells",
            "panelHudStripFormat",
        ],
        states: &["docked"],
        fx: &[
            FxSurface::PanelOpen,
            FxSurface::PanelClose,
            FxSurface::TabSwitch,
        ],
    },
    Component {
        name: "transcript",
        theme_keys: &[
            "assistantLabel",
            "userLabel",
            "userBg",
            "headingColour",
            "timestamp",
            "body",
            "thinking",
            "transcriptGap",
            "scrollbarThumbColour",
        ],
        states: &["user", "reply", "thinking", "error"],
        fx: &[FxSurface::Error, FxSurface::Compaction],
    },
    Component {
        name: "toolCard",
        theme_keys: &[
            "toolKind",
            "toolArg",
            "toolBody",
            "toolMore",
            "toolOk",
            "toolFail",
            "toolPending",
            "toolCancelled",
            "okGlyph",
            "failGlyph",
            "pendingGlyph",
            "diffAdd",
            "diffRemove",
            "diffContext",
        ],
        states: &["pending", "ok", "failed", "cancelled"],
        fx: &[
            FxSurface::ToolDone,
            FxSurface::ToolFailed,
            FxSurface::ToolRunning,
        ],
    },
    Component {
        name: "todoCard",
        theme_keys: &[
            "todoPendingColour",
            "todoInProgressColour",
            "todoDoneColour",
            "todoAbandonedColour",
            "todoBlockedColour",
            "todoPendingMarker",
        ],
        states: &["pending", "inProgress", "done", "abandoned", "blocked"],
        fx: &[FxSurface::ChildFinished],
    },
    Component {
        name: "agentMessage",
        theme_keys: &["agentLabel", "agentMail", "agentRail", "agentVerdicts"],
        states: &["result", "mail"],
        fx: &[FxSurface::NewMessage],
    },
    Component {
        name: "input",
        theme_keys: &[
            "inputBorder",
            "inputBorderNormal",
            "panelBorder",
            "inputTitleColour",
            "inputTitleBold",
            "inputKeyword",
            "inputPromptColour",
        ],
        states: &["draft", "keyword"],
        fx: &[],
    },
    Component {
        name: "statusRow",
        theme_keys: &[
            "spinnerFrames",
            "spinnerColour",
            "busySpinnerColour",
            "busyLabel",
            "busyHint",
            "compactingSpinnerFrames",
            "compactingSpinnerIntervalMs",
            "compactingSpinnerColour",
        ],
        states: &STATES,
        fx: &[FxSurface::Compacting],
    },
    Component {
        name: "footer",
        theme_keys: &["barFilled", "barEmpty", "daemonStatusFormat", "busyColour"],
        states: &["0 running", "1 running", "3 running"],
        fx: &[FxSurface::FooterActivity],
    },
    Component {
        name: "topbar",
        theme_keys: &[
            "modelColour",
            "sessionColour",
            "contextColour",
            "usageColour",
            "lanesColour",
            "buildColour",
            "clockColour",
            "barFilledColour",
            "barEmptyColour",
            "capLeft",
            "capRight",
            "style",
        ],
        states: &["pills", "strip", "bars"],
        fx: &[FxSurface::TopbarUsage],
    },
    Component {
        name: "popup",
        theme_keys: &[
            "selectSelected",
            "selectDescription",
            "selectHintCommand",
            "selectMarker",
        ],
        states: &["open"],
        fx: &[FxSurface::PopupOpen],
    },
    Component {
        name: "graphs",
        theme_keys: &["body"],
        states: &["chart", "flowchart", "pie"],
        fx: &[],
    },
    Component {
        name: "ask",
        theme_keys: &["askSelected", "askRecommended", "askHelp"],
        states: &["single"],
        fx: &[FxSurface::AskPicker],
    },
    Component {
        name: "approval",
        theme_keys: &[
            "approvalTitleColour",
            "approvalKeyColour",
            "approvalHint",
            "approvalWriteSummary",
            "approvalQueued",
        ],
        states: &["waiting"],
        fx: &[],
    },
    Component {
        name: "wordmark",
        theme_keys: &["startupWordmark", "selectDescription"],
        states: &["full"],
        fx: &[FxSurface::Startup],
    },
];

fn main() -> std::io::Result<()> {
    let agent_dir = std::env::var_os("FRANK_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| {
            std::io::Error::other("set FRANK_CODING_AGENT_DIR to a scratch agent directory")
        })?;
    let setup = frank_runtime::runtime::setup::Setup::load(None)
        .map_err(|error| std::io::Error::other(format!("reading settings: {error:#}")))?;
    let (prefs, _) = ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &agent_dir,
        setup.run_off.themes,
    )
    .map_err(|error| std::io::Error::other(format!("chat prefs: {error:#}")))?;
    let theme = std::env::args()
        .skip(1)
        .find(|arg| arg != "graphs" && arg != "usage")
        .unwrap_or_else(|| prefs.theme.clone());
    let (look, fx_theme) = load_look(&prefs, &setup.app.text_table, &agent_dir, &theme)
        .map_err(std::io::Error::other)?;

    let mut terminal = ratatui::init();
    let result = event_loop(
        &mut terminal,
        &Shown {
            prefs: &prefs,
            text: &setup.app.text_table,
            agent_dir: &agent_dir,
            theme: &theme,
            look,
            fx_theme,
            settings: &setup.loaded.settings,
            global_file: &setup.global_file,
        },
    );
    ratatui::restore();
    result
}

/// What the loop reads: the resolved prefs and text, the agent directory and theme name, the look
/// and its fx colours on screen, and the settings the fx rows come from.
struct Shown<'a> {
    prefs: &'a ChatPrefs,
    text: &'a TextTable,
    agent_dir: &'a Path,
    theme: &'a str,
    look: Look,
    fx_theme: chat_theme::Look,
    settings: &'a Settings,
    global_file: &'a Path,
}

/// What the sample screen shows that a fire can raise: the state, the two popups and the footer's
/// running kinds (an index into `FOOTER_KINDS`).
struct Show {
    state: usize,
    popup: bool,
    ask: bool,
    kinds: usize,
}

/// A file's modified time and length.
type Stamp = (Option<SystemTime>, u64);

fn event_loop(terminal: &mut ratatui::DefaultTerminal, shown: &Shown<'_>) -> std::io::Result<()> {
    let themes = shown.agent_dir.join("themes");
    let mut theme_stamps = watch_stamps(&themes);
    let mut settings_stamp = file_stamp(shown.global_file);
    let mut reload_now = false;
    let mut read_error: Option<String> = None;
    let mut inventory = false;
    let mut look = shown.look.clone();
    let mut fx_theme = shown.fx_theme.clone();
    let mut theme_error: Option<String> = None;
    let mut settings = shown.settings.clone();
    let mut saved = settings.get::<FxSettings>().clone();
    let mut note: Option<String> = None;
    let mut runner = FxRunner::default();
    let mut settings_error = apply(&mut runner, &settings, &fx_theme);
    let mut focus = if std::env::args().any(|arg| arg == "graphs") {
        COMPONENTS
            .iter()
            .position(|component| component.name == "graphs")
            .expect("COMPONENTS holds the graphs row")
    } else {
        0
    };
    let mut show = Show {
        state: 0,
        popup: false,
        ask: false,
        kinds: 0,
    };
    let mut approval = false;
    let mut edit = COMPONENTS[0].fx.first().copied();
    let started = Instant::now();
    let mut replay_origin = Instant::now();
    let mut replayed = 0usize;
    let select = sample_select_list();
    agents_sample::publish();
    let panel = token_sample::with_usage(sample_panel());
    let approval_body = ["rm -rf target/debug".to_owned(), "--dry-run".to_owned()];
    let keywords = vec![vec![(0usize, 3usize)]];
    let input = ["Fix the failing gate and re-run the check".to_owned()];
    let mut last_draw = started;
    let mut dirty = true;
    let mut activity_frame = 0usize;
    let mut activity_due = started + Duration::from_millis(look.theme.footer.activity_interval_ms);
    // Whether an effect was live on the previous pass: its last frame must repaint once it ends.
    let mut animating = false;
    loop {
        // The theme and settings reload on their own stamps, so a theme edit keeps unsaved fx edits.
        let theme_now = watch_stamps(&themes);
        let settings_now = file_stamp(shown.global_file);
        let theme_due = reload_now || theme_now != theme_stamps;
        let settings_due = reload_now || settings_now != settings_stamp;
        if theme_due || settings_due {
            reload_now = false;
            if theme_due {
                theme_stamps = theme_now;
                match load_look(shown.prefs, shown.text, shown.agent_dir, shown.theme) {
                    Ok((next, next_fx)) => {
                        look = next;
                        fx_theme = next_fx;
                        theme_error = None;
                    }
                    Err(error) => {
                        theme_error = Some(format!(
                            "the theme did not load, the previous look stays: {error}"
                        ))
                    }
                }
            }
            if settings_due {
                settings_stamp = settings_now;
                read_error = match Setup::load(None) {
                    Ok(setup) => {
                        settings = setup.loaded.settings;
                        saved = settings.get::<FxSettings>().clone();
                        None
                    }
                    Err(error) => Some(format!(
                        "the settings did not load, the previous settings stay: {error:#}"
                    )),
                };
            }
            let fx = apply(&mut runner, &settings, &fx_theme);
            settings_error = read_error.clone().or(fx);
            dirty = true;
        }
        let now = Instant::now();
        if now >= activity_due {
            activity_frame = activity_frame.wrapping_add(1);
            activity_due = now + Duration::from_millis(look.theme.footer.activity_interval_ms);
            if FOOTER_KINDS[show.kinds] > 0 {
                dirty = true;
            }
        }
        let next_tick = runner.next_tick(now);
        if next_tick.is_some() || animating {
            dirty = true;
        }
        animating = next_tick.is_some();
        let secs = started.elapsed().as_secs();
        let replay_ms = replay_origin.elapsed().as_millis();
        if replay_chars(replay_ms) != replayed {
            dirty = true;
        }
        if is_busy(show.state) && last_draw.elapsed() >= Duration::from_secs(1) {
            dirty = true;
        }
        if dirty {
            replayed = replay_chars(replay_ms);
            let busy = busy_for(show.state, secs, &look.busy_spinners);
            let errors = error_rows(&theme_error, &settings_error);
            let readout = {
                let row = &COMPONENTS[focus];
                let fx: Vec<&str> = row.fx.iter().map(|surface| surface.id()).collect();
                let edited = match edit {
                    Some(surface) => {
                        let slot = slot(&settings, surface);
                        let loops = match surface {
                            FxSurface::ToolRunning if slot.r#loop => "on",
                            FxSurface::ToolRunning => "off",
                            _ => "n/a",
                        };
                        format!(
                            "fx {} {}/{} loop {loops}",
                            surface.id(),
                            slot.preset,
                            slot.part
                        )
                    }
                    None => "fx n/a".to_owned(),
                };
                let motion = if settings.get::<PanelSettings>().motion {
                    ""
                } else {
                    " · motion off"
                };
                format!(
                    "gallery · focus {} · {} · states:{} · fx {} · {edited}{motion} · now {} · f footer · r re-read theme",
                    row.name,
                    row.theme_keys.join(" "),
                    row.states.join("/"),
                    if fx.is_empty() {
                        "none".to_owned()
                    } else {
                        fx.join(",")
                    },
                    STATES[show.state]
                )
            };
            // While busy the readout is a transcript row, so the fx surface it names still shows.
            let (hint, notice) = if busy.is_some() {
                (None, Some(Entry::Notice(readout)))
            } else {
                (Some(readout), None)
            };
            let graphs = COMPONENTS[focus].name == "graphs";
            let wordmark_row = COMPONENTS[focus].name == "wordmark";
            look.diagrams = graphs;
            let mut entries = if inventory {
                inventory_entries(&settings, &errors, note.as_deref())
            } else if graphs {
                let mut entries = graph_entries();
                push_tail(&mut entries, &errors, note.as_deref());
                entries
            } else if wordmark_row {
                let mut entries = Vec::new();
                push_tail(&mut entries, &errors, note.as_deref());
                entries
            } else {
                sample_entries(
                    show.state,
                    secs,
                    &errors,
                    note.as_deref(),
                    &fx_theme,
                    replay_ms,
                )
            };
            entries.extend(notice);
            let scroll = ScrollView::new(4);
            let input_scroll = Cell::new(0);
            let approval_row = approval.then(|| sample_approval_row(&approval_body));
            let ask_view = show.ask.then(sample_ask);
            let [r, g, b] = look.theme.startup_wordmark;
            let header = Header {
                first: "F R A N K   /   gallery",
                second: "v0.0.0 (sample)   ·   ~/sample   ·   daemon running   ·   0 lanes running",
            };
            let wordmark_palette = Palette {
                mark: Color::Rgb(r, g, b),
                dim: Color::Indexed(look.theme.select_description),
            };
            let view = ChatScreen {
                entries: &entries,
                startup: if wordmark_row {
                    Some(StartupBlock {
                        header,
                        palette: wordmark_palette,
                    })
                } else {
                    None
                },
                entry_revs: &[],
                turn_folds: &[],
                input: &input,
                input_keywords: &keywords,
                cursor: (0, input[0].chars().count()),
                input_scroll: &input_scroll,
                vim: None,
                busy,
                hint: hint.as_deref(),
                turn_lines: &[],
                expanded_thinking: false,
                expanded_bodies: false,
                footer: footer_for(show.state, FOOTER_KINDS[show.kinds], activity_frame),
                pending: PendingRows {
                    steering: if show.state == 1 {
                        &["keep the gate green".to_owned()]
                    } else {
                        &[]
                    },
                    follow_up: &[],
                    hints: vec![],
                },
                popup: show.popup.then_some(&select),
                popup_files: false,
                scroll: &scroll,
                earlier: false,
                tree: None,
                ask: ask_view,
                approval: approval_row,
                panel: Some(&panel),
                btw_card: None,
                issue_card: None,
                issue_shape: frank_tui_chat::chat::IssueShape::default(),
                side_strip: None,
                composer_focused: true,
                fx: runner.anchors(),
                selection: None,
            };
            sidebar::theme::set_current(palette(&look));
            // The column's strip and body come from the published catalog; publish the classic one first.
            let classic = frank_chat_state::state::Sidebar::default();
            let tabs = classic.registry().column().iter().filter_map(|tab| {
                let std::borrow::Cow::Borrowed(id) = tab.id else { return None };
                // Every classic column tab draws its own body.
                let face = sidebar::ColumnFace::Native;
                Some(sidebar::ColumnTab { id, label: tab.label.clone(), short: tab.label.clone(), face })
            });
            sidebar::set_column_tabs(tabs.collect(), &[], Vec::new());
            let panel_footer = !look.footer.segments.is_empty();
            let newline_key = shown.prefs.keys.label(frank_chat::keymap::Action::Newline);
            let confirm_key = shown.prefs.keys.label(frank_chat::keymap::Action::Send);
            let cancel_key = shown
                .prefs
                .keys
                .label(frank_chat::keymap::Action::Interrupt);
            terminal.draw(|frame| {
                let full = frame.area();
                let painted =
                    screen::draw(frame, &view, &look, &newline_key, &confirm_key, &cancel_key);
                // The docked column and its tabs are old Frank's painter (sidebar), the
                // way the chat app draws them; the strip HUD is drawn by screen::draw itself.
                match panel.mode {
                    PanelMode::Popup => {
                        let card = frank_tui_chat::chat::panel::popup_card(
                            full,
                            panel_footer,
                            0,
                            panel.popup_percent,
                            panel.popup_percent,
                        );
                        if look.panel.backdrop == frank_tui_chat::chat::look::PanelBackdrop::Dim {
                            frank_tui_chat::chat::panel::dim_outside(frame.buffer_mut(), card);
                        }
                        let close_key = shown
                            .prefs
                            .keys
                            .label(frank_chat::keymap::Action::Interrupt);
                        let hint = frank_tui::utils::fill_template(
                            &look.panel.theme.panel_popup_hint,
                            &[("close", &close_key)],
                        );
                        sidebar::draw_popup(
                            frame,
                            card,
                            &hint,
                            frank_tui_chat::chat::panel::PANEL_OFFSET,
                            &[],
                        );
                    }
                    PanelMode::Docked => {
                        if let Some(area) =
                            frank_tui_chat::chat::panel::panel_area(full, &panel, panel_footer)
                        {
                            let divider = frank_tui_chat::chat::panel::divider_col(
                                full,
                                &panel,
                                panel_footer,
                            );
                            frame.render_widget(ratatui::widgets::Clear, area);
                            sidebar::draw(frame, area, divider, &[]);
                        }
                    }
                    _ => {}
                }
                let fx = painted.map(|drawn| drawn.fx);
                if let Some(fx) = &fx {
                    runner.process(frame.buffer_mut(), fx, Instant::now());
                }
            })?;
            last_draw = Instant::now();
            dirty = false;
        }
        let timeout = next_tick.map_or(Duration::from_millis(50), |tick| {
            tick.saturating_duration_since(now)
                .min(Duration::from_millis(50))
        });
        let timeout = timeout.min(activity_due.saturating_duration_since(now));
        let event = if event::poll(timeout)? {
            Some(event::read()?)
        } else {
            None
        };
        if let Some(Event::Resize(..)) = event {
            dirty = true;
        }
        if let Some(Event::Key(key)) = event
            && key.kind == KeyEventKind::Press
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            dirty = true;
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Tab => {
                    focus = (focus + 1) % COMPONENTS.len();
                    edit = COMPONENTS[focus].fx.first().copied();
                }
                KeyCode::Char('1') => show.state = 0,
                KeyCode::Char('2') => show.state = 1,
                KeyCode::Char('3') => show.state = 2,
                KeyCode::Char('4') => show.state = 3,
                KeyCode::Char('o') => show.popup = !show.popup,
                KeyCode::Char('k') => show.ask = !show.ask,
                KeyCode::Char('v') => approval = !approval,
                KeyCode::Char('f') => show.kinds = (show.kinds + 1) % FOOTER_KINDS.len(),
                KeyCode::Char(' ') => {
                    inventory = false;
                    if let Some(surface) = edit {
                        let errors = error_rows(&theme_error, &settings_error);
                        fire(
                            &mut runner,
                            surface,
                            &mut show,
                            &panel,
                            secs,
                            &errors,
                            &fx_theme,
                        );
                    }
                }
                KeyCode::Char('a') => {
                    inventory = false;
                    let errors = error_rows(&theme_error, &settings_error);
                    let mut surfaces: Vec<FxSurface> = COMPONENTS
                        .iter()
                        .flat_map(|c| c.fx.iter().copied())
                        .collect();
                    // Error last: its state 3 is the one the sample keeps, not Compaction's state 2.
                    surfaces.sort_by_key(|surface| *surface == FxSurface::Error);
                    for surface in surfaces {
                        fire(
                            &mut runner,
                            surface,
                            &mut show,
                            &panel,
                            secs,
                            &errors,
                            &fx_theme,
                        );
                    }
                }
                KeyCode::Char('s') => {
                    inventory = false;
                    edit = Some(FxSurface::Startup);
                    let errors = error_rows(&theme_error, &settings_error);
                    fire(
                        &mut runner,
                        FxSurface::Startup,
                        &mut show,
                        &panel,
                        secs,
                        &errors,
                        &fx_theme,
                    );
                }
                KeyCode::Char('[') | KeyCode::Char(']') => {
                    let fx = COMPONENTS[focus].fx;
                    if !fx.is_empty() {
                        let forward = key.code == KeyCode::Char(']');
                        let next = match edit.and_then(|s| fx.iter().position(|x| *x == s)) {
                            Some(at) if forward => (at + 1) % fx.len(),
                            Some(at) => (at + fx.len() - 1) % fx.len(),
                            None if forward => 0,
                            None => fx.len() - 1,
                        };
                        edit = Some(fx[next]);
                    }
                }
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    inventory = false;
                    if let Some(surface) = edit {
                        let names: Vec<&str> =
                            BUILTIN_PRESETS.iter().map(|(name, ..)| *name).collect();
                        let current = slot(&settings, surface).preset.clone();
                        let next = moved::cycle(&names, &current, key.code == KeyCode::Char('E'));
                        slot_mut(settings.get_mut::<FxSettings>(), surface).preset =
                            next.to_owned();
                        settings_error = apply(&mut runner, &settings, &fx_theme);
                        let errors = error_rows(&theme_error, &settings_error);
                        fire(
                            &mut runner,
                            surface,
                            &mut show,
                            &panel,
                            secs,
                            &errors,
                            &fx_theme,
                        );
                    }
                }
                KeyCode::Char('p') => {
                    inventory = false;
                    if let Some(surface) = edit {
                        let current = slot(&settings, surface).part.clone();
                        let next = moved::cycle(PART_NAMES, &current, false);
                        slot_mut(settings.get_mut::<FxSettings>(), surface).part = next.to_owned();
                        settings_error = apply(&mut runner, &settings, &fx_theme);
                        let errors = error_rows(&theme_error, &settings_error);
                        fire(
                            &mut runner,
                            surface,
                            &mut show,
                            &panel,
                            secs,
                            &errors,
                            &fx_theme,
                        );
                    }
                }
                KeyCode::Char('c') => {
                    inventory = false;
                    if let Some(surface) = edit {
                        let source = slot(&settings, surface).clone();
                        let fx = settings.get_mut::<FxSettings>();
                        for target in FxSurface::ALL {
                            let row = slot_mut(fx, target);
                            row.preset = source.preset.clone();
                            row.part = source.part.clone();
                        }
                        settings_error = apply(&mut runner, &settings, &fx_theme);
                        let errors = error_rows(&theme_error, &settings_error);
                        fire(
                            &mut runner,
                            surface,
                            &mut show,
                            &panel,
                            secs,
                            &errors,
                            &fx_theme,
                        );
                    }
                }
                KeyCode::Char('l') if edit == Some(FxSurface::ToolRunning) => {
                    inventory = false;
                    let row = slot_mut(settings.get_mut::<FxSettings>(), FxSurface::ToolRunning);
                    row.r#loop = !row.r#loop;
                    let looping = row.r#loop;
                    settings_error = apply(&mut runner, &settings, &fx_theme);
                    if looping {
                        let errors = error_rows(&theme_error, &settings_error);
                        fire(
                            &mut runner,
                            FxSurface::ToolRunning,
                            &mut show,
                            &panel,
                            secs,
                            &errors,
                            &fx_theme,
                        );
                    } else {
                        runner.stop(FxSurface::ToolRunning);
                    }
                }
                KeyCode::Char('i') => inventory = !inventory,
                KeyCode::Char('w') => {
                    note = Some(save_fx(shown.global_file, &settings, &mut saved))
                }
                KeyCode::Char('r') => {
                    reload_now = true;
                    replay_origin = Instant::now();
                }
                _ => dirty = false,
            }
        }
    }
    Ok(())
}

/// Rebuilds the engine config from the settings and the theme's fx colours. A bad fx row turns the
/// effects off and returns the error to show.
fn apply(
    runner: &mut FxRunner,
    settings: &Settings,
    fx_theme: &chat_theme::Look,
) -> Option<String> {
    match fx_config(settings, fx_theme) {
        Ok(config) => {
            runner.set_config(config);
            None
        }
        Err(error) => {
            runner.set_config(FxConfig::off());
            Some(format!("fx settings: {error:#}"))
        }
    }
}

/// The settings row of `surface`, for an edit. Every surface has one field in `FxSettings`.
fn slot_mut(fx: &mut FxSettings, surface: FxSurface) -> &mut FxSlotSettings {
    match surface {
        FxSurface::Startup => &mut fx.startup,
        FxSurface::NewMessage => &mut fx.new_message,
        FxSurface::ToolDone => &mut fx.tool_done,
        FxSurface::ToolFailed => &mut fx.tool_failed,
        FxSurface::ToolRunning => &mut fx.tool_running,
        FxSurface::PanelOpen => &mut fx.panel_open,
        FxSurface::PanelClose => &mut fx.panel_close,
        FxSurface::PopupOpen => &mut fx.popup_open,
        FxSurface::AskPicker => &mut fx.ask_picker,
        FxSurface::Error => &mut fx.error,
        FxSurface::Compaction => &mut fx.compaction,
        FxSurface::ChildFinished => &mut fx.child_finished,
        FxSurface::TabSwitch => &mut fx.tab_switch,
        FxSurface::FooterActivity => &mut fx.footer_activity,
        FxSurface::TopbarUsage => &mut fx.topbar_usage,
        FxSurface::Compacting => &mut fx.compacting,
        FxSurface::NewRow => &mut fx.new_row,
    }
}

/// The settings row of `surface`, as the settings file holds it.
fn slot(settings: &Settings, surface: FxSurface) -> &FxSlotSettings {
    settings.get::<FxSettings>().entries()[surface.index()].1
}

/// Writes each `fx` row that differs from `saved` into the settings file at `path`, then makes
/// `saved` the state written. A failed write stops there and leaves `saved` as it was, so the next
/// save rewrites the same rows and the rest.
fn save_fx(path: &Path, settings: &Settings, saved: &mut FxSettings) -> String {
    let current = settings.get::<FxSettings>();
    let mut written = 0;
    for surface in FxSurface::ALL {
        let row = current.entries()[surface.index()].1;
        if row == saved.entries()[surface.index()].1 {
            continue;
        }
        let mut table = toml::Table::new();
        table.insert("preset".to_owned(), toml::Value::String(row.preset.clone()));
        table.insert("part".to_owned(), toml::Value::String(row.part.clone()));
        table.insert("loop".to_owned(), toml::Value::Boolean(row.r#loop));
        if let Some(wordmark) = &row.wordmark {
            table.insert("wordmark".to_owned(), toml::Value::String(wordmark.clone()));
        }
        if let Err(error) = save_table_entry(path, "fx", surface.id(), Some(table)) {
            return format!("saving fx: {error:#}");
        }
        written += 1;
    }
    *saved = current.clone();
    format!("saved {written} to {}", path.display())
}

/// The error rows the transcript shows for the last theme and settings reads.
fn error_rows(theme_error: &Option<String>, settings_error: &Option<String>) -> Vec<String> {
    theme_error
        .iter()
        .chain(settings_error.iter())
        .cloned()
        .collect()
}

/// Starts `surface` on the sample screen. A surface that paints over a flag or a state raises it
/// first, so the sample it anchors to already holds the row it plays on.
fn fire(
    runner: &mut FxRunner,
    surface: FxSurface,
    show: &mut Show,
    panel: &PanelView,
    secs: u64,
    errors: &[String],
    texts: &chat_theme::Look,
) {
    match surface {
        FxSurface::PopupOpen => show.popup = true,
        FxSurface::AskPicker => show.ask = true,
        FxSurface::Error => show.state = 3,
        FxSurface::Compaction | FxSurface::Compacting => show.state = 2,
        FxSurface::FooterActivity => show.kinds = show.kinds.max(1),
        _ => {}
    }
    // The note row is the last one and no anchor reads past the rows above it.
    // The anchor reads entry positions, which the replay never moves, so the replay time is 0.
    let entries = sample_entries(show.state, secs, errors, None, texts, 0);
    runner.trigger_on(surface, anchor(surface, &entries, panel));
}

/// The entry a transcript surface plays on, from the rows the sample shows. `None` for the
/// surfaces that paint over a fixed place. `TabSwitch` anchors to the panel's selected tab.
fn anchor(surface: FxSurface, entries: &[Entry], panel: &PanelView) -> Option<usize> {
    let row = |want: fn(&Entry) -> bool| entries.iter().position(want);
    match surface {
        FxSurface::ToolDone => row(|e| {
            matches!(
                e,
                Entry::Tool(ToolCard {
                    status: ToolStatus::Ok,
                    ..
                })
            )
        }),
        FxSurface::ToolFailed => row(|e| {
            matches!(
                e,
                Entry::Tool(ToolCard {
                    status: ToolStatus::Failed,
                    ..
                })
            )
        }),
        FxSurface::ToolRunning => row(|e| {
            matches!(
                e,
                Entry::Tool(ToolCard {
                    status: ToolStatus::Pending,
                    ..
                })
            )
        }),
        FxSurface::ChildFinished => row(|e| {
            matches!(
                e,
                Entry::Tool(ToolCard {
                    body: CardBody::Todo(_),
                    ..
                })
            )
        }),
        FxSurface::NewMessage => row(|e| matches!(e, Entry::Message(_))),
        FxSurface::Error => row(|e| matches!(e, Entry::Error { .. })),
        FxSurface::Compaction => row(|e| matches!(e, Entry::Notice(_))),
        FxSurface::TabSwitch => Some(panel.tab),
        FxSurface::TopbarUsage => Some(0),
        _ => None,
    }
}

/// The look the theme `theme` names, as the chat paints it, and its fx colours. The error text
/// names the file.
fn load_look(
    prefs: &ChatPrefs,
    text: &TextTable,
    agent_dir: &Path,
    theme: &str,
) -> Result<(Look, chat_theme::Look), String> {
    look_named(prefs, text, agent_dir, theme).map_err(|error| format!("theme {theme}: {error:#}"))
}

/// The stamps of the theme files, so a rewrite of one repaints the gallery without a rebuild.
fn watch_stamps(themes: &Path) -> Vec<(PathBuf, Stamp)> {
    let mut stamps: Vec<_> = std::fs::read_dir(themes)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .map(|path| {
            let stamp = file_stamp(&path);
            (path, stamp)
        })
        .collect();
    stamps.sort();
    stamps
}

/// The stamp of one file, zeroed when it is missing.
fn file_stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok();
    (
        meta.as_ref().and_then(|meta| meta.modified().ok()),
        meta.as_ref().map_or(0, |meta| meta.len()),
    )
}

fn is_busy(state: usize) -> bool {
    matches!(state, 1..=3)
}

fn busy_for(state: usize, secs: u64, spinners: &BusySpinners) -> Option<Busy<'static>> {
    let phase = match state {
        1 => BusyPhase::Tool,
        2 => BusyPhase::Compacting,
        3 => BusyPhase::Retry,
        _ => return None,
    };
    Some(Busy {
        frame: secs as usize % spinners.for_phase(phase).frames.len().max(1),
        elapsed_secs: secs,
        phase,
        stops_reply: true,
        hint: "esc interrupts",
        live: None,
    })
}

/// The background activities the footer shows: the first `kinds` of gate, build and update.
fn footer_activities(kinds: usize) -> Vec<FooterActivity> {
    let all = [
        FooterActivity {
            kind: ActivityKind::Gate,
            count: 1,
            remote: 0,
            elapsed_secs: 96,
        },
        FooterActivity {
            kind: ActivityKind::Build,
            count: 2,
            remote: 1,
            elapsed_secs: 42,
        },
        FooterActivity {
            kind: ActivityKind::Update,
            count: 1,
            remote: 1,
            elapsed_secs: 310,
        },
    ];
    all.iter().take(kinds).cloned().collect()
}

fn footer_for(state: usize, kinds: usize, activity_frame: usize) -> FooterData {
    FooterData {
        busy: is_busy(state),
        spinner_frame: 3,
        activity_frame,
        tabs: Vec::new(),
        elapsed_secs: is_busy(state).then_some(42),
        model: "anthropic/claude-sonnet-4-5".to_owned(),
        reasoning: None,
        ctx: Some(frank_tui_chat::chat::footer::ContextCounts {
            used: 61_440,
            limit: 200_000,
            used_text: "61k".to_owned(),
            limit_text: "200k".to_owned(),
        }),
        cost_nano: Some(1_250_000_000),
        ttft_ms: Some(812),
        prefill_tps: Some(4_210.0),
        decode_tps: Some(88.4),
        total_tps: Some(74.2),
        git: Some(GitStatus {
            branch: "fix/tui-gallery".to_owned(),
            staged: 1,
            unstaged: 2,
            untracked: 0,
        }),
        plan: false,
        loop_label: None,
        goal_label: None,
        daemon_label: None,
        daemon_activity: Some(2),
        delegation: Some(frank_tui_chat::chat::footer::DelegationView {
            level: "swarm".to_owned(),
            source: "builtin".to_owned(),
        }),
        orchestrated: false,
        pool: Some(frank_tui_chat::chat::footer::PoolCounts {
            running: frank_fmt::Running {
                units: 1,
                workers: 1,
                waiting: 1,
                ..Default::default()
            },
            verdict: Some(Ok(())),
        }),
        activities: footer_activities(kinds),
        activity_index: 0,
        session: None,
        session_tokens: None,
        usage: Some(UsageReading {
            window: "5h".to_owned(),
            percent: 40.0,
            resets: None,
            bars: vec![
                UsageBar {
                    label: "5h".to_owned(),
                    percent: 40.0,
                },
                UsageBar {
                    label: "weekly".to_owned(),
                    percent: 20.0,
                },
            ],
            plan: Some("Max".to_owned()),
        }),
        lanes: 0,
        clock: None,
        profile: Some("frank".to_owned()),
        child: None,
        vim_label: None,
    }
}

/// The characters of `SPAWN_ARGS` streamed `millis` into the replay: it streams at
/// `STREAM_CHARS_PER_SEC`, holds the finished call for `STREAM_HOLD_SECS`, then starts again.
fn replay_chars(millis: u128) -> usize {
    let len = SPAWN_ARGS.chars().count() as u128;
    let rate = STREAM_CHARS_PER_SEC as u128;
    let period = len * 1000 / rate + STREAM_HOLD_SECS * 1000;
    let within = millis % period;
    (rate * within / 1000).min(len) as usize
}

/// One child the `task` call launched, as its lane row reads it.
fn launched(
    index: usize,
    lane: &str,
    agent: &str,
    name: &str,
    brief: &str,
    action: &str,
    duration_ms: u64,
) -> ChildResult {
    ChildResult {
        index,
        id: serde_json::from_value(serde_json::Value::String(lane.to_owned()))
            .expect("a string is a child id"),
        name: Some(name.to_owned()),
        agent: agent.to_owned(),
        task: brief.to_owned(),
        model: String::new(),
        status: ChildStatus::Running,
        output: String::new(),
        data: None,
        error: None,
        duration_ms,
        turns: 0,
        tool_count: 0,
        usage: Default::default(),
        transcript: None,
        lane: Some(lane.to_owned()),
        action: Some(action.to_owned()),
        tokens: None,
        brief: Some(brief.to_owned()),
    }
}

fn sample_entries(
    state: usize,
    secs: u64,
    errors: &[String],
    note: Option<&str>,
    texts: &chat_theme::Look,
    millis: u128,
) -> Vec<Entry> {
    let streamed = replay_chars(millis);
    let spawning = if streamed < SPAWN_ARGS.chars().count() {
        let prefix: String = SPAWN_ARGS.chars().take(streamed).collect();
        // Before the call has named an array of tasks, the card has no body yet.
        frank_tools_lanes::tools::task::card::spawning_body(&prefix, texts)
            .map_or_else(|| CardBody::Text(String::new()), painter_body)
    } else {
        let results = [
            launched(
                0,
                "lane-example",
                "implementer",
                "Fix login",
                "Read the login handler, find the timeout path and write a test that fails before the fix.",
                "reading the login handler",
                3_000,
            ),
            launched(
                1,
                "lane-example",
                "researcher",
                "Trace timeout",
                "Trace where a login request waits on the session store and list each timeout it can hit.",
                "searching the session store",
                1_500,
            ),
        ];
        painter_body(frank_tools_lanes::tools::task::card::lane_body(
            &results, texts,
        ))
    };
    let mut entries = vec![
        Entry::User {
            text: "Show me the gallery: every component at once, with sample data.".to_owned(),
            time: "10:24:01".to_owned(),
            images: Vec::new(),
            harness: false,
        },
        Entry::Thinking {
            text: "The gallery needs the real painters: transcript, input, footer, panel, popups."
                .to_owned(),
            streaming: false,
            seconds: Some(3),
            tokens: None,
            cut: false,
        },
        Entry::Assistant {
            text: "Here is every component on one screen. Keys cycle focus and sample state; the \
                   theme re-reads live from the agent directory."
                .to_owned(),
            streaming: false,
            time: Some("10:24:19".to_owned()),
            interrupted: false,
        },
        Entry::Assistant {
            text: "Three things to check before the gate:\n\n\
                   - the bullet list wraps inside the column\n\
                   - the table keeps its pipes aligned\n\n\
                   | part | state |\n\
                   | --- | --- |\n\
                   | transcript | drawn |\n\
                   | footer | drawn |\n\n\
                   ```rust\nlet look = Look::load(dir)?;\n```"
                .to_owned(),
            streaming: false,
            time: Some("10:24:33".to_owned()),
            interrupted: false,
        },
        Entry::Assistant {
            text: "The stream cursor sits after the last glyph while the reply is still".to_owned(),
            streaming: true,
            time: None,
            interrupted: false,
        },
        Entry::Assistant {
            text: "I was about to change the footer when Escape cut the reply short".to_owned(),
            streaming: false,
            time: Some("10:24:47".to_owned()),
            interrupted: true,
        },
        Entry::Tool(ToolCard {
            id: "call-1".to_owned(),
            started: None,
            name: "read".to_owned(),
            args: "crates/frank-tui-chat/src/chat/screen.rs".to_owned(),
            note: "220 lines · 0.1s".to_owned(),
            status: ToolStatus::Ok,
            body: CardBody::Text(
                "pub fn draw(frame: &mut Frame<'_>, screen: &ChatScreen<'_>, look: &Look)"
                    .to_owned(),
            ),
        }),
        Entry::Tool(ToolCard {
            id: "call-2".to_owned(),
            started: None,
            name: "edit".to_owned(),
            args: "crates/frank-chat/examples/gallery.rs".to_owned(),
            note: "1 hunk".to_owned(),
            status: ToolStatus::Ok,
            body: CardBody::Diff(
                "+    let gallery = Gallery::new(look);\n-    let gallery = unimplemented!();"
                    .to_owned(),
            ),
        }),
        Entry::Tool(ToolCard {
            id: "call-3".to_owned(),
            started: None,
            name: "bash".to_owned(),
            args: "tools/build-slot.sh gallery cargo build -p frank-chat --example gallery".to_owned(),
            note: "exit 101 · 12s".to_owned(),
            status: ToolStatus::Failed,
            body: CardBody::Failure {
                output: "error[E0432]: unresolved import `frank_tui_chat::chat::ApprovalRow`"
                    .to_owned(),
                error: "a struct with that name could not be found".to_owned(),
            },
        }),
        Entry::Tool(ToolCard {
            id: "call-4".to_owned(),
            started: None,
            name: "grep".to_owned(),
            args: "pattern: TODO".to_owned(),
            note: "cancelled by you".to_owned(),
            status: ToolStatus::Cancelled,
            body: CardBody::Text(String::new()),
        }),
        Entry::Tool(ToolCard {
            id: "call-grep".to_owned(),
            started: None,
            name: "grep".to_owned(),
            args: "pattern: TODO".to_owned(),
            note: "2 matches".to_owned(),
            status: ToolStatus::Ok,
            body: CardBody::Matches {
                text: "crates/frank-tool-api/src/todo.rs\n  14: // TODO keep phases in list order\n  58: // TODO blocked suffix".to_owned(),
                needle: "TODO".to_owned(),
            },
        }),
        Entry::Tool(ToolCard {
            id: "call-bash-live".to_owned(),
            started: Some(std::time::Instant::now() - std::time::Duration::from_secs(secs)),
            name: "bash".to_owned(),
            args: "cargo build -p frank-cli".to_owned(),
            note: String::new(),
            status: ToolStatus::Pending,
            body: CardBody::Text(String::new()),
        }),
        Entry::Tool(ToolCard {
            id: "call-5".to_owned(),
            started: None,
            name: "task".to_owned(),
            args: "4 children · investigation".to_owned(),
            note: String::new(),
            status: ToolStatus::Pending,
            body: CardBody::Lanes(vec![
                LaneRow {
                    status: LaneStatus::Running,
                    elapsed_ms: secs * 1000,
                    name: "Inv".to_owned(),
                    lead: "12s · reading · 4.2k tok".to_owned(),
                    brief: vec!["Inventory the chat components".to_owned()],
                    hint: Some("reading the chat painters".to_owned()),
                    tail: vec![],
                    id: String::new(),
                },
                LaneRow {
                    status: LaneStatus::Done,
                    elapsed_ms: 8_400,
                    name: "Theme".to_owned(),
                    lead: "8s · done".to_owned(),
                    brief: vec!["Map the theme load path".to_owned()],
                    hint: None,
                    tail: vec![],
                    id: String::new(),
                },
            ]),
        }),
        Entry::Tool(ToolCard {
            id: "task-spawning".to_owned(),
            started: None,
            name: "task".to_owned(),
            args: String::new(),
            note: String::new(),
            status: ToolStatus::Pending,
            body: spawning,
        }),
        Entry::Tool(ToolCard {
            id: "call-6".to_owned(),
            started: None,
            name: "todo".to_owned(),
            args: "5 tasks".to_owned(),
            note: String::new(),
            status: ToolStatus::Ok,
            body: CardBody::Todo(vec![
                TodoRow::Phase("Implement".to_owned()),
                TodoRow::Task {
                    status: TodoStatus::Done,
                    text: "Pick the crate".to_owned(),
                    blocker: None,
                },
                TodoRow::Task {
                    status: TodoStatus::InProgress,
                    text: "Write the gallery example".to_owned(),
                    blocker: None,
                },
                TodoRow::Task {
                    status: TodoStatus::Pending,
                    text: "Run the studio".to_owned(),
                    blocker: None,
                },
                TodoRow::Task {
                    status: TodoStatus::Abandoned,
                    text: "Build the top bar".to_owned(),
                    blocker: None,
                },
                TodoRow::Task {
                    status: TodoStatus::Blocked,
                    text: "Gate the tree".to_owned(),
                    blocker: Some("waiting on the build slot".to_owned()),
                },
            ]),
        }),
        Entry::Message(AgentMessage {
            id: "task-result:1".to_owned(),
            head: "Gallery".to_owned(),
            time: "10:25:02".to_owned(),
            badge: Some(Badge {
                word: "ok".to_owned(),
                failed: false,
            }),
            body: "Every component paints from the theme; edit a colour and the screen follows."
                .to_owned(),
        }),
        Entry::Message(AgentMessage {
            id: "mail:7".to_owned(),
            head: "hub mail from lane-example".to_owned(),
            time: "10:26:40".to_owned(),
            badge: None,
            body: "The footer counts match the daemon's lane list.".to_owned(),
        }),
        Entry::Notice("theme gallery loaded from the agent directory".to_owned()),
    ];
    if state == 3 {
        entries.push(Entry::Error {
            text: "provider error: 429 rate limited, retrying".to_owned(),
            count: 3,
        });
    }
    push_tail(&mut entries, errors, note);
    entries
}

/// The rows every screen ends with: the load and save errors, then the save note.
fn push_tail(entries: &mut Vec<Entry>, errors: &[String], note: Option<&str>) {
    for error in errors {
        entries.push(Entry::Error {
            text: error.clone(),
            count: 1,
        });
    }
    if let Some(note) = note {
        entries.push(Entry::Notice(note.to_owned()));
    }
}

/// The graphs sample: one user line, then a reply that holds the line chart's rows (two spaces in
/// front of each) and a mermaid flowchart fence. The chart is ratatui's `Chart`, the flowchart is
/// `frank_tui::mermaid`; the fence draws only while `look.diagrams` is on.
fn graph_entries() -> Vec<Entry> {
    let chart = frank_tui::charts::line_chart_rows(
        "usage",
        &[
            (0.0, 1.0),
            (1.0, 2.0),
            (2.0, 1.5),
            (3.0, 4.0),
            (4.0, 3.0),
            (5.0, 6.0),
        ],
        36,
        8,
    );
    let chart_rows: Vec<String> = chart.iter().map(|row| format!("  {row}")).collect();
    let reply = format!(
        "```mermaid\nflowchart TD\n  usage[usage] --> cost[cost]\n  cost --> land[land rate]\n```\n\n```mermaid\npie title Findings\n    \"Correctness\" : 193\n    \"Doc drift\" : 59\n    \"Wiring\" : 25\n    \"Test gap\" : 21\n    \"No findings\" : 2\n```\n\n{}",
        chart_rows.join("\n")
    );
    vec![
        Entry::User {
            text: "Chart the usage and show how it reaches the land rate.".to_owned(),
            harness: false,
            time: "10:30:01".to_owned(),
            images: Vec::new(),
        },
        Entry::Assistant {
            text: reply,
            streaming: false,
            time: Some("10:30:09".to_owned()),
            interrupted: false,
        },
    ]
}

/// The inventory rows: the startup surface, then each component's surfaces with the preset, part
/// and loop the settings give them, then the count of surfaces no row names, then the error rows
/// and the save note.
fn inventory_entries(settings: &Settings, errors: &[String], note: Option<&str>) -> Vec<Entry> {
    let fx = settings.get::<FxSettings>();
    let mut listed = vec![FxSurface::Startup];
    let mut rows = vec![Entry::Notice(inventory_row(
        "frame",
        FxSurface::Startup,
        fx,
    ))];
    for component in COMPONENTS {
        if component.fx.is_empty() {
            rows.push(Entry::Notice(format!("{} · no fx", component.name)));
        }
        for &surface in component.fx {
            if !listed.contains(&surface) {
                listed.push(surface);
            }
            rows.push(Entry::Notice(inventory_row(component.name, surface, fx)));
        }
    }
    let unlisted = FxSurface::ALL
        .into_iter()
        .filter(|surface| !listed.contains(surface))
        .count();
    rows.push(Entry::Notice(format!(
        "surfaces listed {} of {}, unlisted: {unlisted}",
        listed.len(),
        FxSurface::ALL.len()
    )));
    push_tail(&mut rows, errors, note);
    rows
}

fn inventory_row(place: &str, surface: FxSurface, fx: &FxSettings) -> String {
    let row = fx.entries()[surface.index()].1;
    let loops = if row.r#loop { "on" } else { "off" };
    format!(
        "{place} · {} · {} · {} · loop {loops}",
        surface.id(),
        row.preset,
        row.part
    )
}

fn sample_select_list() -> SelectList {
    let item = |name: &str, description: &str| SelectItem {
        value: name.to_owned(),
        label: name.to_owned(),
        description: Some(description.to_owned()),
        hint: None,
        directory: false,
    };
    SelectList::new(
        vec![
            item("/model", "pick the model this session runs"),
            item("/theme", "pick the look the chat paints"),
            item("/agent", "change the agent directory"),
        ],
        8,
    )
}

fn sample_ask() -> AskView<'static> {
    AskView {
        question: "Land the gallery now, or wait for the reviewer?",
        progress: None,
        batch: Vec::new(),
        options: vec![
            ("Land it".to_owned(), Some("the gate is green")),
            ("Wait".to_owned(), None),
        ],
        checked: None,
        recommended: Some(0),
        cursor: 0,
        editor: None,
        preview: None,
        stops_reply: false,
        draft: false,
    }
}

fn sample_approval_row(body: &[String]) -> ApprovalRow<'_> {
    ApprovalRow {
        number: 1,
        queued: 2,
        tool_name: "bash",
        body,
        requester: Some("FixLogin"),
        draft: false,
        approve_key: "y",
        deny_key: "n",
        interrupt_key: "esc",
        expanded: false,
    }
}

fn sample_panel() -> PanelView {
    PanelView {
        mode: PanelMode::Docked,
        tab: 0,
        cols: 34,
        wide: false,
        hud_cols: 40,
        hud_place: HudPlace::Float,
        hud_float_wrap: false,
        hud_show_empty: false,
        hud_yields: false,
        min_cols: 24,
        chat_min_cols: 60,
        popup_percent: 60,
        reading_view: false,
        reading_height_percent: 66,
        reading_chat_rows: 10,
        chat_rows: 0,
        titles: ["sessions", "lanes", "todos", "usage"]
            .iter()
            .map(|tab| (*tab).to_owned())
            .collect(),
        rows: vec![Line::from(" gallery     fix/tui-gallery")],
        open_rows: Vec::new(),
        where_runs: false,
        scroll: 0,
        hud_progress_strip: false,
        hud_strip_text: None,
        hud_tabs: Vec::new(),
        hud_agents: Vec::new(),
        hud_selected_tab: 0,
        hud_tab_titles: Vec::new(),
        hud_summary: None,
        inbox: None,
        mail: None,
    }
}
