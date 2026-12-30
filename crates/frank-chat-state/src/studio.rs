//! `frank studio`: pick one chat component and edit its theme colour or fx slot.
//!
//! Writes land in `<agent_dir>/themes/<theme>.toml` (a colour) or the global `settings.toml`
//! (`[fx.<surface>]`). The chat's look poll repaints a running session from that file.
//! `Source: none (new code)`. The component list follows the gallery `COMPONENTS` index
//! (`crates/frank-chat/examples/gallery.rs`).

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_runtime::runtime::setup::Setup;
use frank_settings::{chat::ChatSettings, daemon::DaemonSettings};
use frank_settings::fx::{BUILTIN_PRESETS, FxPresetsSettings, LOOPING_EFFECTS, PART_NAMES};
use frank_settings::{Settings, save_table_entry};
use frank_rpc::client::UnixClient;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::look_reload::LookReload;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::LOOK_RELOAD;
use frank_theme::chat_theme::{self, AUTO_THEME};
use frank_tui::fx::FxSurface;
use frank_tui_chat::chat::Look;
use frank_tui_chat::chat::footer::{ActivityKind, FooterActivity, FooterData, draw_footer};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};

use crate::look_map;
use crate::prefs::ChatPrefs;

/// One pickable row. `id` is the `--pick` value and the `b` jump target for the build segment.
pub(crate) struct Row {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) edit: Edit,
    /// Sample states the gallery draws this component in, shown on the studio row.
    pub(crate) states: &'static str,
    /// The settings category the row sits under in `/studio`.
    pub(crate) category: &'static str,
    /// The gallery `COMPONENTS` names whose look the row changes.
    pub(crate) components: &'static [&'static str],
}

impl Row {
    /// Where the row's write lands: its theme file for a colour, its `[fx.<surface>]` table for an fx slot.
    pub(crate) fn write_note(&self) -> String {
        match self.edit {
            Edit::Colour { .. } => "themes/<theme>.toml".to_owned(),
            Edit::Fx { surface } => format!("[fx.{}]", surface.id()),
        }
    }
}

pub(crate) enum Edit {
    Colour {
        table: Option<&'static str>,
        key: &'static str,
    },
    Fx {
        surface: FxSurface,
    },
}

pub(crate) const ROWS: &[Row] = &[
    Row {
        id: "sidebar",
        label: "sidebar",
        category: "Appearance",
        components: &["panel"],
        edit: Edit::Colour {
            table: None,
            key: "panelBorder",
        },
        states: "docked",
    },
    Row {
        id: "tabs",
        label: "tabs",
        category: "Appearance",
        components: &["panel"],
        edit: Edit::Colour {
            table: None,
            key: "panelTabDim",
        },
        states: "docked",
    },
    Row {
        id: "input",
        label: "chat input",
        category: "Appearance",
        components: &["input"],
        edit: Edit::Colour {
            table: None,
            key: "inputBorder",
        },
        states: "idle",
    },
    Row {
        id: "cards",
        label: "cards",
        category: "Appearance",
        components: &["toolCard"],
        edit: Edit::Colour {
            table: None,
            key: "toolKind",
        },
        states: "pending, ok, failed, cancelled",
    },
    Row {
        id: "footer",
        label: "footer",
        category: "Appearance",
        components: &["footer"],
        edit: Edit::Colour {
            table: Some("footer"),
            key: "modelColour",
        },
        states: "idle, busy",
    },
    Row {
        id: "footer-activity-update",
        label: "footer activity updating",
        category: "Appearance",
        components: &["footer"],
        edit: Edit::Colour {
            table: Some("footer"),
            key: "activityUpdateColour",
        },
        states: "0, 1 and 3 activity kinds",
    },
    Row {
        id: "footer-activity-gate",
        label: "footer activity landing",
        category: "Appearance",
        components: &["footer"],
        edit: Edit::Colour {
            table: Some("footer"),
            key: "activityGateColour",
        },
        states: "0, 1 and 3 activity kinds",
    },
    Row {
        id: "footer-activity-build",
        label: "footer activity build",
        category: "Appearance",
        components: &["footer"],
        edit: Edit::Colour {
            table: Some("footer"),
            key: "activityBuildColour",
        },
        states: "0, 1 and 3 activity kinds",
    },
    Row {
        id: "footer-activity-jobs",
        label: "footer activity jobs",
        category: "Appearance",
        components: &["footer"],
        edit: Edit::Colour {
            table: Some("footer"),
            key: "activityJobsColour",
        },
        states: "0, 1 and 3 activity kinds",
    },
    Row {
        id: "fx-footer-activity",
        label: "fx footer activity",
        category: "Appearance",
        components: &["footer"],
        edit: Edit::Fx {
            surface: FxSurface::FooterActivity,
        },
        states: "preset, part, loop",
    },
    Row {
        id: "fx-sidebar",
        label: "fx sidebar",
        category: "Appearance",
        components: &["panel"],
        edit: Edit::Fx {
            surface: FxSurface::PanelOpen,
        },
        states: "preset, part, loop",
    },
    Row {
        id: "fx-tabs",
        label: "fx tabs",
        category: "Appearance",
        components: &["panel"],
        edit: Edit::Fx {
            surface: FxSurface::TabSwitch,
        },
        states: "preset, part, loop",
    },
    Row {
        id: "fx-cards",
        label: "fx cards",
        category: "Appearance",
        components: &["toolCard"],
        edit: Edit::Fx {
            surface: FxSurface::ToolDone,
        },
        states: "preset, part, loop",
    },
    Row {
        id: "fx-tool-running",
        label: "fx tool running",
        category: "Appearance",
        components: &["toolCard"],
        edit: Edit::Fx {
            surface: FxSurface::ToolRunning,
        },
        states: "preset, part, loop",
    },
    Row {
        id: "fx-compacting",
        label: "fx compacting",
        category: "Appearance",
        components: &["statusRow"],
        edit: Edit::Fx {
            surface: FxSurface::Compacting,
        },
        states: "preset, part, loop",
    },
    Row {
        id: "fx-startup",
        label: "fx startup",
        category: "Appearance",
        components: &["wordmark"],
        edit: Edit::Fx {
            surface: FxSurface::Startup,
        },
        states: "full, narrow",
    },
];

