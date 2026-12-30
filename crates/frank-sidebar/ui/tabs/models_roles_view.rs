//! Keyboard Roles view. The host publishes the rows. A subrole, when
//! set, is the same role with its layer merged on top.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use crossterm::event::KeyCode;
use frank_loader::Effort;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::agent_colors::seat_color;
use super::models_roles_edit_table::{
    Cell, Col, Columns, clip_start, detail_line, dim, display_model, draft_line, fallback_line,
    filled, table_line,
};
use super::models_roles_overview::{overview_line, replace_thinking_cell, thinking_strip};
use super::models_roles_order::is_frank_seat;
use super::role_layers::{self, ResolvedLayer};

const MODEL_MAX: usize = 40;
/// The status of a published list with no role, as in a home `frank init` was never run in.
const NO_ROLES: &str = "No roles here. Run `frank init` to create them.";
pub(super) const THINK_W: usize = 37;
/// The seven thinking levels in ascending order, as the strip draws them.
pub(crate) const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// The edit table's selected-row background (`models_roles_edit_table.rs`).
const SELECTED_BG: Color = Color::Indexed(237);
/// The edit table's Role, Model and Thinking columns are always visible, so the Thinking cell is
/// the span after the mark, the Role and Model cells, and their gaps, and the Model cell is the
/// span after the mark, the Role cell and their gap.
pub(super) const EDIT_THINKING_SPAN: usize = 5;
pub(super) const EDIT_MODEL_SPAN: usize = 3;
/// The edit table's `MODEL_FLOOR`: the Model column never clips below its header.
pub(super) const EDIT_MODEL_FLOOR: usize = 5;

/// The catalog facts of one model the picker lists, keyed in the view by `provider/id`.
/// Public because the chat's sidebar feed builds the map it publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelFacts {
    pub id: String,
    pub name: String,
    pub provider: String,
    /// Whether the row reasons; `None` when the catalog row does not say.
    pub reasoning: Option<bool>,
    /// The input modalities the row accepts, as their wire names (`text`, `image`); empty when unknown.
    pub input: Vec<String>,
    /// The input window in tokens; `None` when the row states none.
    pub context_window: Option<u64>,
    /// Output tokens requested per reply; `None` when the row states none.
    pub max_tokens: Option<u32>,
    /// The account labels the row draws its key from; empty when the row names none.
    pub accounts: Vec<String>,
    /// Input price in nano-USD per million tokens; `None` when the catalog states no price.
    pub input_price: Option<i64>,
    /// Output price in nano-USD per million tokens; `None` when the catalog states no price.
    pub output_price: Option<i64>,
}

/// Which column set the open model picker draws: the default columns, every catalog column, or the
/// limits and prices.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PickerView {
    #[default]
    Default,
    All,
    Limits,
}

impl PickerView {
    /// The next column set in the `c` cycle: Default, All, Limits, Default.
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::All,
            Self::All => Self::Limits,
            Self::Limits => Self::Default,
        }
    }
}

/// One option the open model picker lists: the `provider/id` key it selects and the catalog facts
/// the table draws, absent when the catalog row is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerOption {
    pub key: String,
    pub facts: Option<ModelFacts>,
}

/// One value the docked Roles tab hands its host to save: a settings row, where `None` removes it, or
/// a role's fallback chain.
pub enum RoleSave { Model { role: String, value: Option<String> }, Thinking { role: String, value: Option<String> }, Panel { role: String, entries: Vec<String> }, Fallbacks { role: String, entries: Vec<String> } }

pub type RoleSaver = Box<dyn Fn(&RoleSave) -> Result<(), String> + Send + Sync>;

/// The settings rows as the files hold them, so an undo puts back the row itself, or its absence.
#[derive(Clone, Debug, Default)]
pub struct SavedRoles {
    pub models: BTreeMap<String, String>,
    pub levels: BTreeMap<String, String>,
    /// Each role's fallbacks as its `agent.md` holds them, aliases kept.
    pub chains: BTreeMap<String, Vec<String>>,
}

/// A seat's values at one moment: as shown, and as the settings rows hold them.
#[derive(Clone, PartialEq, Eq)]
struct SeatBase {
    model: Option<String>,
    saved_model: Option<String>,
    level: Option<String>,
    saved_level: Option<String>,
    fallbacks: Vec<String>,
    panel: Vec<String>,
}

pub(crate) struct SeatEdits { pub edited: bool, pub was_model: Option<String>, pub was_thinking: Option<String> }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field { Model, Fallbacks, Thinking, Panel, ModelDefaults }

impl Field {
    fn name(self) -> &'static str {
        match self { Field::Model => "Model", Field::Fallbacks => "Fallbacks", Field::Thinking => "Thinking", Field::Panel => "Panel", Field::ModelDefaults => "Model defaults" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProviderEntry {
    pub name: String,
    pub models: Vec<String>,
    pub configured: bool,
}

struct View {
    rows: Vec<ResolvedLayer>,
    selected: usize,
    field: Field,
    known: Vec<String>,
    /// The catalog facts of each known model, keyed by its `provider/id` option key.
    facts: BTreeMap<String, ModelFacts>,
    /// Each seat's review panel (`task.panels`), keyed by role name.
    panels: BTreeMap<String, Vec<String>>,
    providers: Vec<ProviderEntry>,
    /// The provider the user moved the highlight to; `None` until then.
    provider_selected: Option<usize>,
    provider_focus: bool,
    picker: bool,
    picker_selected: usize,
    /// Which column set the open picker draws; `c` cycles it.
    picker_view: PickerView,
    /// The open picker's typed filter.
    picker_filter: String,
    /// Each edited seat's values from before its first edit, keyed by role and subrole.
    bases: BTreeMap<(String, Option<String>), SeatBase>,
    saved: SavedRoles,
    saver: Option<RoleSaver>,
    /// Where the fallback highlight was last put. It may point past the current chain, so read it
    /// through `highlighted_fallback`.
    fallback_selected: usize,
    editing: bool,
    draft: String,
    status: String,
    /// A standalone host's hint row: the keys that work there. `None` is the docked chat.
    standalone_hint: Option<&'static str>,
    host_save: bool,
    /// The queued Model save: the role and its row's value, `None` to remove the row.
    host_save_queue: Option<(String, Option<String>)>,
    host_thinking_queue: Option<(String, String)>,
}

fn view() -> &'static Mutex<View> {
    static VIEW: OnceLock<Mutex<View>> = OnceLock::new();
    VIEW.get_or_init(|| Mutex::new(fresh_view()))
}

/// The role the sidebar's cursor is on. Read only: the selection does not move.
pub fn selected_role_name() -> Option<String> {
    let guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.rows.get(guard.selected).map(|row| row.role.clone())
}

/// The live role rows as the Roles body draws them. Read only.
pub(crate) fn panel_rows() -> Vec<ResolvedLayer> {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).rows.clone()
}

