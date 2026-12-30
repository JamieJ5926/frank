//! The `/settings` picker and its inline value editor.
//!
//! Enter never writes a boolean or enum on the spot. It opens the key's options as a list, and the
//! write happens when the user picks one there. Enter on a number, string or path opens the input
//! box as the value editor, and Enter on a list or table key says where to edit it. The row shape
//! is pi's `SettingsList` (`packages/tui/src/components/settings-list.ts`): the name, the value in
//! its own column, then the description.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_runtime::trust::{self, ProjectTrust};
use frank_settings::chat::{ChatSettings, SettingsView};
use frank_settings::{self, DirFlush, Origin};
use frank_config::meta::{Apply, Category, SettingMeta, SettingTy};
use frank_tui::fuzzy::fuzzy_filter;
use frank_tui::utils::visible_width;
use frank_tui_chat::chat::select_list::strip_window;
use frank_tui_chat::chat::{SelectItem, SelectList};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use super::cmd_model::{CURRENT_MARK, NOT_CURRENT_MARK};

#[path = "settings_basic.rs"]
mod settings_basic;
use settings_basic::BASIC;

/// One settings key and the value it resolves to in the run's layers. `project` is whether a save
/// writes the project file: the key may be set there and the project layer already sets it.
#[derive(Debug, Clone)]
pub struct Row {
    pub meta: &'static SettingMeta,
    pub value: String,
    pub project: bool,
}

/// One key's new value after a cycle step: what `cycle` wrote to the global layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cycle {
    pub id: &'static str,
    pub value: String,
}

/// When a key's new value takes effect, in the words the row and the notice share.
fn apply_words(id: &str) -> &'static str {
    match frank_settings::lookup(id).map(|meta| meta.apply) {
        Some(Apply::Live) => "applies now",
        Some(Apply::NextTurn) => "applies next turn",
        Some(Apply::NewAgent) => "applies to new sessions",
        Some(Apply::NewProcess) => "restart to apply",
        None => "saved",
    }
}

impl Cycle {
    /// The notice the chat posts: `<id> = <value> (<when it applies>)`, where a theme repaints the
    /// chat now, or, under `--theme`, keeps the flag's look; every other key applies where its
    /// registry row says.
    pub fn notice(&self) -> String {
        let when = if self.id == "theme" && frank_settings::theme_override().is_some() {
            "written for later runs; --theme keeps this run's look"
        } else if self.id == "theme" {
            "repaints the chat now"
        } else {
            apply_words(self.id)
        };
        format!("{} = {} ({when})", self.id, self.value)
    }
}

/// One pick as it was written. The new file is in place, its directory not yet flushed.
pub struct Saved {
    pub cycle: Cycle,
    /// The settings as read after the write, or why they could not be read.
    pub setup: Result<Box<Setup>>,
    /// Run it before saying the value is saved.
    pub flush: DirFlush,
}

/// What Enter did. `Changed` wrote a value. `Edit` opened the input box as the value editor.
/// `Choose` opened the key's options as a list, writing nothing. `Theme` hands the `theme` key to
/// the `/theme` picker. `Notice` says why Enter changed nothing. `None` is a key with nothing to
/// pick, or an empty list.
pub enum Selection {
    Changed(Box<Saved>),
    Edit(String),
    Choose,
    Theme,
    Notice(String),
    None,
}

/// The options of the key being changed, drawn in place of the key list until one is picked or
/// Esc goes back.
#[derive(Debug)]
struct Choosing {
    meta: &'static SettingMeta,
    list: SelectList,
}

/// What a save keeps of the last load, to name the file to write without loading again.
#[derive(Debug)]
struct Layers {
    global: PathBuf,
    project: PathBuf,
    cwd: PathBuf,
    agent_dir: PathBuf,
    config_dir_name: String,
    /// The keys a profile or `--config` set over the files, each with why a save of it is refused;
    /// `None` when the save goes to the global file.
    laid: Vec<(&'static str, Option<String>)>,
}

impl Layers {
    fn of(setup: &Setup) -> Self {
        Self {
            global: setup.global_file.clone(),
            project: setup
                .cwd
                .join(&setup.app.project_config_dir)
                .join(frank_settings::FILE),
            cwd: setup.cwd.clone(),
            agent_dir: setup.agent_dir.clone(),
            config_dir_name: setup.app.project_config_dir.clone(),
            laid: frank_settings::registry()
                .iter()
                .filter(|meta| {
                    matches!(
                        shown(setup, meta).origin(meta.id),
                        Some(Origin::Profile(_) | Origin::Overlay)
                    )
                })
                .map(|meta| {
                    let refused = shown(setup, meta)
                        .write_path(meta.id, &setup.global_file)
                        .err();
                    (meta.id, refused)
                })
                .collect(),
        }
    }