/// Arguments `frank studio` passes in.
pub struct StudioArgs<'a> {
    pub theme: Option<&'a str>,
    pub pick: Option<&'a str>,
    pub colour: Option<u8>,
    pub preset: Option<&'a str>,
    pub part: Option<&'a str>,
    pub r#loop: Option<bool>,
}

pub fn run(args: StudioArgs<'_>, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    // The query answers only for this terminal, the same policy the chat runs. `query_background`
    // is `None` on a non-tty, so headless `--pick` keeps today's behaviour.
    if args.theme.is_none() && setup.loaded.settings.theme == AUTO_THEME {
        let timeout = Duration::from_millis(
            setup
                .loaded
                .settings
                .get::<ChatSettings>()
                .color_query_timeout_ms,
        );
        if let Some(background) = frank_tui::osc::query_background(timeout) {
            chat_theme::set_light_background(
                background == frank_tui::osc::TerminalBackground::Light,
            );
        }
    }
    let theme = theme_to_write(args.theme, &setup)?;
    if let Some(pick) = args.pick {
        let row = row_by_id(pick)?;
        return apply_row(&setup, &theme, row, &args);
    }
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        bail!("frank studio needs a terminal, or --pick with --colour or --preset");
    }
    interactive(&setup, &theme)
}

fn theme_to_write(named: Option<&str>, setup: &Setup) -> Result<String> {
    let name = named
        .map(str::to_owned)
        .unwrap_or_else(|| setup.loaded.settings.theme_name().to_owned());
    if name == AUTO_THEME {
        bail!("theme {name:?} is not a file name");
    }
    Ok(name)
}

fn row_by_id(id: &str) -> Result<&'static Row> {
    ROWS.iter()
        .find(|row| row.id == id)
        .with_context(|| format!("unknown studio row {id:?}"))
}

fn apply_row(setup: &Setup, theme: &str, row: &Row, args: &StudioArgs<'_>) -> Result<()> {
    match row.edit {
        Edit::Colour { table, key } => {
            let Some(colour) = args.colour else {
                bail!("--pick {} needs --colour", row.id);
            };
            let path = write_colour(&setup.agent_dir, theme, table, key, colour)?;
            println!("wrote {key} = {colour} to {}", path.display());
            poke_look(setup);
        }
        Edit::Fx { surface } => {
            let slot = current_slot(&setup.loaded.settings, surface);
            let preset = args.preset.unwrap_or(slot.preset.as_str());
            let part = args.part.unwrap_or(slot.part.as_str());
            let r#loop = args.r#loop.unwrap_or(slot.r#loop);
            write_fx(
                &setup.loaded.settings,
                &setup.global_file,
                surface,
                preset,
                part,
                r#loop,
            )?;
            println!(
                "wrote fx.{} preset={preset} part={part} loop={loop}",
                surface.id(),
                loop = r#loop
            );
            poke_look(setup);
        }
    }
    Ok(())
}