/// The index of the row the sidebar's cursor is on, for the docked Roles body. Read only.
pub(crate) fn panel_selected() -> usize {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).selected
}

/// The seat's review panel, for the docked Roles body; empty when it has none. Read only.
pub(crate) fn panel_of(seat: &str) -> Vec<String> {
    let guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.panels.get(seat).cloned().unwrap_or_default()
}

/// The edit state the docked Roles body draws: the focused field, the edit draft, the model picker and the last status. Read only.
pub(crate) struct EditState {
    pub field: &'static str,
    pub editing: bool,
    pub draft: String,
    /// The focused provider's name, or `-` when there is none, while provider focus is on.
    pub provider: Option<String>,
    /// The open picker's typed filter.
    pub filter: String,
    /// The picker's options and the index it is on, when the picker is open.
    pub picker: Option<(Vec<PickerOption>, usize)>,
    /// Which column set the open picker draws.
    pub picker_view: PickerView,
    pub status: String,
    pub standalone_hint: Option<&'static str>,
}

pub(crate) fn edit_state() -> EditState {
    let guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    let provider = highlighted_provider(&guard).and_then(|index| guard.providers.get(index));
    let picker = guard.picker.then(|| {
        let options: Vec<PickerOption> = picker_options(&guard).into_iter().map(|key| PickerOption { facts: guard.facts.get(&key).cloned(), key }).collect();
        (options, guard.picker_selected)
    });
    EditState {
        field: guard.field.name(),
        editing: guard.editing,
        draft: guard.draft.clone(),
        provider: guard.provider_focus.then(|| provider.map_or_else(|| "-".to_owned(), |provider| provider.name.clone())),
        filter: guard.picker_filter.clone(),
        picker,
        picker_view: guard.picker_view,
        status: guard.status.clone(),
        standalone_hint: guard.standalone_hint,
    }
}

fn fresh_view() -> View {
    View {
        rows: Vec::new(),
        field: Field::Model,
        selected: 0,
        known: Vec::new(),
        facts: BTreeMap::new(),
        panels: BTreeMap::new(),
        providers: Vec::new(),
        provider_selected: None,
        provider_focus: false,
        picker: false,
        picker_selected: 0,
        picker_view: PickerView::default(),
        picker_filter: String::new(),
        bases: BTreeMap::new(),
        saved: SavedRoles::default(),
        saver: None,
        fallback_selected: 0,
        editing: false,
        draft: String::new(),
        status: String::new(),
        standalone_hint: None,
        host_save: false,
        host_save_queue: None,
        host_thinking_queue: None,
    }
}
#[derive(Clone, Debug, Default)]
struct ActiveRoot { role: Option<String>, model: String, thinking: String }

fn active_root() -> &'static Mutex<ActiveRoot> {
    static ROOT: OnceLock<Mutex<ActiveRoot>> = OnceLock::new();
    ROOT.get_or_init(|| Mutex::new(ActiveRoot::default()))
}

pub fn set_active_root(role: Option<&str>, model: &str, thinking: &str) {
    *active_root().lock().unwrap_or_else(|poison| poison.into_inner()) = ActiveRoot {
        role: role.map(str::to_owned),
        model: model.to_owned(),
        thinking: thinking.to_owned(),
    };
}
/// Marks this process as a standalone host, whose Roles body draws `hint` as its key row and
/// claims no save to settings.
pub fn set_standalone_hint(hint: &'static str) {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).standalone_hint = Some(hint);
}

/// Replaces every seat's review panel (`task.panels`).
pub fn set_panels(panels: BTreeMap<String, Vec<String>>) {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).panels = panels;
}

pub fn set_saver(saver: RoleSaver) {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).saver = Some(saver);
}

pub fn set_saved(saved: SavedRoles) {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).saved = saved;
}

pub(crate) fn seat_edits(row: &ResolvedLayer) -> SeatEdits {
    let guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    let Some(base) = guard.bases.get(&(row.role.clone(), row.subrole.clone())) else {
        return SeatEdits { edited: false, was_model: None, was_thinking: None };
    };
    let now = seat_values(&guard, row);
    SeatEdits {
        edited: now != *base,
        was_model: (now.model != base.model).then(|| base.model.clone().unwrap_or_else(|| "-".to_owned())),
        was_thinking: (now.level != base.level).then(|| base.level.clone().unwrap_or_else(|| "off".to_owned())),
    }
}

/// The seat's level name as shown, `off` and `minimal` included (Effort has neither).
pub(crate) fn level_of(row: &ResolvedLayer) -> Option<String> {
    level_in(&view().lock().unwrap_or_else(|poison| poison.into_inner()), row)
}

fn level_in(view: &View, row: &ResolvedLayer) -> Option<String> {
    if let Some(level) = &row.spec.reasoning {
        return Some(effort_name(level.clone()).to_owned());
    }
    if row.subrole.is_some() {
        return None;
    }
    view.saved.levels.get(&row.role).map(|level| level.trim().to_ascii_lowercase()).filter(|level| level == "off" || level == "minimal")
}

/// Settings rows and the review panel belong to the base seat, so a subrole row has none. A host
/// pick on a subrole row writes the role's settings rows, so under `host_save` it has those.
fn seat_values(view: &View, row: &ResolvedLayer) -> SeatBase {
    let base = row.subrole.is_none();
    let rows = base || view.host_save;
    SeatBase {
        model: row.spec.model.clone(),
        saved_model: view.saved.models.get(&row.role).filter(|_| rows).cloned(),
        level: level_in(view, row),
        saved_level: view.saved.levels.get(&row.role).filter(|_| rows).cloned(),
        fallbacks: row.spec.fallback_chain.clone().unwrap_or_default(),
        panel: view.panels.get(&row.role).filter(|_| base).cloned().unwrap_or_default(),
    }
}

/// A base row shows the chain its `agent.md` holds, which a lane launch uses.
fn show_saved_chains(view: &mut View) {
    let View { rows, saved, .. } = view;
    for row in rows.iter_mut().filter(|row| row.subrole.is_none()) {
        if let Some(chain) = saved.chains.get(&row.role) {
            row.spec.fallback_chain = (!chain.is_empty()).then(|| chain.clone());
        }
    }
}

/// The `provider/id` keys grouped into one entry per provider, in name order.
fn group_providers(known: &[String]) -> Vec<ProviderEntry> {
    let mut grouped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for key in known {
        grouped.entry(split_shown(key).0).or_default().push(key.clone());
    }
    grouped
        .into_iter()
        .map(|(name, models)| ProviderEntry { name: name.to_owned(), models, configured: true })
        .collect()
}