    /// The layer file a save of `meta` goes to: the project's when it is trusted and sets the key,
    /// else the global one. A key a profile or `--config` set is refused (`Loaded::write_path`). Trust and the files are read again here: since the last load the project
    /// file can have appeared, trust can have been given, and another writer can have moved the key.
    fn target(&self, meta: &SettingMeta, trust_override: Option<bool>) -> Result<PathBuf> {
        let laid = self.laid.iter().find(|(id, _)| *id == meta.id);
        if let Some((_, Some(refused))) = laid {
            return Err(anyhow::Error::msg(refused.clone()));
        }
        if !meta.project_settable || laid.is_some() {
            return Ok(self.global.clone());
        }
        // By name alone, as no load reads an untrusted project's file: one that cannot be read must
        // not stop the pick. A name that cannot be checked counts, so the read below reports it.
        let twins = ["yaml", "yml"].map(|extension| self.project.with_extension(extension));
        let Some(file) = std::iter::once(&self.project)
            .chain(&twins)
            .find(|file| file.try_exists().unwrap_or(true))
        else {
            return Ok(self.global.clone());
        };
        if !self.trusted(file, trust_override)? {
            return Ok(self.global.clone());
        }
        let layers = frank_settings::load(&self.global, &self.project, true)?;
        Ok(layers.source(meta.id).unwrap_or(&self.global).to_path_buf())
    }

    /// Whether the project, whose settings file `file` exists, is trusted now.
    fn trusted(&self, file: &Path, trust_override: Option<bool>) -> Result<bool> {
        // A `.yaml` or `.yml` file alone does not make a project need trust: only the full load
        // knows what else in the directory does.
        if file != self.project {
            return Ok(Setup::load(trust_override)?.trusted);
        }
        let global = frank_settings::load(&self.global, &self.project, false)?;
        // `settings.toml` is there, so the project needs trust whatever else it holds, and the
        // other entries that would make it need trust cannot change the answer.
        trust::resolve(&ProjectTrust {
            cwd: &self.cwd,
            agent_dir: &self.agent_dir,
            config_dir_name: &self.config_dir_name,
            mcp_file: frank_settings::FILE,
            resource_dirs: &[],
            extension_roots: &[],
            hook_roots: &[],
            trust_override,
            default: global.settings.default_project_trust,
        })
    }
}

/// The words the settings picker draws, copied from the chat's look when the picker opens.
#[derive(Debug)]
struct SettingsTexts {
    no_matching_settings: String,
    settings_pick_hint: String,
    settings_basic_hint: String,
    settings_tab_basic: String,
    settings_tab_advanced: String,
    settings_choose_hint: String,
    settings_table_notice: String,
    settings_layer_global: String,
    settings_layer_project: String,
    settings_top_level_header: String,
    settings_tab_all: String,
    settings_tab_marker: String,
    settings_tab_separator: String,
    settings_tab_selected: u8,
    settings_tab_idle: u8,
}

impl From<&frank_theme::chat_theme::Look> for SettingsTexts {
    fn from(look: &frank_theme::chat_theme::Look) -> Self {
        Self {
            no_matching_settings: look.no_matching_settings.clone(),
            settings_pick_hint: look.settings_pick_hint.clone(),
            settings_basic_hint: look.settings_basic_hint.clone(),
            settings_tab_basic: look.settings_tab_basic.clone(),
            settings_tab_advanced: look.settings_tab_advanced.clone(),
            settings_choose_hint: look.settings_choose_hint.clone(),
            settings_table_notice: look.settings_table_notice.clone(),
            settings_layer_global: look.settings_layer_global.clone(),
            settings_layer_project: look.settings_layer_project.clone(),
            settings_top_level_header: look.settings_top_level_header.clone(),
            settings_tab_all: look.settings_tab_all.clone(),
            settings_tab_marker: look.settings_tab_marker.clone(),
            settings_tab_separator: look.settings_tab_separator.clone(),
            settings_tab_selected: look.settings_tab_selected,
            settings_tab_idle: look.settings_tab_idle,
        }
    }
}

/// A tab of the `/settings` strip: `Basic` lists the settings in `BASIC`, `All` every setting, and
/// `Category` the settings of one area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Basic,
    All,
    Category(Category),
}