/// Tells the running daemon to re-read the theme files. Best effort: the chat's `chat.lookPollMs`
/// poll stays the backstop, and a daemon that is absent or too old is not an error here. The thread
/// is joined because a `frank studio --pick` process exits at once, and an unjoined thread dies with
/// it before the op is sent; `chat.lookPokeTimeoutMs` bounds the wait.
fn poke_look(setup: &Setup) {
    let dir = setup
        .loaded
        .settings
        .get::<DaemonSettings>()
        .dir
        .clone();
    let agent_dir = setup.agent_dir.to_path_buf();
    // Zero counts as one millisecond, the way the other poll settings read it.
    let wait = Duration::from_millis(
        setup
            .loaded
            .settings
            .get::<ChatSettings>()
            .look_poke_timeout_ms
            .max(1),
    );
    let poked = std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let _ = runtime.block_on(async {
            tokio::time::timeout(wait, async {
                let Ok(paths) = DaemonPaths::resolve(&dir, &agent_dir) else {
                    return;
                };
                let Ok(mut client) = UnixClient::connect(&paths.socket()).await else {
                    return;
                };
                let Ok(negotiated) = client.hello().await else {
                    return;
                };
                if negotiated.capabilities.has(LOOK_RELOAD) {
                    let _ = client.call(Op::LookReload(LookReload)).await;
                }
            })
            .await
        });
    });
    let _ = poked.join();
}

pub(crate) fn current_slot(
    settings: &Settings,
    surface: FxSurface,
) -> frank_settings::fx::FxSlotSettings {
    let fx = settings.get::<frank_settings::fx::FxSettings>();
    fx.entries()[surface.index()].1.clone()
}