/// The highlighted provider's index. The redesign highlights the first until the user moves; classic
/// highlights none, so its picker lists every model.
fn highlighted_provider(view: &View) -> Option<usize> {
    view.provider_selected.or_else(|| crate::ui::strip::is_redesign().then_some(0))
}

/// The highlighted fallback of the current row: an entry of its chain, `None` when the chain is empty.
fn highlighted_fallback(view: &View) -> Option<usize> {
    let chain = view.rows.get(view.selected)?.spec.fallback_chain.as_deref()?;
    Some(view.fallback_selected.min(chain.len().checked_sub(1)?))
}

pub fn publish(rows: Vec<ResolvedLayer>, known: Vec<String>, facts: BTreeMap<String, ModelFacts>) {
    let mut guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    let old_selected = guard.selected;
    let old_seat = guard.rows.get(guard.selected).map(|r| (r.role.clone(), r.subrole.clone()));
    // The highlight is a number: a shown or picked provider is kept by name.
    let held = (guard.provider_focus || guard.provider_selected.is_some())
        .then(|| highlighted_provider(&guard).and_then(|index| guard.providers.get(index)).map(|provider| provider.name.clone()))
        .flatten();
    // The open picker's highlight is a number, so its model is read before the list changes.
    let picked = guard.picker.then(|| picker_options(&guard).into_iter().nth(guard.picker_selected)).flatten();
    // The fallback highlight is a number too: its role and model are read before the rows change.
    let held_fallback = highlighted_fallback(&guard).and_then(|index| {
        let row = guard.rows.get(guard.selected)?;
        let model = row.spec.fallback_chain.as_ref()?.get(index)?;
        Some((row.role.clone(), row.subrole.clone(), index, model.clone()))
    });
    guard.rows = rows;
    show_saved_chains(&mut guard);
    guard.known = known;
    guard.facts = facts;
    // The providers come from the published models.
    let providers = group_providers(&guard.known);
    guard.provider_selected = held.and_then(|name| providers.iter().position(|provider| provider.name == name));
    guard.providers = providers;
    // Preserve the selected seat by name. An open picker or draft belongs to that seat alone, so
    // it closes when the seat is gone rather than move to another row.
    if let Some((role, subrole)) = old_seat {
        let exact = guard.rows.iter().position(|r| r.role == role && r.subrole == subrole);
        if exact.is_none() && (guard.picker || guard.editing) {
            close_picker(&mut guard);
            guard.editing = false;
            let seat = subrole.map_or_else(|| role.clone(), |subrole| format!("{role}/{subrole}"));
            guard.status = format!("{seat} was removed, nothing saved");
        }
        guard.selected = exact.or_else(|| guard.rows.iter().position(|r| r.role == role)).unwrap_or(0);
    } else {
        guard.selected = old_selected.min(guard.rows.len().saturating_sub(1));
    }
    // The picker stays on its model, and closes when the new list does not have it.
    if let Some(model) = picked.filter(|_| guard.picker) {
        match picker_options(&guard).iter().position(|option| *option == model) {
            Some(index) => guard.picker_selected = index,
            None => close_picker(&mut guard),
        }
    }
    if guard.rows.is_empty() {
        guard.status = NO_ROLES.to_owned();
    } else if guard.status == NO_ROLES {
        guard.status.clear();
    }
    // Preserve editing, field, draft, and any other status
    // The fallback highlight stays on its role's model, and at its place when that entry is gone.
    if let Some((role, subrole, index, model)) = held_fallback {
        let row = guard.rows.get(guard.selected).filter(|row| row.role == role && row.subrole == subrole);
        let chain = row.and_then(|row| row.spec.fallback_chain.as_deref()).unwrap_or_default();
        let kept = if chain.get(index) == Some(&model) { Some(index) } else { chain.iter().position(|entry| *entry == model) };
        guard.fallback_selected = kept.unwrap_or(index);
    }
}
pub(super) fn set_catalog(providers: Vec<ProviderEntry>, known: Vec<String>) {
    let mut guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    // A host's published catalog is the current one, so the tab's own file does not replace it.
    if !guard.known.is_empty() {
        return;
    }
    guard.providers = providers;
    guard.known = known;
    guard.provider_selected = None;
    guard.picker_selected = 0;
}

fn header_lines() -> Vec<String> {
    let root = active_root().lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    let model = display_model(&root.model);
    let active_line = root.role.as_deref().map_or_else(
        || {
            format!(
                "Active root: unroled · {model} · thinking {}",
                root.thinking
            )
        },
        |role| format!("Active root: {role} · {model} · thinking {}", root.thinking),
    );
    vec!["Models · roles · r: model list · Up/Down move · Enter edit · Esc close".to_owned(), active_line]
}

fn edit_mode(guard: &View) -> bool {
    guard.editing || guard.picker || guard.provider_focus || guard.field != Field::Model
}

fn render_lines(width: usize) -> Vec<Line<'static>> {
    let guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    let mut lines: Vec<Line<'static>> = header_lines().into_iter().map(Line::from).collect();
    if edit_mode(&guard) {
        lines.extend(edit_lines(&guard, width));
    } else {
        let model_w = guard.rows.iter().map(|row| display_model(row.spec.model.as_deref().or(row.error.as_deref()).unwrap_or("-")).chars().count()).fold("Model".len(), usize::max).min(MODEL_MAX);
        let header = overview_line(
            [
                "Role",
                "Provider",
                "Model",
                "Thinking",
                "Source",
                "Fallbacks",
                "Subrole",
            ],
            None,
            model_w,
            width,
        );
        let mut header_spans = vec![Span::raw("  ")];
        header_spans.extend(header.spans.into_iter().map(|span| {
            Span::styled(span.content, Style::default().add_modifier(Modifier::BOLD))
        }));
        lines.push(Line::from(header_spans));
        let mut group = None;
        for (index, row) in guard.rows.iter().enumerate() {
            let frank = is_frank_seat(&row.role);
            if group != Some(frank) {
                let label = if frank { "Frank" } else { "Other" };
                lines.push(Line::from(label));
                group = Some(frank);
            }
            let selected = index == guard.selected;
            let mark = if selected { ">" } else { " " };
            let raw_model = row.spec.model.as_deref().or(row.error.as_deref()).unwrap_or("-");
            let (provider, shown_model) = split_shown(raw_model);
            let model = display_model(shown_model);
            let current = row.spec.reasoning.as_ref().map(|level| effort_name(level.clone()));
            let thinking = thinking_strip(THINKING_LEVELS, current);
            let fallback = row.spec.fallback_chain.as_ref().map_or(0, Vec::len).to_string();
            let subrole = row.subrole.as_deref().unwrap_or("-");
            let line = overview_line(
                [
                    &row.role,
                    provider,
                    model,
                    "",
                    row.source.as_str(),
                    &fallback,
                    subrole,
                ],
                Some(thinking),
                model_w,
                width,
            );
            let mut spans = vec![Span::raw(format!("{mark} "))];
            spans.extend(line.spans);
            if selected {
                for span in &mut spans {
                    span.style = span.style.bg(SELECTED_BG);
                }
            }
            lines.push(Line::from(spans));
        }
    }
    if !guard.editing && !guard.status.is_empty() { lines.push(Line::from(guard.status.clone())); }
    lines
}