/// The tabs the strip holds, in order. `Basic` is there only while `chat.settingsView` is `basic`.
fn tabs(basic_view: bool) -> Vec<Tab> {
    let mut tabs = Vec::with_capacity(2 + Category::ALL.len());
    if basic_view {
        tabs.push(Tab::Basic);
    }
    tabs.push(Tab::All);
    tabs.extend(Category::ALL.into_iter().map(Tab::Category));
    tabs
}

/// The tab `delta` steps from `tab` in `tabs`, wrapping around.
fn step_tab(tabs: &[Tab], tab: Tab, delta: isize) -> Option<Tab> {
    let at = tabs.iter().position(|shown| *shown == tab)? as isize;
    let count = tabs.len() as isize;
    let next = (at + delta.rem_euclid(count)).rem_euclid(count);
    tabs.get(next as usize).copied()
}

/// Whether `row` belongs to `tab`: the Basic settings on Basic, every row on All, else the rows of
/// the tab's category.
fn tab_holds(tab: Tab, row: &Row) -> bool {
    match tab {
        Tab::Basic => BASIC.iter().any(|basic| basic.id == row.meta.id),
        Tab::All => true,
        Tab::Category(category) => row.meta.category == category,
    }
}

/// The words the strip shows for `tab`. With the Basic tab shown, the every-setting tab is
/// `Advanced`.
fn tab_name(tab: Tab, basic_view: bool, texts: &SettingsTexts) -> &str {
    match tab {
        Tab::Basic => &texts.settings_tab_basic,
        Tab::All if basic_view => &texts.settings_tab_advanced,
        Tab::All => &texts.settings_tab_all,
        Tab::Category(category) => category.label(),
    }
}

/// The rows the chat draws around the settings list on a screen: the tab strip, the hint row, the
/// input box's smallest form (3), the footer, and the topbar (up to 2) and status row.
const BASIC_CHROME_ROWS: u16 = 9;

/// The rows for every settings key, and the list the current filter leaves visible.
#[derive(Debug)]
pub struct Picker {
    rows: Vec<Row>,
    layers: Layers,
    list: SelectList,
    max_visible: usize,
    /// The rows the Basic tab's list shows while nothing is typed: as many of `BASIC` as the screen
    /// has room for, never fewer than `max_visible`.
    basic_visible: usize,
    texts: SettingsTexts,
    tab: Tab,
    query: String,
    editing: Option<&'static SettingMeta>,
    choosing: Option<Choosing>,
    section_headers: bool,
    /// Whether `chat.settingsView` was `basic` when the picker opened. It is read once: the setting
    /// applies to new processes, and the strip must not lose its current tab under the picker.
    basic_view: bool,
    /// The maker the picker's writes name in the change log, set when the picker opens.
    who: String,
}

/// Whether `chat.settingsSectionHeaders` draws a header row above each section's keys.
fn section_headers_on(setup: &Setup) -> bool {
    setup
        .loaded
        .settings
        .get::<ChatSettings>()
        .settings_section_headers
}

/// Whether `chat.settingsView` opens `/settings` on the basic settings.
fn basic_view_on(setup: &Setup) -> bool {
    setup.loaded.settings.get::<ChatSettings>().settings_view == SettingsView::Basic
}