/// Writes one colour key into the user theme file and reloads it. A load failure restores the
/// previous bytes, so a bad key never sticks.
pub fn write_colour(
    agent_dir: &Path,
    theme: &str,
    table: Option<&str>,
    key: &str,
    colour: u8,
) -> Result<PathBuf> {
    if theme == AUTO_THEME || theme.contains('/') || theme.contains('\\') || theme.contains("..") {
        bail!("invalid theme name {theme:?}");
    }
    let dir = chat_theme::theme_dir(agent_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{theme}.toml"));
    let raw = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let value = toml_edit::value(i64::from(colour));
    if let Some(table) = table {
        if doc.get(table).is_some_and(|item| item.as_table().is_none()) {
            bail!("{table} in {} is not a table", path.display());
        }
        if !doc.contains_key(table) {
            doc[table] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        doc[table][key] = value;
    } else {
        doc[key] = value;
    }
    let text = doc.to_string();
    let previous = std::fs::read(&path).ok();
    frank_fs::durable_write::durable_write(&path, text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    if let Err(error) = chat_theme::resolve_chat(theme, agent_dir) {
        restore(&path, previous.as_deref())?;
        return Err(error);
    }
    Ok(path)
}

fn restore(path: &Path, previous: Option<&[u8]>) -> Result<()> {
    match previous {
        Some(bytes) => frank_fs::durable_write::durable_write(path, bytes)
            .with_context(|| format!("restoring {}", path.display())),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
        },
    }
}

pub(crate) fn write_fx(
    settings: &Settings,
    path: &Path,
    surface: FxSurface,
    preset: &str,
    part: &str,
    r#loop: bool,
) -> Result<()> {
    let known = settings.get::<FxPresetsSettings>();
    let Some((effect, ..)) = known.get(preset) else {
        bail!("unknown fx preset {preset:?}");
    };
    let id = surface.id();
    if LOOPING_EFFECTS.contains(&effect) && !matches!(id, "toolRunning" | "compacting") {
        bail!(
            "fx.{id}.preset: {preset} plays the looping effect {effect}; only toolRunning and compacting can name it"
        );
    }
    if r#loop && !matches!(id, "toolRunning" | "compacting") {
        bail!("only toolRunning and compacting can loop");
    }
    if !PART_NAMES.contains(&part) {
        bail!("unknown fx part {part:?}");
    }
    let mut table = toml::Table::new();
    table.insert("preset".to_owned(), toml::Value::String(preset.to_owned()));
    table.insert("part".to_owned(), toml::Value::String(part.to_owned()));
    table.insert("loop".to_owned(), toml::Value::Boolean(r#loop));
    // The write replaces the surface's whole table, so a set lettering goes back in with it.
    if let Some(wordmark) = current_slot(settings, surface).wordmark {
        table.insert("wordmark".to_owned(), toml::Value::String(wordmark));
    }
    save_table_entry(path, "fx", surface.id(), Some(table))
}

struct Draft {
    selected: usize,
    /// Digits typed for the selected colour row, applied on Enter.
    digits: String,
    preset: String,
    part_at: usize,
    r#loop: bool,
    status: String,
}

fn interactive(setup: &Setup, theme: &str) -> Result<()> {
    // `look_named` resolves `chat_theme::resolve_chat(theme, agent_dir)` and builds the chat's own
    // painter look from it, so the footer samples below draw with the same segments and formats as
    // the chat. The `auto` theme's light background is already set above.
    let (prefs, _) = ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &setup.agent_dir,
        false,
    )?;
    let (look, _) = look_map::look_named(&prefs, &setup.app.text_table, &setup.agent_dir, theme)?;
    let mut terminal = ratatui::init();
    let result = interactive_loop(&mut terminal, setup, theme, &look);
    ratatui::restore();
    result
}

fn interactive_loop(
    terminal: &mut Terminal<impl ratatui::backend::Backend>,
    setup: &Setup,
    theme: &str,
    look: &Look,
) -> Result<()> {
    let mut draft = Draft {
        selected: 0,
        digits: String::new(),
        preset: String::new(),
        part_at: 0,
        r#loop: false,
        status: format!(
            "theme {theme}  j/k move  b footer activity build  0-9 colour  Enter writes  [/] preset  p part  l loop  q quits"
        ),
    };
    loop {
        terminal
            .draw(|frame| draw(frame, &draft, theme, look))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('j') | KeyCode::Down => {
                draft.selected = (draft.selected + 1) % ROWS.len();
                draft.digits.clear();
                load_fx(setup, &mut draft);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                draft.selected = (draft.selected + ROWS.len() - 1) % ROWS.len();
                draft.digits.clear();
                load_fx(setup, &mut draft);
            }
            KeyCode::Char('b') => {
                draft.selected = row_index("footer-activity-build");
                draft.digits.clear();
                load_fx(setup, &mut draft);
                draft.status = "footer activity build".to_owned();
            }
            KeyCode::Char(ch) if ch.is_ascii_digit() => {
                if matches!(ROWS[draft.selected].edit, Edit::Colour { .. })
                    && draft.digits.len() < 3
                {
                    draft.digits.push(ch);
                }
            }
            KeyCode::Backspace => {
                draft.digits.pop();
            }
            KeyCode::Char('[') | KeyCode::Char(']') => {
                if !matches!(ROWS[draft.selected].edit, Edit::Fx { .. }) {
                    continue;
                }
                let step = if key.code == KeyCode::Char('[') {
                    BUILTIN_PRESETS.len() - 1
                } else {
                    1
                };
                let at = BUILTIN_PRESETS
                    .iter()
                    .position(|row| row.0 == draft.preset)
                    .unwrap_or(BUILTIN_PRESETS.len() - 1);
                draft.preset = BUILTIN_PRESETS[(at + step) % BUILTIN_PRESETS.len()]
                    .0
                    .to_owned();
            }
            KeyCode::Char('p') => {
                if matches!(ROWS[draft.selected].edit, Edit::Fx { .. }) {
                    draft.part_at = (draft.part_at + 1) % PART_NAMES.len();
                }
            }
            KeyCode::Char('l') => {
                let Edit::Fx { surface } = ROWS[draft.selected].edit else {
                    continue;
                };
                if !matches!(surface.id(), "toolRunning" | "compacting") {
                    draft.status = "loop is only valid on toolRunning and compacting".to_owned();
                    continue;
                }
                draft.r#loop = !draft.r#loop;
            }
            KeyCode::Enter => {
                draft.status = match save_draft(
                    setup,
                    theme,
                    draft.selected,
                    &draft.digits,
                    &draft.preset,
                    draft.part_at,
                    draft.r#loop,
                ) {
                    Ok(line) => {
                        poke_look(setup);
                        line
                    }
                    Err(error) => format!("{error:#}"),
                };
                draft.digits.clear();
            }
            _ => {}
        }
    }
}

fn row_index(id: &str) -> usize {
    ROWS.iter().position(|row| row.id == id).unwrap_or(0)
}

fn load_fx(setup: &Setup, draft: &mut Draft) {
    let Edit::Fx { surface } = ROWS[draft.selected].edit else {
        return;
    };
    let slot = current_slot(&setup.loaded.settings, surface);
    draft.preset = slot.preset;
    draft.part_at = part_index(&slot.part);
    draft.r#loop = slot.r#loop;
}

fn part_index(name: &str) -> usize {
    PART_NAMES.iter().position(|row| *row == name).unwrap_or(0)
}

/// Writes the row the studio shows: a colour from `digits`, or an fx slot from `preset`, `part`
/// (an index into `PART_NAMES`) and `loop`. The `/studio` overlay and `frank studio` both save here.
pub(crate) fn save_draft(
    setup: &Setup,
    theme: &str,
    selected: usize,
    digits: &str,
    preset: &str,
    part: usize,
    r#loop: bool,
) -> Result<String> {
    let row = &ROWS[selected];
    match row.edit {
        Edit::Colour { table, key } => {
            let colour: u8 = digits.parse().context("type a colour 0-255, then Enter")?;
            let path = write_colour(&setup.agent_dir, theme, table, key, colour)?;
            Ok(format!("wrote {key} = {colour} to {}", path.display()))
        }
        Edit::Fx { surface } => {
            let part = PART_NAMES[part];
            write_fx(
                &setup.loaded.settings,
                &setup.global_file,
                surface,
                preset,
                part,
                r#loop,
            )?;
            Ok(format!(
                "wrote fx.{} preset={preset} part={part} loop={loop}",
                surface.id(),
                loop = r#loop
            ))
        }
    }
}

fn draw(frame: &mut Frame<'_>, draft: &Draft, theme: &str, look: &Look) {
    let area = frame.area();
    // The colour being typed shows on the samples before Enter writes it. A row with no colour
    // ignores the patch.
    let mut painted = look.clone();
    if let Ok(colour) = draft.digits.parse::<u8>() {
        patch_colour(&mut painted.theme, &ROWS[draft.selected], colour);
    }
    let mut lines = vec![Line::from(format!("studio  theme {theme}"))];
    for (index, row) in ROWS.iter().enumerate() {
        let marker = if index == draft.selected { ">" } else { " " };
        let extra = if index == draft.selected && !draft.digits.is_empty() {
            format!("  colour {}", draft.digits)
        } else if index == draft.selected {
            match row.edit {
                Edit::Fx { .. } => format!(
                    "  {} / {} / loop={}",
                    draft.preset, PART_NAMES[draft.part_at], draft.r#loop
                ),
                Edit::Colour { .. } => format!("  states: {}", row.states),
            }
        } else {
            String::new()
        };
        let style = if index == draft.selected {
            Style::default().fg(Color::Indexed(painted.theme.select_selected))
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            format!("{marker} {}{extra}", row.label),
            style,
        )));
    }
    let height = u16::try_from(lines.len()).unwrap_or(area.height);
    let list = Rect::new(0, 0, area.width, height.min(area.height));
    frame.render_widget(Paragraph::new(lines), list);
    let mut data = FooterData {
        busy: false,
        spinner_frame: 0,
        activity_frame: 0,
        elapsed_secs: None,
        model: "sample/m".to_owned(),
        reasoning: None,
        ctx: None,
        cost_nano: None,
        ttft_ms: None,
        prefill_tps: None,
        decode_tps: None,
        total_tps: None,
        git: None,
        plan: false,
        loop_label: None,
        goal_label: None,
        daemon_label: None,
        daemon_activity: None,
        delegation: None,
        orchestrated: false,
        pool: None,
        activities: Vec::new(),
        activity_index: 0,
        profile: None,
        child: None,
        vim_label: None,
        session: None,
        usage: None,
        lanes: 0,
        clock: None,
        tabs: Vec::new(),
        session_tokens: None,
    };
    let mut y = list.height;
    let kind = sample_kind(&ROWS[draft.selected]);
    for (label, kinds) in [("0 kinds", 0), ("1 kind", 1), ("3 kinds", 3)] {
        if y >= area.height {
            break;
        }
        let row = Rect::new(0, y, area.width, 1);
        let [label_rect, footer_rect] =
            Layout::horizontal([Constraint::Length(8), Constraint::Min(0)]).areas(row);
        frame.render_widget(Paragraph::new(label), label_rect);
        data.activities = sample_activities(kind, kinds);
        draw_footer(frame, footer_rect, &data, &painted);
        y += 1;
    }
    if y < area.height {
        frame.render_widget(
            Paragraph::new(draft.status.clone()),
            Rect::new(0, y, area.width, 1),
        );
    }
}