fn field_col(field: Field) -> Option<Col> {
    match field { Field::Model => Some(Col::Model), Field::Thinking => Some(Col::Thinking), Field::Fallbacks => Some(Col::Fallbacks), Field::Panel | Field::ModelDefaults => None }
}

pub(crate) fn defaults_text(row: &ResolvedLayer) -> String {
    row.spec.model_defaults.as_ref().map_or_else(
        || "-".to_owned(),
        |value| {
            format!(
                "model:{} fallback:{} thinking:{}",
                value.model.as_deref().map_or("-", display_model),
                value
                    .fallback_chain
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), |items| items.iter().map(|item| display_model(item)).collect::<Vec<_>>().join(",")),
                value
                    .reasoning
                    .as_ref()
                    .map_or("-", |level| effort_name(level.clone()))
            )
        },
    )
}

fn edit_lines(guard: &View, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(format!("Providers ({})  |  Roles ({})  [editing {}]", guard.providers.len(), guard.rows.len(), guard.field.name()))];
    let highlighted = highlighted_provider(guard);
    let active_provider = highlighted.and_then(|index| guard.providers.get(index));
    let filtered: Vec<&String> = guard.known.iter().filter(|model| active_provider.is_none_or(|provider| provider.models.contains(model))).collect();
    for (index, provider) in guard.providers.iter().enumerate() {
        let mark = if guard.provider_focus && highlighted == Some(index) { ">" } else { " " };
        lines.push(Line::from(format!("{mark} {} ({}){}", provider.name, provider.models.len(), if provider.configured { "" } else { " [unconfigured]" })));
    }
    if guard.picker {
        lines.push(Line::from("Select model:"));
        for (index, model) in filtered.iter().enumerate() {
            lines.push(Line::from(format!(
                "{} {}",
                if index == guard.picker_selected {
                    ">"
                } else {
                    " "
                },
                display_model(model)
            )));
        }
    }
    let extras = guard.rows.iter().any(|row| {
        row.spec
            .skills_autoload
            .as_ref()
            .is_some_and(|items| !items.is_empty())
            || row.spec.playbook.is_some()
    });
    let model_min = guard
        .rows
        .iter()
        .map(|row| {
            display_model(
                row.spec
                    .model
                    .as_deref()
                    .or(row.error.as_deref())
                    .unwrap_or("-"),
            )
            .chars()
            .count()
        })
        .fold("Model".len(), usize::max)
        .min(MODEL_MAX);
    let columns = Columns::for_width(width, extras, model_min);
    let field = field_col(guard.field);
    let header = Col::ALL.map(|col| Cell::new(col.title(), Style::default().add_modifier(Modifier::BOLD)));
    let header = table_line(columns, header, false, field);
    let model_w = header
        .spans
        .get(EDIT_MODEL_SPAN)
        .map_or(0, |span| span.content.chars().count());
    let thinking_w = header
        .spans
        .get(EDIT_THINKING_SPAN)
        .map_or(0, |span| span.content.chars().count());
    let steal = THINK_W
        .saturating_sub(thinking_w)
        .min(model_w.saturating_sub(EDIT_MODEL_FLOOR));
    let header_style = header
        .spans
        .get(EDIT_THINKING_SPAN)
        .map_or_else(Style::default, |span| span.style);
    let header = replace_thinking_cell(
        header,
        steal,
        vec![Span::styled("Thinking", header_style)],
    );
    lines.push(header);
    let mut group = None;
    for (index, row) in guard.rows.iter().enumerate() {
        // An open draft belongs to the cursor row, which it marks under provider focus too.
        let drafting = guard.editing && index == guard.selected;
        let selected = drafting || (!guard.provider_focus && index == guard.selected);
        let draft_in = |field: Field| drafting && guard.field == field;
        let frank = is_frank_seat(&row.role);
        if group != Some(frank) {
            let label = if frank { "Frank" } else { "Other" };
            lines.push(Line::from(label));
            group = Some(frank);
        }
        let model = if draft_in(Field::Model) {
            clip_start(&guard.draft, model_w.saturating_sub(steal))
        } else {
            display_model(row.spec.model.as_deref().or(row.error.as_deref()).unwrap_or("-")).to_owned()
        };
        let thinking = if draft_in(Field::Thinking) {
            vec![Span::raw(clip_start(&guard.draft, thinking_w + steal))]
        } else {
            thinking_strip(THINKING_LEVELS, row.spec.reasoning.as_ref().map(|level| effort_name(level.clone())))
        };
        let skills = row.spec.skills_autoload.as_ref().map_or_else(|| "-".to_owned(), |items| items.iter().map(|item| item.strip_suffix('?').unwrap_or(item)).collect::<Vec<_>>().join(","));
        let playbook = row.spec.playbook.as_deref().unwrap_or("-").to_owned();
        let fallbacks = row.spec.fallback_chain.as_ref().map_or(0, Vec::len);
        let role_style = Style::default().fg(seat_color(&row.role));
        let (model_style, skills_style, playbook_style, fallback_style) = (filled(model != "-"), filled(skills != "-"), filled(playbook != "-"), filled(fallbacks > 0));
        let cells = [
            Cell::new(row.role.clone(), role_style),
            Cell::new(model, model_style),
            Cell::new(String::new(), Style::default()),
            Cell::new(skills, skills_style),
            Cell::new(playbook, playbook_style),
            Cell::new(fallbacks.to_string(), fallback_style),
        ];
        let line = table_line(columns, cells, selected, if selected { field } else { None });
        let highlighted = selected && guard.field == Field::Thinking;
        let thinking = thinking
            .into_iter()
            .map(|mut span| {
                if selected {
                    span.style = span.style.bg(SELECTED_BG);
                }
                if highlighted {
                    span.style = span.style.add_modifier(Modifier::REVERSED);
                }
                span
            })
            .collect::<Vec<_>>();
        lines.push(replace_thinking_cell(line, steal, thinking));
        // A refused save says why under its row: the foot of a long list is off screen.
        if drafting && !guard.status.is_empty() {
            lines.push(Line::from(format!("  {}", guard.status)));
        }
        if selected {
            lines.push(if draft_in(Field::ModelDefaults) {
                draft_line(columns, "model defaults  ", &guard.draft)
            } else {
                detail_line(columns, &format!("model defaults  {}", defaults_text(row)), guard.field == Field::ModelDefaults)
            });
            // A chain does not fit the narrow Fallbacks count column, so its draft takes the chain's lines.
            if draft_in(Field::Fallbacks) {
                lines.push(draft_line(columns, "→ ", &guard.draft));
            } else if let Some(items) = &row.spec.fallback_chain {
                let highlighted = highlighted_fallback(guard);
                for (fallback_index, fallback) in items.iter().enumerate() {
                    let marked = Some(fallback_index) == highlighted;
                    lines.push(fallback_line(columns, display_model(fallback), marked));
                }
            }
        }
    }
    lines.push(Line::styled("Left/Right field · Tab provider focus · +/- step · f add fallback · K/J move selected fallback · t cycle thinking · Delete remove fallback", dim()));
    lines
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    frame.render_widget(ratatui::widgets::Paragraph::new(render_lines(usize::from(area.width))), area);
}