impl Picker {
    /// Opens the picker on a screen `screen_rows` tall; 0 when the height is unknown.
    pub fn open(
        trust_override: Option<bool>,
        max_visible: usize,
        screen_rows: u16,
        texts: &frank_theme::chat_theme::Look,
        who: String,
    ) -> Result<Self> {
        let setup = Setup::load(trust_override)?;
        let rows = load_rows(&setup)?;
        let basic_visible = BASIC
            .len()
            .min(usize::from(screen_rows).saturating_sub(usize::from(BASIC_CHROME_ROWS)))
            .max(max_visible);
        Ok(Self::from_rows(
            rows,
            Layers::of(&setup),
            max_visible,
            basic_visible,
            texts,
            section_headers_on(&setup),
            basic_view_on(&setup),
            who,
        ))
    }

    fn from_rows(
        rows: Vec<Row>,
        layers: Layers,
        max_visible: usize,
        basic_visible: usize,
        texts: &frank_theme::chat_theme::Look,
        section_headers: bool,
        basic_view: bool,
        who: String,
    ) -> Self {
        let mut picker = Self {
            list: SelectList::new(Vec::new(), max_visible),
            rows,
            layers,
            max_visible,
            basic_visible,
            texts: SettingsTexts::from(texts),
            tab: if basic_view { Tab::Basic } else { Tab::All },
            query: String::new(),
            editing: None,
            choosing: None,
            section_headers,
            basic_view,
            who,
        };
        picker.rebuild("");
        picker
    }

    /// The list the overlay draws: the key's options while choosing, else the keys.
    pub fn list(&self) -> &SelectList {
        self.choosing
            .as_ref()
            .map_or(&self.list, |choosing| &choosing.list)
    }

    pub fn move_up(&mut self) {
        match &mut self.choosing {
            Some(choosing) => choosing.list.move_up(),
            None => self.list.move_up(),
        }
        self.refresh_hint();
    }

    pub fn move_down(&mut self) {
        match &mut self.choosing {
            Some(choosing) => choosing.list.move_down(),
            None => self.list.move_down(),
        }
        self.refresh_hint();
    }

    /// Moves `delta` tabs (1 forward, -1 back) and filters the keys to the new tab, keeping the
    /// query. Does nothing while a value is typed or an option list is open.
    pub fn move_tab(&mut self, delta: isize) {
        if self.editing.is_some() || self.choosing.is_some() {
            return;
        }
        let Some(tab) = step_tab(&tabs(self.basic_view), self.tab, delta) else {
            return;
        };
        self.tab = tab;
        let query = self.query.clone();
        self.rebuild(&query);
    }

    /// Narrows the list to the keys matching `query`. The same query keeps the highlight, so a
    /// cursor key that leaves the text alone does not reset it.
    pub fn filter(&mut self, query: &str) {
        if self.editing.is_none() && self.choosing.is_none() && query != self.query {
            self.rebuild(query);
        }
    }

    /// Rebuilds the key list: the current tab's rows, narrowed by `query`, under a tab strip whose
    /// counts ignore the query.
    fn rebuild(&mut self, query: &str) {
        query.clone_into(&mut self.query);
        // Top-level keys first, then each section's keys, so a section reads as one run.
        self.rows
            .sort_by_key(|row| (section_of(row.meta.id), row.meta.id));
        let plain = query.trim().is_empty();
        // The Basic tab lists its settings in table order until something is typed; then it
        // searches every setting, as the All tab does.
        let on_basic = self.tab == Tab::Basic;
        let basic_list = on_basic && plain;
        let shown = if on_basic && !plain {
            Tab::All
        } else {
            self.tab
        };
        let in_tab: Vec<Row> = self
            .rows
            .iter()
            .filter(|row| tab_holds(shown, row))
            .cloned()
            .collect();
        // Headers group the rows only while the setting is on and nothing filters them, so fuzzy
        // ranking is unchanged.
        let grouped = self.section_headers && plain && !basic_list;
        let rows = if basic_list {
            in_tab
        } else {
            fuzzy_filter(&in_tab, query, |row| search_text(row, on_basic))
        };
        let items = if basic_list {
            basic_items()
        } else {
            select_items(
                &rows,
                &self.texts.no_matching_settings,
                grouped,
                &self.texts.settings_top_level_header,
            )
        };
        let details = rows
            .iter()
            .map(|row| (row.meta.id.to_owned(), row.value.clone()))
            .collect::<HashMap<_, _>>();
        let tab_list = tabs(self.basic_view);
        let labels: Vec<String> = tab_list
            .iter()
            .map(|tab| {
                let count = self.rows.iter().filter(|row| tab_holds(*tab, row)).count();
                format!("{} {count}", tab_name(*tab, self.basic_view, &self.texts))
            })
            .collect();
        let selected = tab_list.iter().position(|tab| *tab == self.tab);
        let visible = if basic_list {
            self.basic_visible
        } else {
            self.max_visible
        };
        let list = SelectList::new(items, visible).with_details(details);
        self.list = match selected {
            Some(selected) => list.with_header(tab_strip(labels, selected, &self.texts)),
            None => list,
        };
        self.refresh_hint();
    }