/// The activity kind the footer sample draws first for `row`: the kind its colour key edits, so the
/// colour being typed is the one on screen. Any other row samples the gate kind.
pub(crate) fn sample_kind(row: &Row) -> ActivityKind {
    let Edit::Colour {
        table: Some("footer"),
        key,
    } = row.edit
    else {
        return ActivityKind::Gate;
    };
    match key {
        "activityUpdateColour" => ActivityKind::Update,
        "activityBuildColour" => ActivityKind::Build,
        "activityJobsColour" => ActivityKind::Jobs,
        _ => ActivityKind::Gate,
    }
}

/// The background activities a footer sample shows with `kinds` rows: the kind the selected row
/// edits first, so the slot (which draws `activities[activity_index]`) paints the colour being
/// typed, then the other kinds. The Gate, Build and Update shapes are the gallery's footer sample;
/// the Jobs shape is the studio's own, because the gallery draws no jobs activity.
pub(crate) fn sample_activities(kind: ActivityKind, kinds: usize) -> Vec<FooterActivity> {
    let mut all: Vec<FooterActivity> = [
        (ActivityKind::Gate, 1usize, 0usize, 96u64),
        (ActivityKind::Build, 2, 1, 42),
        (ActivityKind::Update, 1, 1, 310),
        (ActivityKind::Jobs, 1, 0, 18),
    ]
    .into_iter()
    .map(|(kind, count, remote, elapsed_secs)| FooterActivity {
        kind,
        count,
        remote,
        elapsed_secs,
    })
    .collect();
    // A stable sort, so the chosen kind leads and the rest keep this order.
    all.sort_by_key(|activity| activity.kind != kind);
    all.truncate(kinds);
    all
}