/// The body line of the cursor in the list, edit table or picker `width` cells wide: the first `>` mark.
pub(super) fn cursor_line(width: usize) -> Option<usize> {
    render_lines(width).iter().position(|line| line.spans.first().is_some_and(|span| span.content.starts_with('>')))
}

pub fn roles_mode() -> &'static std::sync::atomic::AtomicBool {
    static MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    &MODE
}
pub fn editing() -> bool {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).editing
}
fn split_suffix(raw: &str) -> (&str, Option<&str>) {
    const SUFFIXES: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "off"];
    let raw = raw.trim();
    match raw.rsplit_once(':') {
        Some((base, suffix)) if SUFFIXES.contains(&suffix) => (base, Some(suffix)),
        _ => (raw, None),
    }
}

/// Split a model id into (provider, model) if it's in format "provider/id".
/// If raw starts with '@', return (empty, display). Otherwise, if it contains '/',
/// split it and return both parts if both are non-empty.
fn split_shown(raw: &str) -> (&str, &str) {
    if raw.starts_with('@') {
        ("", raw)
    } else if let Some((provider, model)) = raw.split_once('/') {
        if !provider.is_empty() && !model.is_empty() {
            (provider, model)
        } else {
            ("", raw)
        }
    } else {
        ("", raw)
    }
}
pub fn set_host_save(enabled: bool) {
    let mut guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.host_save = enabled;
}

/// The queued Model save: the role and its row's value, `None` to remove the row.
pub fn take_host_save() -> Option<(String, Option<String>)> {
    let mut guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.host_save_queue.take()
}

/// The queued Thinking save: the role and its level name, empty when the level is cleared.
pub fn take_host_thinking() -> Option<(String, String)> {
    let mut guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.host_thinking_queue.take()
}

pub fn picking() -> bool {
    view().lock().unwrap_or_else(|poison| poison.into_inner()).picker
}

/// A comma-separated chain; empty or `-` is no entries.
fn list_entries(input: &str) -> Vec<String> {
    if input == "-" {
        return Vec::new();
    }
    input.split(',').map(str::trim).filter(|item| !item.is_empty()).map(str::to_owned).collect()
}

/// The level name a Thinking draft saves; `None` clears the row. A seat with no model refuses.
fn thinking_value(view: &View, role: &str, input: &str) -> Result<Option<String>, String> {
    let row = view.rows.get(view.selected).ok_or_else(|| "no role selected".to_owned())?;
    if row.spec.model.is_none() {
        return Err(format!("NO_MODEL: role {role} has no model; set a model before its thinking level"));
    }
    let level = input.to_ascii_lowercase();
    match level.as_str() {
        "" | "-" => Ok(None),
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => Ok(Some(level)),
        _ => Err(format!("invalid thinking level {input:?}; use off, minimal, low, medium, high, xhigh, max")),
    }
}