    /// Sets the hint row for what Enter would do now: write which file for the highlighted key,
    /// set the highlighted option, or save the typed value.
    fn refresh_hint(&mut self) {
        if let Some(choosing) = &mut self.choosing {
            let hint = self
                .texts
                .settings_choose_hint
                .replace("{id}", choosing.meta.id);
            choosing.list.set_hint(Some(hint));
            return;
        }
        // While a value is typed, the input box's bottom rule carries the instruction instead.
        if self.editing.is_some() {
            self.list.set_hint(None);
            return;
        }
        if self.tab == Tab::Basic && self.query.trim().is_empty() {
            self.list
                .set_hint(Some(self.texts.settings_basic_hint.clone()));
            return;
        }
        let layer = self
            .list
            .selected()
            .and_then(|item| self.rows.iter().find(|row| row.meta.id == item.value))
            .map_or(&self.texts.settings_layer_global, |row| {
                if row.project {
                    &self.texts.settings_layer_project
                } else {
                    &self.texts.settings_layer_global
                }
            });
        let hint = self.texts.settings_pick_hint.replace("{layer}", layer);
        self.list.set_hint(Some(hint));
    }

    pub fn editing(&self) -> bool {
        self.editing.is_some()
    }

    /// The key of the setting being typed in the input box, `None` when no value is typed.
    pub fn editing_key(&self) -> Option<&'static str> {
        self.editing.map(|meta| meta.id)
    }

    pub fn choosing(&self) -> bool {
        self.choosing.is_some()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn cancel_edit(&mut self) -> Option<String> {
        let query = self.editing.take().map(|_| self.query.clone());
        self.refresh_hint();
        query
    }

    /// Goes back from a key's options to the keys. `false` when no options were open.
    pub fn cancel_choose(&mut self) -> bool {
        let was_choosing = self.choosing.take().is_some();
        self.refresh_hint();
        was_choosing
    }

    pub fn select(&mut self, trust_override: Option<bool>, input: &str) -> Result<Selection> {
        if let Some(meta) = self.editing {
            let saved = self.save(trust_override, meta, input)?;
            self.editing = None;
            self.refresh_hint();
            return Ok(Selection::Changed(saved));
        }
        if let Some(choosing) = &self.choosing {
            let meta = choosing.meta;
            let Some(value) = choosing.list.selected().map(|item| item.value.clone()) else {
                return Ok(Selection::None);
            };
            self.choosing = None;
            return Ok(Selection::Changed(self.save(
                trust_override,
                meta,
                &value,
            )?));
        }
        let setup = Setup::load(trust_override)?;
        let selection = self.select_row(&setup);
        self.refresh_hint();
        Ok(selection)
    }

    /// Enter on the highlighted key. Writes nothing: a boolean or enum opens its options, a typed
    /// key opens the editor, the `theme` key goes to `/theme`, a list or table key gets a notice.
    fn select_row(&mut self, setup: &Setup) -> Selection {
        let Some(id) = self.list.selected().map(|item| item.value.clone()) else {
            return Selection::None;
        };
        let Some(row) = self.rows.iter().find(|row| row.meta.id == id) else {
            return Selection::None;
        };
        let meta = row.meta;
        let current = row.value.clone();
        if meta.id == "theme" {
            return Selection::Theme;
        }
        if let Some(options) = choices(meta, setup) {
            let items = options
                .iter()
                .map(|value| SelectItem {
                    hint: None,
                    directory: false,
                    value: value.clone(),
                    label: format!(
                        "{}{value}",
                        if *value == current {
                            CURRENT_MARK
                        } else {
                            NOT_CURRENT_MARK
                        }
                    ),
                    description: None,
                })
                .collect();
            let mut list = SelectList::new(items, self.max_visible);
            list.select_best_match(&current);
            self.choosing = Some(Choosing { meta, list });
            return Selection::Choose;
        }
        if matches!(
            meta.ty,
            SettingTy::Int | SettingTy::Float | SettingTy::Str | SettingTy::Path
        ) {
            self.editing = Some(meta);
            return Selection::Edit(if current == "unset" {
                String::new()
            } else {
                current
            });
        }
        Selection::Notice(self.texts.settings_table_notice.replace("{id}", meta.id))
    }

    /// Writes `value` to its layer file and loads the settings once, for the picked row and for the
    /// caller. A write that fails changes nothing. The other rows wait for `refresh`.
    fn save(
        &mut self,
        trust_override: Option<bool>,
        meta: &'static SettingMeta,
        value: &str,
    ) -> Result<Box<Saved>> {
        let path = self.layers.target(meta, trust_override)?;
        let flush = frank_settings::write_value_deferred(&path, meta.id, value, &self.who)?;
        let setup = Setup::load(trust_override).and_then(|setup| {
            let new = load_row(&setup, meta)?;
            if let Some(row) = self.rows.iter_mut().find(|row| row.meta.id == meta.id) {
                *row = new;
            }
            self.layers = Layers::of(&setup);
            self.section_headers = section_headers_on(&setup);
            self.show(meta.id);
            Ok(Box::new(setup))
        });
        Ok(Box::new(Saved {
            cycle: Cycle {
                id: meta.id,
                value: value.to_owned(),
            },
            setup,
            flush,
        }))
    }

    /// Reads every row from `setup`, for the keys a pick changed besides the picked one. The chat
    /// calls it once the pick's frame is drawn.
    pub fn refresh(&mut self, setup: &Setup) -> Result<()> {
        self.rows = load_rows(setup)?;
        let selected = self.list.selected().map(|item| item.value.clone());
        self.show(selected.as_deref().unwrap_or_default());
        Ok(())
    }

    /// Rebuilds the list under the same query, with `id` highlighted.
    fn show(&mut self, id: &str) {
        let query = self.query.clone();
        self.rebuild(&query);
        self.list.select_best_match(id);
        self.refresh_hint();
    }
}