/// The colour the row's theme field holds in `look`. `None` for an fx row, which has no colour.
pub(crate) fn colour_of(look: &chat_theme::Look, row: &Row) -> Option<u8> {
    let Edit::Colour { table, key } = row.edit else {
        return None;
    };
    match (table, key) {
        (None, "panelBorder") => Some(look.panel_border),
        (None, "panelTabDim") => Some(look.panel_tab_dim),
        (None, "inputBorder") => Some(look.input_border),
        (None, "toolKind") => Some(look.tool_kind),
        (Some("footer"), "modelColour") => Some(look.footer.model_colour),
        (Some("footer"), "activityUpdateColour") => Some(look.footer.activity_update_colour),
        (Some("footer"), "activityGateColour") => Some(look.footer.activity_gate_colour),
        (Some("footer"), "activityBuildColour") => Some(look.footer.activity_build_colour),
        (Some("footer"), "activityJobsColour") => Some(look.footer.activity_jobs_colour),
        _ => None,
    }
}

/// Sets the theme field the row writes. An fx row has no colour, so it changes nothing.
pub(crate) fn patch_colour(look: &mut chat_theme::Look, row: &Row, colour: u8) {
    let Edit::Colour { table, key } = row.edit else {
        return;
    };
    let field = match (table, key) {
        (None, "panelBorder") => &mut look.panel_border,
        (None, "panelTabDim") => &mut look.panel_tab_dim,
        (None, "inputBorder") => &mut look.input_border,
        (None, "toolKind") => &mut look.tool_kind,
        (Some("footer"), "modelColour") => &mut look.footer.model_colour,
        (Some("footer"), "activityUpdateColour") => &mut look.footer.activity_update_colour,
        (Some("footer"), "activityGateColour") => &mut look.footer.activity_gate_colour,
        (Some("footer"), "activityBuildColour") => &mut look.footer.activity_build_colour,
        (Some("footer"), "activityJobsColour") => &mut look.footer.activity_jobs_colour,
        _ => return,
    };
    *field = colour;
}

/// Whether `current` differs from the built-in look's colour for `row`. An fx row is never a
/// colour difference, so it is `false`.
pub(crate) fn differs_from_builtin(current: Option<u8>, row: &Row) -> bool {
    if matches!(row.edit, Edit::Fx { .. }) {
        return false;
    }
    current != colour_of(&chat_theme::built_in_look(), row)
}