fn effort(level: &str) -> Option<Effort> {
    match level {
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

fn save_value(view: &View, save: &RoleSave) -> Result<(), String> {
    let saver = view.saver.as_ref().ok_or_else(|| match save {
        RoleSave::Panel { .. } => "no settings file to save the panel in".to_owned(),
        RoleSave::Model { .. } | RoleSave::Thinking { .. } => "no settings file to save the row in".to_owned(),
        RoleSave::Fallbacks { .. } => "no seat file to save the chain in".to_owned(),
    })?;
    saver(save)
}

/// Writes a row the host took from the queues, through the installed saver.
pub fn save_row(save: &RoleSave) -> Result<(), String> {
    save_value(&view().lock().unwrap_or_else(|poison| poison.into_inner()), save)
}

fn set_row(rows: &mut BTreeMap<String, String>, role: &str, value: Option<String>) {
    match value {
        Some(value) => { rows.insert(role.to_owned(), value); }
        None => { rows.remove(role); }
    }
}

fn set_level(view: &mut View, level: Option<Effort>) {
    let Some(row) = view.rows.get_mut(view.selected) else { return; };
    row.spec.reasoning = level;
}

fn set_panel(view: &mut View, role: &str, entries: Vec<String>) {
    if entries.is_empty() {
        view.panels.remove(role);
    } else {
        view.panels.insert(role.to_owned(), entries);
    }
}

/// Saves the draft into the focused field. The redesign panel first records the seat's values, so
/// the edit can be marked and undone.
fn commit(view: &mut View) -> Result<(), String> {
    let mut added = None;
    if crate::ui::strip::is_redesign() {
        if let Some(row) = view.rows.get(view.selected) {
            let key = (row.role.clone(), row.subrole.clone());
            if !view.bases.contains_key(&key) {
                let base = seat_values(view, row);
                view.bases.insert(key.clone(), base);
                added = Some(key);
            }
        }
    }
    let result = apply(view);
    if result.is_err() {
        if let Some(key) = added {
            view.bases.remove(&key);
        }
    }
    result
}

fn apply(view: &mut View) -> Result<(), String> {
    let redesign = crate::ui::strip::is_redesign();
    let row = view.rows.get(view.selected).ok_or_else(|| "no role selected".to_owned())?;
    let role = row.role.clone();
    let subrole = row.subrole.clone();
    let input = view.draft.trim().to_owned();
    
    // Host save mode for Model field: queue the save and update the row
    if view.host_save && view.field == Field::Model {
        if !role_layers::model_known(&view.known, &input) {
            return Err(format!("unknown model id {input:?}"));
        }
        let row = view.rows.get_mut(view.selected).ok_or_else(|| "no role selected".to_owned())?;
        row.spec.model = Some(input.clone());
        row.error = None;
        view.host_save_queue = Some((role.clone(), Some(input.clone())));
        if redesign {
            view.saved.models.insert(role, input);
        }
        return Ok(());
    }

    // Host save mode for Thinking: queue the level for `thinkingLevelsByRole.<role>`. A row with no model refuses.
    if view.host_save && view.field == Field::Thinking {
        let value = thinking_value(view, &role, &input)?;
        view.host_thinking_queue = Some((role.clone(), value.clone().unwrap_or_default()));
        if redesign {
            set_level(view, value.as_deref().and_then(effort));
            set_row(&mut view.saved.levels, &role, value);
        }
        return Ok(());
    }

    // The review panel is a settings row, so the read-only report does not refuse it.
    if view.field == Field::Panel {
        if subrole.is_some() {
            return Err("the review panel belongs to the base seat".to_owned());
        }
        let entries = list_entries(&input);
        save_value(view, &RoleSave::Panel { role: role.clone(), entries: entries.clone() })?;
        set_panel(view, &role, entries);
        return Ok(());
    }

    // With a saver the chain is the role's `agent.md`, not a role layer, so read-only does not refuse it.
    if view.field == Field::Fallbacks && (redesign || view.saver.is_some()) {
        if subrole.is_some() {
            return Err("the fallback chain belongs to the base seat".to_owned());
        }
        let entries = list_entries(&input);
        save_value(view, &RoleSave::Fallbacks { role: role.clone(), entries: entries.clone() })?;
        let row = view.rows.get_mut(view.selected).ok_or_else(|| "no role selected".to_owned())?;
        row.spec.fallback_chain = (!entries.is_empty()).then(|| entries.clone());
        view.saved.chains.insert(role, entries);
        return Ok(());
    }

    // With no host queue, a base seat's model and level save through the saver.
    if subrole.is_none() && view.saver.is_some() && matches!(view.field, Field::Model | Field::Thinking) {
        if view.field == Field::Model {
            if !role_layers::model_known(&view.known, &input) {
                return Err(format!("unknown model id {input:?}"));
            }
            save_value(view, &RoleSave::Model { role: role.clone(), value: Some(input.clone()) })?;
            let row = view.rows.get_mut(view.selected).ok_or_else(|| "no role selected".to_owned())?;
            row.spec.model = Some(input.clone());
            row.error = None;
            view.saved.models.insert(role, input);
        } else {
            let value = thinking_value(view, &role, &input)?;
            save_value(view, &RoleSave::Thinking { role: role.clone(), value: value.clone() })?;
            set_level(view, value.as_deref().and_then(effort));
            set_row(&mut view.saved.levels, &role, value);
        }
        return Ok(());
    }

    Err("read-only: this view is a report of the chat's role settings".to_owned())
}

fn reorder_fallback(view: &mut View, up: bool) {
    let Some(selected) = highlighted_fallback(view) else { return; };
    let Some(mut items) = view.rows.get(view.selected).and_then(|row| row.spec.fallback_chain.clone()) else { return; };
    let target = if up { selected.checked_sub(1) } else { selected.checked_add(1) };
    let Some(target) = target.filter(|index| *index < items.len()) else { return; };
    items.swap(selected, target);
    view.draft = items.join(",");
    // The highlight follows the entry only once the chain holds the new order.
    match commit(view) {
        Ok(()) => {
            view.fallback_selected = target;
            view.status = "saved".to_owned();
        }
        Err(error) => view.status = error,
    }
}

/// Steps the model through the picker's catalog options or the thinking ladder, clamped unless `wrap`.
fn step(guard: &mut View, up: bool, wrap: bool) {
    let redesign = crate::ui::strip::is_redesign();
    let levels: &[&str] = if redesign { THINKING_LEVELS } else { &["off", "low", "medium", "high", "xhigh", "max"] };
    let draft = if guard.field == Field::Model {
        let options = picker_options(guard);
        let current = split_suffix(&guard.rows[guard.selected].spec.model.clone().unwrap_or_default()).0.to_owned();
        let next = match options.iter().position(|model| *model == current) { Some(index) => (if up { index + 1 } else { index.saturating_sub(1) }).min(options.len().saturating_sub(1)), None => 0 };
        options.get(next).filter(|model| **model != current).cloned()
    } else {
        let row = &guard.rows[guard.selected];
        let current = if redesign { level_in(guard, row) } else { row.spec.reasoning.as_ref().map(|level| effort_name(level.clone()).to_owned()) };
        let index = current.and_then(|current| levels.iter().position(|name| *name == current)).unwrap_or(0);
        let next = if !up { index.saturating_sub(1) } else if wrap { (index + 1) % levels.len() } else { (index + 1).min(levels.len() - 1) };
        (next != index).then(|| levels[next].to_owned())
    };
    if let Some(draft) = draft { guard.draft = draft; match commit(&mut *guard) { Ok(()) => guard.status = "saved".to_owned(), Err(error) => guard.status = error } }
}

/// The keys the model picker lists. Classic narrows by the provider the user chose; the redesign panel
/// does so only while provider focus is on, and also by the typed filter.
fn picker_options(view: &View) -> Vec<String> {
    let redesign = crate::ui::strip::is_redesign();
    let provider = highlighted_provider(view).and_then(|index| view.providers.get(index)).filter(|_| !redesign || view.provider_focus);
    let filter = if redesign { view.picker_filter.to_lowercase() } else { String::new() };
    let hit = |text: &str| text.to_lowercase().contains(&filter);
    view.known
        .iter()
        .filter(|model| provider.is_none_or(|provider| provider.models.contains(model)))
        .filter(|model| filter.is_empty() || hit(model) || view.facts.get(*model).is_some_and(|facts| hit(&facts.name) || hit(&facts.provider)))
        .cloned()
        .collect()
}

fn open_picker(view: &mut View) {
    view.picker = true;
    view.picker_selected = 0;
    view.picker_filter.clear();
}

fn close_picker(view: &mut View) {
    view.picker = false;
    view.picker_filter.clear();
}

fn save_draft(view: &mut View) {
    match commit(view) { Ok(()) => view.status = "saved".to_owned(), Err(error) => view.status = error }
}

/// The focused chain: the seat's review panel, else its fallbacks.
fn chain(view: &View) -> Vec<String> {
    let Some(row) = view.rows.get(view.selected) else { return Vec::new(); };
    if view.field == Field::Panel {
        view.panels.get(&row.role).cloned().unwrap_or_default()
    } else {
        row.spec.fallback_chain.clone().unwrap_or_default()
    }
}

/// A panel entry without its `@level`.
fn entry_model(entry: &str) -> &str {
    match entry.rsplit_once('@') {
        Some((model, level)) if THINKING_LEVELS.contains(&level) => model,
        _ => entry,
    }
}

/// Applies a picked model to the focused field: it replaces the model, or joins the chain.
fn pick(view: &mut View, model: String) {
    match view.field {
        Field::Model => view.draft = model,
        Field::Fallbacks | Field::Panel => {
            let mut entries = chain(view);
            let panel = view.field == Field::Panel;
            if entries.iter().any(|entry| if panel { entry_model(entry) == model } else { *entry == model }) {
                view.status = "already in the chain".to_owned();
                return;
            }
            entries.push(model);
            view.draft = entries.join(",");
        }
        Field::Thinking | Field::ModelDefaults => return,
    }
    save_draft(view);
}

fn redesign_picker_key(view: &mut View, key: KeyCode) -> bool {
    let options = picker_options(view);
    let last = options.len().saturating_sub(1);
    match key {
        KeyCode::Esc | KeyCode::Left => close_picker(view),
        KeyCode::Up => view.picker_selected = view.picker_selected.saturating_sub(1),
        KeyCode::Down => view.picker_selected = (view.picker_selected + 1).min(last),
        // The unfocused docked chat forwards no typed key but `c`, so there it still cycles the columns.
        KeyCode::Char('c') if view.host_save && !crate::focused() => view.picker_view = view.picker_view.next(),
        KeyCode::Char(ch) => { view.picker_filter.push(ch); view.picker_selected = 0; }
        KeyCode::Backspace => { view.picker_filter.pop(); view.picker_selected = 0; }
        KeyCode::Tab => view.picker_view = view.picker_view.next(),
        KeyCode::Enter => {
            if let Some(model) = options.into_iter().nth(view.picker_selected.min(last)) {
                pick(view, model);
            }
            close_picker(view);
        }
        _ => return false,
    }
    true
}

/// Enter on the focused field: pick a model, or step the thinking level.
fn activate(view: &mut View) {
    match view.field {
        Field::Model | Field::Fallbacks | Field::Panel => open_picker(view),
        Field::Thinking => step(view, true, true),
        Field::ModelDefaults => view.status = "model defaults are not editable in the Roles view".to_owned(),
    }
}

fn remove_last(view: &mut View) {
    let mut entries = chain(view);
    if entries.pop().is_none() {
        view.status = "nothing to remove".to_owned();
        return;
    }
    view.draft = entries.join(",");
    save_draft(view);
}

/// Puts the selected seat back to its values from before the first edit, through the save paths
/// the edits took.
fn undo(view: &mut View) {
    let Some(row) = view.rows.get(view.selected) else { return; };
    let key = (row.role.clone(), row.subrole.clone());
    let now = seat_values(view, row);
    let Some(base) = view.bases.get(&key).filter(|base| **base != now).cloned() else {
        view.status = "nothing to undo".to_owned();
        return;
    };
    let field = view.field;
    match restore(view, &base, &now) {
        Ok(()) => {
            view.bases.remove(&key);
            view.status = "undone".to_owned();
        }
        Err(error) => view.status = error,
    }
    view.field = field;
}

fn restore(view: &mut View, base: &SeatBase, now: &SeatBase) -> Result<(), String> {
    let row = view.rows.get(view.selected).ok_or_else(|| "no role selected".to_owned())?;
    let role = row.role.clone();
    let base_seat = row.subrole.is_none();
    if (&now.model, &now.saved_model) != (&base.model, &base.saved_model) {
        if view.host_save {
            view.host_save_queue = Some((role.clone(), base.saved_model.clone()));
        } else if base_seat && view.saver.is_some() {
            save_value(view, &RoleSave::Model { role: role.clone(), value: base.saved_model.clone() })?;
        } else {
            view.field = Field::Model;
            view.draft = base.model.clone().unwrap_or_default();
            apply(view)?;
        }
        if let Some(row) = view.rows.get_mut(view.selected) {
            row.spec.model = base.model.clone();
        }
        if base_seat || view.host_save {
            set_row(&mut view.saved.models, &role, base.saved_model.clone());
        }
    }
    if (&now.level, &now.saved_level) != (&base.level, &base.saved_level) {
        if view.host_save {
            view.host_thinking_queue = Some((role.clone(), base.saved_level.clone().unwrap_or_default()));
        } else if base_seat && view.saver.is_some() {
            save_value(view, &RoleSave::Thinking { role: role.clone(), value: base.saved_level.clone() })?;
        } else {
            view.field = Field::Thinking;
            view.draft = base.level.clone().unwrap_or_default();
            apply(view)?;
        }
        set_level(view, base.level.as_deref().and_then(effort));
        if base_seat || view.host_save {
            set_row(&mut view.saved.levels, &role, base.saved_level.clone());
        }
    }
    if now.panel != base.panel {
        save_value(view, &RoleSave::Panel { role: role.clone(), entries: base.panel.clone() })?;
        set_panel(view, &role, base.panel.clone());
    }
    if now.fallbacks != base.fallbacks {
        view.field = Field::Fallbacks;
        view.draft = base.fallbacks.join(",");
        apply(view)?;
    }
    Ok(())
}

/// The redesign panel's keys with no picker or draft open. `false` leaves the key to the shared arms.
fn redesign_key(view: &mut View, key: KeyCode) -> bool {
    let listed = matches!(view.field, Field::Fallbacks | Field::Panel);
    match key {
        KeyCode::Enter | KeyCode::Char(' ') => activate(view),
        KeyCode::Char('a') => {
            if listed || view.field == Field::Model {
                activate(view);
            }
        }
        KeyCode::Char('+') | KeyCode::Char('=') if listed => activate(view),
        KeyCode::Char('-') if listed => remove_last(view),
        KeyCode::Char('x') | KeyCode::Backspace | KeyCode::Delete => {
            if listed {
                remove_last(view);
            }
        }
        KeyCode::Char('u') => undo(view),
        KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End if view.provider_focus => return false,
        KeyCode::Up | KeyCode::Char('k') | KeyCode::Down | KeyCode::Char('j') | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
            let last = view.rows.len().saturating_sub(1);
            let page = crate::ui::redesign::roles::painted_height().saturating_sub(1).max(1);
            view.selected = match key {
                KeyCode::Up | KeyCode::Char('k') => view.selected.saturating_sub(1),
                KeyCode::PageUp => view.selected.saturating_sub(page),
                KeyCode::PageDown => view.selected.saturating_add(page).min(last),
                KeyCode::Home => 0,
                KeyCode::End => last,
                _ => (view.selected + 1).min(last),
            };
        }
        _ => return false,
    }
    true
}

pub fn handle_key(key: KeyCode) -> bool {
    let mut guard = view().lock().unwrap_or_else(|poison| poison.into_inner());
    if guard.rows.is_empty() { return false; }
    // A key that would open or change the cursor's row only brings it back when the wheel took it off screen.
    // With a picker or draft open, the letters are typed text or pick nothing.
    let acts = match key {
        KeyCode::Enter => true,
        KeyCode::Delete | KeyCode::Char('+' | '=' | '-' | 't' | 'f' | 'K' | 'J' | 'm') => !guard.editing && !guard.picker,
        _ => false,
    };
    if acts && super::reveal_hidden_cursor() {
        return true;
    }
    let redesign = crate::ui::strip::is_redesign();
    if guard.picker {
        if redesign {
            return redesign_picker_key(&mut guard, key);
        }
        let options = picker_options(&guard);
        match key {
            KeyCode::Esc | KeyCode::Left => guard.picker = false,
            KeyCode::Up => guard.picker_selected = guard.picker_selected.saturating_sub(1),
            KeyCode::Down => guard.picker_selected = (guard.picker_selected + 1).min(options.len().saturating_sub(1)),
            KeyCode::Char('c') => guard.picker_view = guard.picker_view.next(),
            KeyCode::Enter => {
                if let Some(model) = options.get(guard.picker_selected) {
                    guard.field = Field::Model; guard.draft = model.clone();
                    match commit(&mut guard) { Ok(()) => guard.status = "saved".to_owned(), Err(error) => guard.status = error }
                }
                guard.picker = false;
            }
            _ => return false,
        }
        return true;
    }
    if guard.editing {
        match key {
            KeyCode::Enter => match commit(&mut guard) { Ok(()) => { guard.editing = false; guard.status = "saved".to_owned(); }, Err(error) => guard.status = error },
            KeyCode::Esc => { guard.editing = false; guard.status = "cancelled".to_owned(); }
            KeyCode::Backspace => { guard.draft.pop(); }
            KeyCode::Up | KeyCode::Down if guard.field == Field::Model => {
                let options = picker_options(&guard);
                guard.picker_selected = match key {
                    KeyCode::Up => guard.picker_selected.saturating_sub(1),
                    _ => (guard.picker_selected + 1).min(options.len().saturating_sub(1)),
                };
                if let Some(model) = options.get(guard.picker_selected) { guard.draft = (*model).clone(); }
            }
            KeyCode::Char(ch) => guard.draft.push(ch),
            _ => return false,
        }
        return true;
    }
    if redesign && redesign_key(&mut guard, key) {
        return true;
    }
    match key {
        KeyCode::Left | KeyCode::Right => {
            let fields: &[Field] = if redesign {
                &[Field::Model, Field::Thinking, Field::Fallbacks, Field::Panel, Field::ModelDefaults]
            } else {
                &[Field::Model, Field::Fallbacks, Field::Thinking, Field::ModelDefaults]
            };
            let next = match fields.iter().position(|field| *field == guard.field) { Some(index) if key == KeyCode::Right => (index + 1).min(fields.len() - 1), Some(index) => index.saturating_sub(1), None => 0 };
            guard.field = fields[next];
        }
        KeyCode::Tab => guard.provider_focus = !guard.provider_focus,
        // Up from the first provider drops the choice, so classic lists every model again.
        KeyCode::Up if guard.provider_focus => guard.provider_selected = highlighted_provider(&guard).and_then(|index| index.checked_sub(1)),
        KeyCode::Down if guard.provider_focus => guard.provider_selected = Some(highlighted_provider(&guard).map_or(0, |index| index + 1).min(guard.providers.len().saturating_sub(1))),
        KeyCode::Char('K') if guard.field == Field::Fallbacks => {
            reorder_fallback(&mut guard, true);
        }
        KeyCode::Char('J') if guard.field == Field::Fallbacks => {
            reorder_fallback(&mut guard, false);
        }
        KeyCode::Up | KeyCode::Char('k') if guard.field == Field::Fallbacks => {
            if let Some(index) = highlighted_fallback(&guard) {
                guard.fallback_selected = index.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') if guard.field == Field::Fallbacks => {
            if let Some(index) = highlighted_fallback(&guard) {
                let count = guard.rows[guard.selected].spec.fallback_chain.as_ref().map_or(0, Vec::len);
                guard.fallback_selected = (index + 1).min(count.saturating_sub(1));
            }
        }
        KeyCode::Up | KeyCode::Char('k') => guard.selected = guard.selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => guard.selected = (guard.selected + 1).min(guard.rows.len() - 1),
        KeyCode::Char('+') | KeyCode::Char('=') if matches!(guard.field, Field::Model | Field::Thinking) => step(&mut guard, true, false),
        KeyCode::Char('-') if matches!(guard.field, Field::Model | Field::Thinking) => step(&mut guard, false, false),
        KeyCode::Enter => {
            let row = &guard.rows[guard.selected];
            guard.draft = match guard.field {
                Field::Model => row.spec.model.clone().unwrap_or_default(),
                Field::Fallbacks => row.spec.fallback_chain.as_ref().map(|items| items.join(",")).unwrap_or_default(),
                Field::Thinking => row.spec.reasoning.as_ref().map(|level| effort_name(level.clone())).unwrap_or("").to_owned(),
                Field::Panel => guard.panels.get(&row.role).map(|items| items.join(",")).unwrap_or_default(),
                Field::ModelDefaults => row.spec.model_defaults.as_ref().and_then(|defaults| defaults.model.clone()).unwrap_or_default(),
            };
            // When host_save is on and field is Model, open picker instead of free-text editing
            if guard.host_save && guard.field == Field::Model {
                open_picker(&mut guard);
            } else {
                guard.status.clear();
                guard.editing = true;
            }
        }
        KeyCode::Char('m') if guard.field == Field::Model => open_picker(&mut guard),
        KeyCode::Char('f') => {
            let selected_model = guard.rows[guard.selected].spec.model.clone();
            if let Some(model) = guard.known.iter().find(|model| Some(*model) != selected_model.as_ref()).cloned() {
                let mut fallbacks = guard.rows[guard.selected].spec.fallback_chain.clone().unwrap_or_default();
                // The highlight moves to the added entry only once the chain holds it.
                let added = (!fallbacks.contains(&model)).then(|| { fallbacks.push(model); fallbacks.len() - 1 });
                guard.draft = fallbacks.join(","); guard.field = Field::Fallbacks;
                match commit(&mut guard) {
                    Ok(()) => {
                        if let Some(index) = added { guard.fallback_selected = index; }
                        guard.status = "saved".to_owned();
                    }
                    Err(error) => guard.status = error,
                }
            }
        }
        KeyCode::Char('t') if guard.field == Field::Thinking => step(&mut guard, true, true),
        KeyCode::Delete if guard.field == Field::Fallbacks => {
            let mut items = guard.rows[guard.selected].spec.fallback_chain.clone().unwrap_or_default();
            if let Some(index) = highlighted_fallback(&guard) { items.remove(index); }
            guard.draft = items.join(","); match commit(&mut guard) { Ok(()) => guard.status = "saved".to_owned(), Err(error) => guard.status = error }
        }
        KeyCode::Esc => return false,
        _ => return false,
    }
    true
}
pub fn effort_name(level: Effort) -> &'static str {
    match level { Effort::Low => "low", Effort::Medium => "medium", Effort::High => "high", Effort::Xhigh => "xhigh", Effort::Max => "max" }
}