/// The values a key can take, in order: a boolean's two, an enum's variants, or the themes the
/// binary knows. `None` for a key that is typed or is a list or table.
fn choices(meta: &'static SettingMeta, setup: &Setup) -> Option<Vec<String>> {
    match meta.ty {
        SettingTy::Bool => Some(vec!["true".to_owned(), "false".to_owned()]),
        SettingTy::Enum(values) => Some(values.iter().map(|value| (*value).to_owned()).collect()),
        SettingTy::Themes => {
            let themes = frank_theme::chat_theme::theme_names(&setup.agent_dir);
            // `auto` is only a value of `theme`; `chat.lightTheme` and `chat.darkTheme` must name a
            // theme the chat can draw, and `auto` is not one.
            if meta.id == "theme" {
                Some(themes)
            } else {
                Some(
                    themes
                        .into_iter()
                        .filter(|name| name != frank_theme::chat_theme::AUTO_THEME)
                        .collect(),
                )
            }
        }
        _ => None,
    }
}

/// The layers a key's value is read from.
fn shown<'a>(setup: &'a Setup, meta: &SettingMeta) -> &'a frank_settings::Loaded {
    if meta.project_settable {
        &setup.loaded
    } else {
        &setup.global_only
    }
}

/// The section a key belongs to: the id before its first dot, or `None` for a top-level key.
fn section_of(id: &str) -> Option<&str> {
    id.split_once('.').map(|(section, _)| section)
}

fn load_rows(setup: &Setup) -> Result<Vec<Row>> {
    frank_settings::registry()
        .iter()
        .map(|meta| load_row(setup, meta))
        .collect()
}

fn load_row(setup: &Setup, meta: &'static SettingMeta) -> Result<Row> {
    let project = meta.project_settable
        && setup
            .loaded
            .source(meta.id)
            .is_some_and(|p| !frank_settings::is_layer_of(p, &setup.global_file));
    Ok(Row {
        meta,
        value: frank_settings::value_of(&shown(setup, meta).settings, &setup.app, meta.id)?,
        project,
    })
}

/// The tab strip for a popup of the width it is drawn at. `tabs` holds each tab's text; the
/// selected tab gets the marker and the selected colour, the others the idle colour. When the
/// strip is wider than the popup, it shows the tabs `strip_window` picks around the selected one,
/// with `…` where tabs are cut off.
fn tab_strip(
    tabs: Vec<String>,
    selected: usize,
    texts: &SettingsTexts,
) -> impl Fn(usize) -> Line<'static> + 'static {
    let marker = texts.settings_tab_marker.clone();
    let separator = texts.settings_tab_separator.clone();
    let selected_style = Style::default().fg(Color::Indexed(texts.settings_tab_selected));
    let idle_style = Style::default().fg(Color::Indexed(texts.settings_tab_idle));
    move |width| {
        let cells: Vec<String> = tabs
            .iter()
            .enumerate()
            .map(|(tab, text)| {
                if tab == selected {
                    format!("{marker}{text}")
                } else {
                    text.clone()
                }
            })
            .collect();
        let last = cells.len() - 1;
        let widths: Vec<usize> = cells
            .iter()
            .enumerate()
            .map(|(tab, cell)| {
                visible_width(cell)
                    + if tab == last {
                        0
                    } else {
                        visible_width(&separator)
                    }
            })
            .collect();
        let mut window = strip_window(&widths, selected, width);
        if window != (0..cells.len()) {
            // Each `…` takes one column.
            window = strip_window(&widths, selected, width.saturating_sub(2));
        }
        let mut spans = Vec::new();
        if window.start > 0 {
            spans.push(Span::styled("…", idle_style));
        }
        for tab in window.clone() {
            let style = if tab == selected {
                selected_style
            } else {
                idle_style
            };
            spans.push(Span::styled(cells[tab].clone(), style));
            if tab + 1 < window.end {
                spans.push(Span::styled(separator.clone(), idle_style));
            }
        }
        if window.end < cells.len() {
            spans.push(Span::styled("…", idle_style));
        }
        Line::from(spans)
    }
}

/// The text a search matches a row on: its key. On the Basic tab a Basic setting also matches on
/// its plain name.
fn search_text(row: &Row, basic_tab: bool) -> Cow<'static, str> {
    match BASIC
        .iter()
        .find(|basic| basic_tab && basic.id == row.meta.id)
    {
        Some(basic) => Cow::Owned(format!("{} {}", row.meta.id, basic.name)),
        None => Cow::Borrowed(row.meta.id),
    }
}

/// One item per Basic setting, in table order: the plain name, then what the setting says. The
/// value is the key, so a pick and the notice after it name the setting by its id.
fn basic_items() -> Vec<SelectItem> {
    BASIC
        .iter()
        .map(|basic| SelectItem {
            hint: None,
            directory: false,
            value: basic.id.to_owned(),
            label: basic.name.to_owned(),
            description: Some(basic.says.to_owned()),
        })
        .collect()
}

/// One item per key: the key as the name, then its apply scope and description. The value is the
/// item's detail, which the list draws between the two. When `grouped`, the first key of each
/// section follows a header item named for the section; a header has an empty value, so the list
/// never selects it.
fn select_items(
    rows: &[Row],
    empty_label: &str,
    grouped: bool,
    top_level_header: &str,
) -> Vec<SelectItem> {
    if rows.is_empty() {
        return vec![SelectItem {
            hint: None,
            directory: false,
            value: String::new(),
            label: empty_label.to_owned(),
            description: None,
        }];
    }
    let mut items = Vec::with_capacity(rows.len());
    let mut previous = None;
    for row in rows {
        let section = section_of(row.meta.id);
        if grouped && previous != Some(section) {
            items.push(SelectItem {
                hint: None,
                directory: false,
                value: String::new(),
                label: section.unwrap_or(top_level_header).to_owned(),
                description: None,
            });
        }
        previous = Some(section);
        items.push(SelectItem {
            hint: None,
            directory: false,
            value: row.meta.id.to_owned(),
            label: row.meta.id.to_owned(),
            description: Some(format!("{} · {}", apply_words(row.meta.id), row.meta.doc)),
        });
    }
    items
}

