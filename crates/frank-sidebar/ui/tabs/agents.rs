use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use crossterm::event::KeyCode;
use ratatui::buffer::CellWidth;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use super::agent_colors::{GUIDE_GREY, playbook_color, seat_color};
use super::agent_roots::{REVIVE_HINT, WORKERS_SECTION};
use super::meter_row;
use super::units_sections::{self, Board};
use super::units_source;
use super::units_stage::{self, Section};
use crate::ui::config;
use crate::ui::device_view::{BoxData, DevicesView};
use crate::ui::kit;
use crate::ui::running::{self, Part, Tone};
use crate::ui::safe_paint::cell_at_mut;
use crate::ui::theme::{PROGRESS_KEY_EMPTY, PROGRESS_KEY_FILLED};

#[path = "agents_bar.rs"]
mod agents_bar;
use agents_bar::{bar_and_percent, frank_stops};
#[path = "agents_machine.rs"]
mod agents_machine;
#[path = "agents_tree.rs"]
mod agents_tree;
#[path = "agents_scope.rs"]
mod agents_scope;
use agents_tree::{drawn_rows, flatten, is_open_batch};
use agents_machine::{cut_labels, local_device, machine_tag, model_end, MACHINE_MIN};
pub(crate) use agents_machine::machines_text;
use agents_scope::{chat_project_key, group_by_project, groups_by_project, is_group_header, project_colour_keys, scope_dir, scope_nodes};
pub(super) use agents_scope::rows_on_screen;
use super::agents_nav::{active_view, fold_settled_rows, lift_active_rows, waiting_view};
pub use super::agents_nav::toggle_agents_active_only;

/// The flattened tree rows, exposed so the sibling `agents_nav` module can walk them.
pub(super) type Flat = agents_tree::Flat;

#[derive(Clone, PartialEq)]
pub(crate) struct Node {
    pub(super) id: String,
    pub(super) kind: Kind,
    pub(super) name: String,
    pub(super) seat: String,
    pub(super) state: &'static str,
    pub(super) tokens: String,
    pub(super) model: String,
    /// The mark of the step a running lane is on, drawn before its model; `None` for a lane that does not step.
    pub(super) step: Option<String>,
    pub(super) action: String,
    pub(super) error: String,
    pub(super) age: String,
    pub(super) kids: Vec<Node>,
    /// The lane's playbook name, shown in the tag when `panel.agentsPlaybookTag` is on.
    pub(super) playbook: Option<String>,
    /// The lane's last tool call, `name arg`, drawn on a `↳` line under the lane when the live line is on.
    pub(super) last_tool: Option<String>,
    /// The assistant text of the message the lane is streaming now, drawn as wrapped lines under the row.
    pub(super) streaming: Option<String>,
    /// The machine the lane runs on, `local` for this machine, drawn as the row's machine tag (`machine_tag`).
    pub(super) machine: Option<String>,
    /// The project the lane works in, the key `group_by_project` buckets the rows under.
    pub(super) project: Option<String>,
    /// The cwd the lane's session started in; `scope_nodes` keeps the lanes under the start dir.
    pub(super) session_cwd: Option<String>,
    /// Set on a standing chat's row (`frank roots add`) and on the host root when it is the chat on screen. Grouping
    /// never moves or re-heads such a row, and the Active and Waiting views keep it whatever its state.
    pub(super) chat: Option<ChatMeta>,
}

/// The chat a standing chat row stands for. `project` is its full project path, the key its name is coloured by.
#[derive(Clone, PartialEq)]
pub(super) struct ChatMeta {
    pub(super) project: String,
    pub(super) current: bool,
    /// The real session id this row opens; empty when the host root is no standing chat and names no session.
    pub(super) session: String,
    /// The running agents counted under this row, written by `visible` from the tree before the view filter.
    pub(super) running: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Lane,
    Batch,
    Worker,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProgressStyle {
    Off,
    Bars,
    Rail,
}

/// A Frank unit's stage on the fixed path, in path order. The stage is the feed's reading of the lane; its
/// percent is its place on the path, from 0 at Working to 100 at Landed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrankStage {
    Working,
    Queued,
    Building,
    GateCheck,
    GateTest,
    Review,
    Landed,
}

impl FrankStage {
    /// The stages on the path.
    const COUNT: usize = 7;

    /// The stage's index on the path over the last index, rounded up: 0 for Working, 100 for Landed.
    pub fn pct(self) -> u32 {
        let idx = self as usize;
        (idx * 100).div_ceil(Self::COUNT - 1) as u32
    }
}

/// Maps the rail's keys (`PROGRESS_KEY_*`) to the look's rail colours. `recolour` calls it after
/// `remap_buffer`, so a rail colour equal to a built-in index draws as the look gives it. It reads the
/// look `set_progress` took, which the chat and `frank --tab` / `frank panel` both set.
pub(crate) fn remap_rail(buf: &mut ratatui::buffer::Buffer) {
    let (filled, empty) = read_progress(|state| (state.look.colour, state.look.empty_colour));
    for cell in buf.content.iter_mut() {
        if cell.fg == PROGRESS_KEY_FILLED {
            cell.fg = Color::Indexed(filled);
        } else if cell.fg == PROGRESS_KEY_EMPTY {
            cell.fg = Color::Indexed(empty);
        }
    }
}

/// How the progress cells look, from the resolved theme's progress keys. `set_progress` takes it each
/// frame.
#[derive(Clone, Default, PartialEq)]
pub struct ProgressLook {
    /// Filled cells of a rail.
    pub colour: u8,
    /// Unfilled cells of a rail.
    pub empty_colour: u8,
    /// Glyphs of a rail; a bar draws its own `■` cells.
    pub filled_glyph: String,
    pub empty_glyph: String,
    /// Cells in a bar.
    pub bar_width: usize,
    /// Cells in a rail.
    pub rail_cells: usize,
    /// The HUD strip line. `{pct}` is the mean percent over every agent row, `{slowest}` the percent
    /// of the slowest running Frank unit.
    pub hud_strip_format: String,
}

/// The numbers the HUD strip line is built from, computed by the feed each paint.
pub struct FrankStrip {
    /// Mean percent over every agent row.
    pub mean: u32,
    /// Percent of the running Frank unit with the lowest percent, when one runs.
    pub slowest: Option<u32>,
}

pub(crate) struct State {
    pub(super) selected: usize,
    /// Lane id of the selected row. A live refresh reorders the flattened
    /// tree (lanes finish, new ones register), so the selection is carried by
    /// node identity — `flat[selected].0.id` — and re-found by id on every
    /// frame instead of trusting the row index.
    pub(super) selected_id: String,
    pub(super) offset: usize,
    expanded: BTreeSet<String>,
    /// This tab's own choice of view. `None` follows the host's setting.
    pub(super) view: Option<AgentsView>,
    /// The Agents cancel ask the chat sets on the first `x`: the lane it names and the row's text.
    /// Drawn only while the highlighted row is that lane.
    cancel_ask: Option<(String, String)>,
    /// Geometry the last render painted: screen row of the first list row, how many rows were
    /// painted, and the entries painted from the top (flat index, lane id, lines taken with
    /// the cancel ask and error line under it). `click_row` maps a mouse row through these, not
    /// through a fresh feed.
    hit_top: u16,
    /// The tree's left column at the last paint.
    hit_left: u16,
    hit_room: usize,
    pub(super) hit_rows: Vec<(usize, String, usize)>,
    /// Rows the list may paint at the last paint: the pane less its header. A settled section taller than this
    /// starts folded. `usize::MAX` before the first paint, so nothing folds.
    screenful: usize,
    /// `z`: fold every settled section, not only one taller than the pane. Off by default.
    fold_settled: bool,
    /// `a`: lift the active rows of every Frank unit, batch and section to the top, order otherwise kept. Off by default.
    lift_active: bool,
    /// The one prepared-rows slot: a redraw with an equal key replays it instead of cloning, regrouping and formatting every row.
    prepared: Option<PreparedRows>,
}
thread_local! {
    // The panel-parity lane owns this file; remove this allow with the initializer made const.
    #[allow(clippy::missing_const_for_thread_local)]
    pub(super) static STATE: RefCell<State> = RefCell::new(State { selected: 0, selected_id: String::new(), offset: 0, expanded: BTreeSet::new(), view: None, cancel_ask: None, hit_top: 0, hit_left: 0, hit_room: 0, hit_rows: Vec::new(), screenful: usize::MAX, fold_settled: false, lift_active: false, prepared: None }); }

/// Which agents the tab lists. `alt+s` flips All <-> Active, and with `panel.waitingView` on cycles All -> Active -> Waiting -> All. `a` lifts instead (`State::lift_active`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum AgentsView {
    All,
    Active,
    Waiting,
}

struct ProgressState {
    style: ProgressStyle,
    hud_strip: bool,
    look: ProgressLook,
    frank_progress: HashMap<String, FrankStage>,
    strip: Option<FrankStrip>,
}
/// The Frank unit progress state. The feed fills it on its own thread while the tab paints on the main
/// thread, so it is one process-wide lock, not a per-thread cell.
static PROGRESS: LazyLock<Mutex<ProgressState>> = LazyLock::new(|| {
    Mutex::new(ProgressState { style: ProgressStyle::Off, hud_strip: false, look: ProgressLook::default(), frank_progress: HashMap::new(), strip: None })
});

/// The host root's model and the key-hint text. The chat sets each before a
/// paint; `None` draws nothing. The key-hint text is stored only: the column's shared footer is the tab's key line.
static HOST_MODEL: Mutex<Option<String>> = Mutex::new(None);
static KEY_HINT: Mutex<Option<String>> = Mutex::new(None);

fn put_text(cell: &Mutex<Option<String>>, text: Option<String>) {
    *cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = text;
}

fn get_text(cell: &Mutex<Option<String>>) -> Option<String> {
    cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// The model the host root row shows at its right edge.
pub fn set_host_model(model: Option<String>) {
    put_text(&HOST_MODEL, model);
}

/// The Agents key-hint text the chat's startup and `frank panel`'s tab mode set. The tab's key line is
/// the column's shared footer, so the text is kept for those callers and not drawn.
pub fn set_key_hint(text: Option<String>) {
    put_text(&KEY_HINT, text);
}

fn read_progress<R>(read: impl FnOnce(&ProgressState) -> R) -> R {
    read(&PROGRESS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

fn write_progress<R>(write: impl FnOnce(&mut ProgressState) -> R) -> R {
    write(&mut PROGRESS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

use super::{agent_subscribe, agent_tree_view};

pub fn set_progress(style: ProgressStyle, hud_strip: bool, look: ProgressLook) {
    write_progress(|state| {
        state.style = style;
        state.hud_strip = hud_strip;
        state.look = look;
    });
}

pub fn set_frank_progress(map: HashMap<String, FrankStage>, strip: Option<FrankStrip>) {
    write_progress(|state| {
        state.frank_progress = map;
        state.strip = strip;
    });
}

/// Sets the cancel ask the Agents cancel key shows under the selected row: the lane it names and the
/// row's text. `None` removes it.
pub fn set_cancel_ask(ask: Option<(String, String)>) {
    STATE.with(|cell| cell.borrow_mut().cancel_ask = ask);
}

/// Whether anything shows Frank unit progress: the Agents bars or rail, or the HUD strip. When nothing does,
/// the feed skips reading the session journals.
pub fn progress_wanted() -> bool {
    read_progress(|state| {
        state.style != ProgressStyle::Off || state.hud_strip
    })
}

/// The HUD strip line, when the theme's `panelHudProgress` is `strip` and a Frank unit is known, built from
/// the look's `hud_strip_format`. `{slowest}` is empty when no Frank unit runs.
pub fn progress_strip_text() -> Option<String> {
    read_progress(|state| {
        if !state.hud_strip {
            return None;
        }
        let strip = state.strip.as_ref()?;
        let slowest = strip.slowest.map(|pct| pct.to_string()).unwrap_or_default();
        Some(
            state
                .look
                .hud_strip_format
                .replace("{pct}", &strip.mean.to_string())
                .replace("{slowest}", &slowest),
        )
    })
}

/// A row's measure is its Frank unit stage's percent. A row with no stage (`None`) has no measure, so it draws
/// no bar and no percent.
pub fn frank_pct(stage: Option<FrankStage>) -> Option<u32> {
    stage.map(FrankStage::pct)
}

fn get_frank_progress(id: &str) -> Option<FrankStage> {
    read_progress(|state| {
        state.frank_progress.get(id).copied()
    })
}

/// A batch's percent: the mean of its direct children that have a measure. A batch has no todo list of
/// its own, and none when no child has one.
fn batch_pct(node: &Node) -> Option<u32> {
    let measured: Vec<u32> = node
        .kids
        .iter()
        .filter_map(|kid| frank_pct(get_frank_progress(&kid.id)))
        .collect();
    // Every child must have a measure: one finished child would otherwise read as the batch's 100%.
    if measured.is_empty() || measured.len() != node.kids.len() {
        return None;
    }
    Some(measured.iter().sum::<u32>() / measured.len() as u32)
}

// Test-only snapshot override: a test sets the rows the tab shows, then sets
// different rows to drive a refresh the way a live poll would.
// (an earlier issue: a `///` on this macro item is an unused_doc_comments error.)

pub(crate) fn tab_nodes() -> Option<Vec<Node>> {
    let roots = agent_subscribe::cached_nodes()?;
    Some(match scope_dir() {
        Some(dir) => scope_nodes(roots, &dir),
        None => roots,
    })
}

/// Whether `z` folds every settled section (`State::fold_settled`).
pub(crate) fn fold_settled_on() -> bool {
    STATE.with(|cell| cell.borrow().fold_settled)
}

/// Whether `a` lifts the active rows to the top (`State::lift_active`).
pub(crate) fn lift_active_on() -> bool {
    STATE.with(|cell| cell.borrow().lift_active)
}

/// The tab's view. Takes the borrowed state: every caller already holds `STATE`.
pub(super) fn current_view(st: &State) -> AgentsView {
    st.view.unwrap_or_else(|| {
        if config::agents_active_only() {
            AgentsView::Active
        } else {
            AgentsView::All
        }
    })
}

fn visible(st: &State, all: Vec<Node>) -> Vec<Node> {
    // Counted from the unscoped tree before the scope or the view narrows it, so a standing chat row shows its own
    // running agents (and All, Active and Waiting agree) even when `panel.agentsScope` hides its rows.
    let mut running = HashMap::new();
    let whole = agent_subscribe::cached_nodes();
    collect_chat_running(whole.as_deref().unwrap_or(&all), &mut running);
    let rows = match current_view(st) {
        AgentsView::All => all,
        AgentsView::Active => active_view(all),
        AgentsView::Waiting => waiting_view(all),
    };
    let rows = if st.fold_settled { fold_settled_rows(rows) } else { rows };
    let mut rows = if st.lift_active { lift_active_rows(rows) } else { rows };
    set_chat_running(&mut rows, &running);
    let by_playbook = config::agents_group_by_playbook();
    // A scoped tab whose lanes span more than one project, or whose chat has an agent in another project, groups them by project first.
    let by_project = groups_by_project(&rows);
    if !by_project && !by_playbook {
        return rows;
    }
    rows.into_iter()
        .map(|mut root| {
            root.kids = if by_project {
                group_by_project(&root.id, root.kids, by_playbook, chat_project_key(root.chat.as_ref()))
            } else {
                group_by_playbook(&root.id, root.kids)
            };
            root
        })
        .collect()
}

/// Groups sibling rows of `parent` under one header per bare playbook, sorted, `no playbook` last;
/// a section keeps its place, its own rows grouped the same way.
fn group_by_playbook(parent: &str, nodes: Vec<Node>) -> Vec<Node> {
    let mut out = Vec::with_capacity(nodes.len());
    let mut groups: BTreeMap<(bool, String), Vec<Node>> = BTreeMap::new();
    let mut chats = Vec::new();
    let mut first_row = None;
    for mut node in nodes {
        if node.id.contains("/section/") {
            node.kids = group_by_playbook(&node.id, node.kids);
            out.push(node);
        } else if node.chat.is_some() {
            first_row.get_or_insert(out.len());
            chats.push(node);
        } else {
            first_row.get_or_insert(out.len());
            let name = bare_playbook(node.playbook.as_deref()).unwrap_or("no playbook").to_owned();
            groups.entry((name == "no playbook", name)).or_default().push(node);
        }
    }
    // The groups take the place of the first row; the sections after it keep their order behind them.
    let tail = out.split_off(first_row.unwrap_or(out.len()));
    for ((_, name), rows) in groups {
        out.push(playbook_header(parent, &name, rows.len()));
        out.extend(rows);
    }
    // A standing chat row has no playbook heading: it sits after the groups, ahead of the sections.
    out.extend(chats);
    out.extend(tail);
    out
}

/// A playbook's bare name: its path and `.md` cut. `none`, `-` and an empty name read as no playbook.
fn bare_playbook(raw: Option<&str>) -> Option<&str> {
    let file = raw?.trim().rsplit('/').next().unwrap_or_default();
    let name = file.strip_suffix(".md").unwrap_or(file);
    (!matches!(name, "" | "-" | "none")).then_some(name)
}

/// The header row over one playbook group: `name ●N`, under the parent's id with `/playbook/`.
fn playbook_header(parent: &str, name: &str, count: usize) -> Node {
    Node {
        id: format!("{parent}/playbook/{name}"),
        kind: Kind::Worker,
        name: format!("{name} ●{count}"),
        seat: String::new(),
        state: "idle",
        tokens: String::new(),
        model: String::new(),
        step: None,
        action: String::new(),
        error: String::new(),
        age: String::new(),
        kids: Vec::new(),
        playbook: None,
        last_tool: None,
        streaming: None,
        machine: None,
        project: None,
        session_cwd: None,
        chat: None,
    }
}

/// A playbook header row's id: a `/playbook/` whose last segment leads a bare name, under any row (a root, a section or
/// a standing chat's session). A section id (`…/section/<name>`) never has a bare name after it, so a root named `playbook` is not a header.
fn is_playbook_header(id: &str) -> bool {
    id.rsplit_once("/playbook/").is_some_and(|(_, name)| !name.contains('/'))
}

/// The row at `idx`, or when that is a playbook header the nearest row above it (`up`) or below it. A header is
/// never selected.
pub(super) fn settle_on_row(flat: &Flat, idx: usize, up: bool) -> usize {
    let row = |i: &usize| !is_group_header(&flat[*i].0.id);
    let above = (0..=idx).rev().find(row);
    let below = (idx..flat.len()).find(row);
    if up { above.or(below) } else { below.or(above) }.unwrap_or(idx)
}

pub(super) fn visible_roots(st: &State) -> Option<Vec<Node>> {
    tab_nodes().map(|all| visible(st, all))
}

/// The project colour keys of the whole scoped Agents tree (`project_colour_keys`), which the Agents titles and the Sessions
/// surfaces resolve colours against. Read from the tree, not the view, so every process over one tree agrees.
pub(crate) fn tab_project_colour_keys() -> BTreeSet<String> {
    project_colour_keys(&tab_nodes().unwrap_or_default())
}

/// Flattens `roots` into `out` in paint order, as the tree paints them.
pub(super) fn flatten_roots(roots: &[Node], st: &State, out: &mut Flat) {
    let keys = tab_project_colour_keys();
    let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    flatten(roots, st, out, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
}

/// A successful daemon answer with zero rows (or an all-done tree that folds
/// to nothing) must still draw: a silent blank pane reads identically to a
/// dead tab. Full-width line, same slot the loading state uses.
/// The Waiting view lists waiting lanes only, so an empty one is not an empty roster.
fn empty_state(view: AgentsView, scope: Option<&Path>) -> Paragraph<'static> {
    let roster = match view {
        AgentsView::Waiting => "No lanes waiting",
        _ => "No agents running",
    };
    match scope {
        Some(dir) => Paragraph::new(format!("{roster} under {}.", dir.display())),
        None => Paragraph::new(format!("{roster}.")),
    }
}

/// True when `seat` runs the Frank unit role.
pub fn is_unit_seat(seat: &str) -> bool {
    seat_role(seat) == "frank"
}

/// Whether a seat is a reviewer (`reviewer`, `frank-reviewer`, `frank-reviewer-fast`).
pub fn is_reviewer_seat(seat: &str) -> bool {
    matches!(seat_role(seat), "reviewer" | "reviewer-fast")
}

/// The local machine's readings for the meter strip, or the empty box when no local device has reported.
fn local_meters() -> BoxData {
    let Some(local) = local_device() else {
        return BoxData::default();
    };
    DevicesView::from_snapshots(std::slice::from_ref(&local))
        .boxes
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// The Agents body: the tree, then when `panel.agentsMeter` is on the meter row at the very bottom.
pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let meter_on = config::agents_meter() && area.height >= 2;
    draw_tree(frame, Rect { height: area.height.saturating_sub(u16::from(meter_on)), ..area });
    if meter_on {
        let strip = Rect { y: area.y + area.height - 1, height: 1, ..area };
        frame.render_widget(Paragraph::new(meter_row::strip(&local_meters(), area.width as usize)), strip);
    }
}

/// The counts both designs draw over the tree, on as many rows as `width` cells need. The lanes running are the daemon's
/// tally of every project, read now (`running::running`); `counts` is the scoped tree's, None before it loads. With a
/// project scope that leaves running lanes out it says `showing 43 of 71 · frank`; else only the `classic` header names
/// the scope. `outcomes` adds the settled and failed counts.
pub(crate) fn header_lines(counts: Option<&AgentCounts>, classic: bool, outcomes: bool, width: usize) -> Vec<Vec<Part>> {
    let project = scope_dir().map(|dir| dir.file_name().map_or_else(|| dir.display().to_string(), |name| name.to_string_lossy().into_owned()));
    let total = running::running().map(|view| view.count.total());
    let scope = match (project, counts.map(|counts| counts.shown).zip(total)) {
        (Some(project), Some((shown, total))) if shown < total => Some(format!("showing {shown} of {total} · {project}")),
        (project, _) => classic.then(|| project.unwrap_or_else(|| "all projects".to_owned())),
    };
    let mut settled = Vec::new();
    if let Some(counts) = counts.filter(|_| outcomes) {
        if counts.complete > 0 {
            settled.push((Tone::Done, format!("+{} settled", counts.complete)));
        }
        if counts.failed > 0 {
            if !settled.is_empty() {
                settled.push((Tone::Dim, "  ".to_owned()));
            }
            settled.push((Tone::Failed, format!("✕ {} failed", counts.failed)));
        }
        if counts.cancelled > 0 {
            if !settled.is_empty() {
                settled.push((Tone::Dim, "  ".to_owned()));
            }
            settled.push((Tone::Dim, format!("⊘ {} cancelled", counts.cancelled)));
        }
    }
    running::agents_lines(scope, settled, width)
}

/// The classic header over `draw_tree`'s rows. The settled and failed counts are the All view's only.
fn classic_lines(st: &State, counts: &AgentCounts, width: usize) -> Vec<Vec<Part>> {
    header_lines(Some(counts), true, matches!(current_view(st), AgentsView::All), width)
}

/// The rows the classic header takes in `width` cells, for a caller that shares its height with `draw_tree`. 1 before the
/// feed loads.
pub(crate) fn classic_header_rows(width: usize) -> usize {
    STATE.with(|cell| {
        let st = cell.borrow();
        tree_counts(&st, agent_subscribe::snapshot_generation(), &scope_dir())
            .map_or(1, |(counts, _)| classic_lines(&st, &counts, width).len())
    })
}

/// The scoped tree's counts: the prepared rows' while they still match, else counted from the tree, which comes back too so
/// the paint need not read it again. `None` before the feed loads.
fn tree_counts(st: &State, generation: u64, scope: &Option<PathBuf>) -> Option<(AgentCounts, Option<Vec<Node>>)> {
    match &st.prepared {
        Some(prepared) if prepared.key.counts_match(generation, scope) => Some((prepared.counts.clone(), None)),
        _ => tab_nodes().map(|all| (agent_counts(&all), Some(all))),
    }
}

/// The classic header's colour for each part: the run colour on the leading `● ` only, the counts in plain 255.
fn header_style(tone: Tone) -> Style {
    match tone {
        Tone::Dot => Style::default().fg(state_color("run")),
        Tone::Count => Style::default().fg(Color::Indexed(255)),
        Tone::Waiting | Tone::Dim => Style::default().fg(state_color("idle")).add_modifier(Modifier::DIM),
        Tone::Done => Style::default().fg(state_color("done")),
        Tone::Failed => Style::default().fg(state_color("fail")),
    }
}

pub(crate) fn draw_tree(frame: &mut Frame<'_>, area: Rect) {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        // An early return below paints no list, so no row may stay clickable from the last paint.
        st.hit_room = 0;
        let generation = agent_subscribe::snapshot_generation();
        let scope = scope_dir();
        let Some((counts, all_opt)) = tree_counts(&st, generation, &scope) else {
            frame.render_widget(Paragraph::new("Loading live agents…"), area);
            return;
        };
        let summary: Vec<Line<'static>> = classic_lines(&st, &counts, area.width as usize)
            .into_iter()
            .map(|line| line.into_iter().map(|(tone, text)| Span::styled(text, header_style(tone))).collect())
            .collect();
        draw_tree_rows(frame, area, &mut st, generation, scope, counts, all_opt, summary, false);
    });
}

/// The tree `draw_tree` paints without its counts: the same cached rows and counts, with no summary above the rule.
/// With `condensed` the rule is dropped too and the rows draw as `draw_tree_rows` describes.
pub(crate) fn draw_tree_below_head(frame: &mut Frame<'_>, area: Rect, condensed: bool) {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        // As in `draw_tree`: no row may stay clickable from the last paint.
        st.hit_room = 0;
        let generation = agent_subscribe::snapshot_generation();
        let scope = scope_dir();
        let Some((counts, all_opt)) = tree_counts(&st, generation, &scope) else {
            frame.render_widget(Paragraph::new("Loading live agents…"), area);
            return;
        };
        draw_tree_rows(frame, area, &mut st, generation, scope, counts, all_opt, Vec::new(), condensed);
    });
}

/// The tree's rows under its header: the cached preparation, the folds and the selection, then the paint of both.
/// `condensed` drops the rule below the summary (`header_rows` is 0), gives every entry one line with the reply and live lines left to the full form, starts the column shed at `BAR_GONE` and draws no hidden-columns notice.
#[allow(clippy::collapsible_if, clippy::needless_borrows_for_generic_args, clippy::redundant_closure)]
pub(crate) fn draw_tree_rows(frame: &mut Frame<'_>, area: Rect, mut st: &mut State, generation: u64, scope: Option<PathBuf>, counts: AgentCounts, mut all_opt: Option<Vec<Node>>, summary: Vec<Line<'static>>, condensed: bool) {
    let width = area.width as usize;
    let header_rows = if condensed { 0 } else { summary.len() + 1 };
    // The list is only as tall as the pane less its header; a settled section taller than that folds by default.
    let available = (area.height as usize).saturating_sub(header_rows);
    st.screenful = available;
    // Two cells stay clear on the right whether or not the list overflows, so the scroll bar's cell never moves the columns.
    let row_width = width.saturating_sub(2);
    let empty_progress = ProgressInputs { style: ProgressStyle::Off, look: ProgressLook::default(), leaf: BTreeMap::new(), batches: BTreeMap::new() };
    let mut key = PreparedKey {
        generation,
        view: (current_view(&st), config::agents_active_only()),
        group_by_playbook: config::agents_group_by_playbook(),
        scope: scope.clone(),
        screenful: available,
        fold_settled: st.fold_settled,
        lift_active: st.lift_active,
        expanded: st.expanded.clone(),
        width,
        playbook_tag: config::agents_playbook_tag(),
        host_model: get_text(&HOST_MODEL),
        local_machine: local_device().map(|device| device.name),
        selected_id: resolved_selected_id(&st),
        progress: progress_inputs_from(st.prepared.as_ref().map(|prepared| &prepared.key.progress).unwrap_or(&empty_progress)),
        live_line: config::agents_live_line(),
        has_reply_renderer: crate::has_reply_renderer(),
        condensed,
        redesign: crate::ui::strip::is_redesign(),
    };
    let hit = st.prepared.as_ref().is_some_and(|prepared| prepared.key == key);
    if hit {
        let found = st.prepared.as_ref().and_then(|prepared| prepared.flat.iter().position(|row| row.id == key.selected_id));
        if let Some(found) = found {
            st.selected = found;
        }
        st.selected_id = key.selected_id.clone();
    } else {
        let all = match all_opt.take() {
            Some(all) => all,
            None => match tab_nodes() {
                Some(all) => all,
                None => {
                    frame.render_widget(Paragraph::new("Loading live agents…"), area);
                    return;
                }
            },
        };
        // The project colours come from the whole scoped tree, before the view and the folds narrow it.
        let keys = project_colour_keys(&all);
        let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let roots = visible(&st, all);
        let mut flat: Flat = Vec::new(); flatten(&roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
        if flat.is_empty() {
            frame.render_widget(empty_state(current_view(&st), scope.as_deref()), area);
            return;
        }
        restore_selection(&flat, &mut st);
        st.selected = st.selected.min(flat.len() - 1);
        key.selected_id = st.selected_id.clone();
        let mut every: Flat = Vec::new(); flatten(&roots, &st, &mut every, 0, true, Vec::new(), true, GUIDE_GREY, None, &listed);
        key.progress = progress_snapshot(&every);
        let selected_row_id = flat[st.selected].0.id.clone();
        let mut rows: Vec<Row> = every
            .iter()
            .map(|(node, depth, last, segments, own)| row_parts(node, *depth, *last, segments, *own, width, expanded(node, &st), selected_row_id.as_str() == node.id.as_str(), key.redesign))
            .collect();
        let columns = frame_of(&mut rows, row_width, key.local_machine.as_deref(), condensed);
        let rows: Vec<Row> = rows
            .into_iter()
            .zip(drawn_rows(&every, &st))
            .filter(|(_, drawn)| *drawn)
            .map(|(row, _)| row)
            .collect();
        let prepared_flat: Vec<PreparedRow> = flat
            .iter()
            .zip(rows)
            .map(|((node, _, _, segments, own), row)| PreparedRow {
                id: node.id.clone(),
                segments: segments.clone(), own: *own,
                reply: has_streaming_reply(node),
                live: live_text(node),
                streaming: node.streaming.clone(),
                error_line: super::agents_detail::error_line(node, width),
                entry: if condensed { 1 } else { entry_lines(node) },
                row,
            })
            .collect();
        st.prepared = Some(PreparedRows { key, flat: prepared_flat, counts, columns });
    }
    let prepared = match st.prepared.take() {
        Some(prepared) => prepared,
        None => {
            frame.render_widget(Paragraph::new("Loading live agents…"), area);
            return;
        }
    };
    let flat = &prepared.flat;
    let mut lines: Vec<Line<'static>> =
        summary.into_iter().map(|line| clip_tree_line(line, width)).collect();
    if !condensed {
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().fg(Color::Indexed(240)),
        )));
    }
    // The cancel ask and the error line hang under the selected row, so that row takes its own lines plus these.
    let selected = st.selected;
    let mut under_selected: Vec<Line<'static>> = Vec::new();
    if let Some((lane, text)) = st.cancel_ask.as_ref() {
        if flat[selected].id == *lane {
            under_selected.push(Line::from(Span::styled(
                crate::ui::kit::clip(text, width),
                Style::default().fg(state_color("fail")).add_modifier(Modifier::BOLD),
            )));
        }
    }
    under_selected.extend(prepared.flat[selected].error_line.clone());
    let under = under_selected.len();
    let total_lines: usize = flat
        .iter()
        .enumerate()
        .map(|(idx, row)| row.entry + if idx == selected { under } else { 0 })
        .sum();
    let notice = if condensed { None } else { hidden_notice(&prepared.columns, width) };
    let notice_rows = usize::from(notice.is_some());
    // Overflow is judged against the lines left once the notice has its own line.
    let has_more = available > 0 && total_lines > available.saturating_sub(notice_rows);
    let room = available.saturating_sub(usize::from(has_more) + notice_rows);
    // An entry's row is always paid for; its reply or live phrase takes only the lines the pane has left, so a lane
    // taller than the room still draws its main row. Scroll cost, paint and hit-test all read this.
    let cost = |idx: usize| flat[idx].entry.min(room.max(1)) + if idx == selected { under } else { 0 };
    let overflow = has_more || room < total_lines;
    if st.selected < st.offset {
        st.offset = st.selected;
    }
    if room > 0 {
        // Scroll the top entry down until the selected one fits in the lines left.
        while st.offset < st.selected
            && (st.offset..=selected).map(|idx| cost(idx)).sum::<usize>() > room
        {
            st.offset += 1;
        }
    }
    let columns = prepared.columns;
    let mut painted_lines = 0;
    let mut shown = 0;
    let mut hit_rows: Vec<(usize, String, usize)> = Vec::new();
    for (idx, row) in flat.iter().enumerate().skip(st.offset) {
        // The row never waits on its under-lines: those are clipped to the room left below it.
        let entry = row.entry.min(room.max(1));
        if painted_lines + entry > room {
            break;
        }
        painted_lines += entry;
        shown += 1;
        let mut taken = entry;
        let drawn = match &row.row {
            Row::Section(line) => line.clone(),
            Row::Lane(part) => draw_row(part, &columns, row_width),
        };
        lines.push(clip_tree_line(drawn, row_width));
        if row.reply && entry > 1 {
            let indent = row.segments.iter().map(|(text, _)| kit::cell_width(text)).sum::<usize>() + REPLY_MARK_WIDTH;
            let text = row.streaming.as_deref().unwrap_or_default();
            let mut reply = crate::render_reply(text, row_width.saturating_sub(indent) as u16);
            let slots = entry - 1;
            reply.drain(..reply.len().saturating_sub(slots));
            let mut reply = reply.into_iter();
            for slot in 0..slots {
                lines.push(match reply.next() {
                    Some(line) => {
                        let mut spans: Vec<Span<'static>> = row.segments.iter().map(|(text, colour)| Span::styled(if slot == 0 { text.clone() } else { " ".repeat(kit::cell_width(text)) }, Style::default().fg(*colour))).collect();
                        spans.push(Span::styled(if slot == 0 { "  ↳ " } else { "    " }.to_owned(), Style::default().fg(row.own)));
                        // The marker keeps the dock's recolour off the transcript's own colours.
                        spans.extend(line.spans.into_iter().map(|mut span| {
                            span.style = span.style.add_modifier(KEEP_COLOURS);
                            span
                        }));
                        clip_tree_line(Line::from(spans), row_width)
                    }
                    None => Line::default(),
                });
            }
        } else if let (2, Some(text)) = (entry, row.live.as_deref()) {
            lines.push(clip_tree_line(live_line(&row.segments, row.own, text, row_width), row_width)); // P2: clip the guide prefix too
        }
        if idx == selected {
            let painted_under = under.min(room.saturating_sub(painted_lines));
            lines.extend(under_selected.drain(..).take(painted_under).map(|line| clip_tree_line(line, row_width)));
            painted_lines += painted_under;
            taken += painted_under;
        }
        hit_rows.push((idx, row.id.clone(), taken));
    }
    let tree_end = (area.height as usize).saturating_sub(usize::from(has_more));
    while lines.len() < tree_end.saturating_sub(notice_rows) {
        lines.push(Line::default());
    }
    lines.extend(notice);
    if room > 0 {
        let mut lines_count = 0;
        let mut last_offset = 0;
        for index in (0..flat.len()).rev() {
            lines_count += cost(index);
            if lines_count > room {
                last_offset = index + 1;
                break;
            }
        }
        st.offset = st.offset.min(last_offset);
    }
    let flat_len = flat.len();
    st.prepared = Some(prepared);
    st.hit_top = area.y + header_rows as u16;
    st.hit_left = area.x;
    // Only the lines the entries painted are clickable: padding below them selects nothing.
    st.hit_room = painted_lines;
    st.hit_rows = hit_rows;
    if has_more {
        let indicator = crate::ui::kit::scroll_indicator(st.offset, shown, flat_len);
        lines.push(Line::from(indicator.map_or_else(
            || String::new(),
            |indicator| crate::ui::kit::clip(&indicator, row_width),
        )));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);

    if overflow && room > 0 {
        let thumb = crate::ui::kit::scrollbar_position(st.offset, shown, flat_len)
            .unwrap_or(0);
        let x = area.x + area.width.saturating_sub(1);
        let top = area.y + header_rows as u16;
        for row in 0..room {
            if let Some(cell) = cell_at_mut(frame.buffer_mut(), x, top + row as u16) {
                cell.set_symbol(if row == thumb { "█" } else { "│" })
                    .set_style(Style::default().fg(Color::Indexed(240)));
            }
        }
    }
}

/// A styled line cut to `width` cells with no `…`, unlike [`kit::clip_line`].
pub(super) fn clip_tree_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut remaining = width;
    'spans: for span in line.spans {
        let mut text = String::new();
        let mut used = 0;
        for grapheme in span.styled_graphemes(Style::default()) {
            // The width ratatui wraps with: a row measured narrower than it paints wraps onto the next row.
            let cells = kit::cell_width(grapheme.symbol);
            // A full row takes no zero-width grapheme either: one after the last cell would start a second line.
            if used == remaining || used + cells > remaining {
                if !text.is_empty() {
                    spans.push(Span::styled(text, span.style));
                }
                break 'spans;
            }
            text.push_str(grapheme.symbol);
            used += cells;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
        remaining -= used;
    }
    Line::from(spans)
}

/// One tree row: indent + state dot + label on the left, the right-hand
/// dots/value block aligned to the column edge. Extracted from the render loop
/// so the Batch row's bare (Σ-less) total is asserted directly by a test.
/// A `<root>/section/<name>` heading, at column 0 with no connector: the caret (`▾` open, `▸` collapsed)
/// in the dim colour, the section name in bold, then ` ●N` in the section's state colour. The name is
/// `Title ●N` (agent_roots.rs), so the title is the part before the count and N is the section's kids.
fn section_line(node: &Node, width: usize, is_open: bool, selected: bool) -> Line<'static> {
    let paint = |style: Style| if selected { style.bg(Color::Indexed(237)) } else { style };
    let title = node.name.split(" ●").next().unwrap_or(&node.name);
    let caret = if is_open { "▾ " } else { "▸ " };
    let spans = vec![
        Span::styled(caret, paint(Style::default().fg(Color::Indexed(240)))),
        Span::styled(title.to_owned(), paint(Style::default().add_modifier(Modifier::BOLD))),
        Span::styled(
            format!(" ●{}", node.kids.iter().filter(|kid| !is_group_header(&kid.id)).count()),
            paint(Style::default().fg(state_color(node_state(node)))),
        ),
    ];
    clip_tree_line(Line::from(spans), width)
}

/// A group header's `name ●N` in its colour, one line: a playbook group's dim, a project title's bold.
fn group_header_line(node: &Node, width: usize, colour: Color) -> Line<'static> {
    let emphasis = if node.project.is_some() { Modifier::BOLD } else { Modifier::DIM };
    clip_tree_line(Line::from(Span::styled(node.name.clone(), Style::default().fg(colour).add_modifier(emphasis))), width)
}

/// A standing chat's row, one line: the fold marker when it has agents, the wait mark when it waits, its name bold in
/// the project's colour `own`, the words for what it is doing, `N agents` for the running rows under it and its age.
/// Narrow, the words are cut first, then the name. A quiet chat (no words, nothing running) is dim but for its name.
fn chat_line(node: &Node, width: usize, is_open: bool, selected: bool, own: Color) -> Line<'static> {
    let running = node.chat.as_ref().map_or(0, |chat| chat.running);
    let quiet = node.action.is_empty() && running == 0;
    let waiting = agent_subscribe::is_waiting(node.state);
    let select = |style: Style| if selected { style.bg(Color::Indexed(237)) } else { style };
    let shade = |style: Style| {
        let style = select(style);
        if quiet { style.add_modifier(Modifier::DIM) } else { style }
    };
    let mark = match (node.kids.is_empty(), is_open) {
        (true, _) => "  ",
        (false, true) => "▾ ",
        (false, false) => "▸ ",
    };
    let wait_mark = if waiting { format!("{} ", glyph(node.state)) } else { String::new() };
    let agents = if running > 0 { format!("  {running} agents") } else { String::new() };
    let age = if node.age.is_empty() { String::new() } else { format!("  {}", node.age) };
    let words = if !node.action.is_empty() {
        node.action.clone()
    } else if running > 0 {
        "waiting on agents".to_owned()
    } else {
        "quiet".to_owned()
    };
    let lead_width = crate::ui::kit::cell_width(mark) + crate::ui::kit::cell_width(&wait_mark);
    let tail_width = crate::ui::kit::cell_width(&agents) + crate::ui::kit::cell_width(&age);
    let name_room = width.saturating_sub(lead_width + tail_width);
    let name = if crate::ui::kit::cell_width(&node.name) > name_room {
        crate::ui::kit::cut(&node.name, name_room)
    } else {
        node.name.clone()
    };
    let words_room = width.saturating_sub(lead_width + crate::ui::kit::cell_width(&name) + tail_width + 2);
    let words = if words_room > 0 { crate::ui::kit::cut(&words, words_room) } else { String::new() };
    let words_colour = if waiting { state_color("wait") } else { Color::Indexed(250) };
    let mut spans = vec![Span::styled(mark, shade(Style::default().fg(Color::Indexed(240))))];
    if waiting {
        spans.push(Span::styled(wait_mark, select(Style::default().fg(state_color("wait")))));
    }
    spans.push(Span::styled(name, select(Style::default().fg(own).add_modifier(Modifier::BOLD))));
    if !words.is_empty() {
        spans.push(Span::styled(format!("  {words}"), shade(Style::default().fg(words_colour))));
    }
    if !agents.is_empty() {
        spans.push(Span::styled(agents, shade(Style::default().fg(Color::Indexed(250)))));
    }
    if !age.is_empty() {
        spans.push(Span::styled(age, shade(Style::default().fg(Color::Indexed(245)))));
    }
    clip_tree_line(Line::from(spans), width)
}

/// Running agent rows under `node`, at any depth. A batch is not a row of its own: its workers count. A section, a
/// header, a standing chat's row and a root are structure, never an agent.
fn running_under(node: &Node) -> usize {
    let own = usize::from(
        node.kind != Kind::Batch
            && node.chat.is_none()
            && !is_structure(&node.id)
            && !is_group_header(&node.id)
            && agent_subscribe::is_running(node_state(node)),
    );
    own + node.kids.iter().map(running_under).sum::<usize>()
}

/// The running agents a standing chat's row counts: those under it. Of its sections only the host root's Workers
/// section holds the chat's own agents; the state sections hold other lanes and are skipped. The host root's own Frank units
/// sit directly under it, so they count as any row does.
fn chat_running(node: &Node) -> usize {
    node.kids
        .iter()
        .filter(|kid| !kid.id.contains("/section/") || kid.id.ends_with(WORKERS_SECTION))
        .map(running_under)
        .sum()
}

/// Writes into each standing chat's row the running count `running` holds for its id, at any depth.
fn set_chat_running(nodes: &mut [Node], running: &HashMap<String, usize>) {
    for node in nodes {
        if let Some(chat) = node.chat.as_mut() {
            chat.running = *running.get(&node.id).unwrap_or(&0);
        }
        set_chat_running(&mut node.kids, running);
    }
}

/// Collects `chat_running` of each standing chat row in `nodes`, at any depth, keyed by the row's id.
fn collect_chat_running(nodes: &[Node], running: &mut HashMap<String, usize>) {
    for node in nodes {
        if node.chat.is_some() {
            running.insert(node.id.clone(), chat_running(node));
        }
        collect_chat_running(&node.kids, running);
    }
}

/// The model tag a row ends with: `⟨model⟩`. `short` drops the `provider/` prefix and the brackets, for a row
/// narrower than 100 cells.
fn model_tag(model: &str, short: bool) -> String {
    if short {
        return model.split_once('/').map_or(model, |(_, rest)| rest).to_owned();
    }
    format!("⟨{model}⟩")
}

/// The fields a row draws beside its name, as one shed step keeps them: the progress bar, the token total, the child
/// marks, the time and the seat tag. The model and machine columns are not among them: they are always drawn.
#[derive(Clone, Copy, Default)]
struct Shed {
    bar: bool,
    total: bool,
    marks: bool,
    time: bool,
    tag: bool,
}

/// The widths of the time, meter and `Σ` columns, each as wide as its widest value on screen. Every row draws its
/// fields in these columns, so the same field starts in the same cell down the whole tree.
#[derive(Clone, Copy, Default)]
struct Block {
    time: usize,
    meter: usize,
    sum: usize,
}

impl Block {
    /// The start cells of the time, meter and `Σ` fields when the block ends at `end`, each two cells left of the
    /// one after it; `None` for a column no row draws.
    fn starts(self, end: usize) -> [Option<usize>; 3] {
        let mut at = end;
        let mut place = |width: usize| -> Option<usize> {
            if width == 0 {
                return None;
            }
            at = at.saturating_sub(width);
            let start = at;
            at = at.saturating_sub(2);
            Some(start)
        };
        let sum = place(self.sum);
        let meter = place(self.meter);
        let time = place(self.time);
        [time, meter, sum]
    }
}

/// The columns the whole body draws on, computed once from every row of the tree. A zero width is a column no row draws.
#[derive(Clone, Copy, Default)]
struct Columns {
    block: Block,
    model: usize,
    /// The machine tag's column, two cells right of the model.
    machine: usize,
    bar: usize,
    /// Whether the seat tag is drawn: the last field the narrow layout drops.
    tag: bool,
    /// The fields the frame keeps, so the body can name the ones it hid.
    shed: Shed,
}

/// One row before its frame is known: its label and its fields. The frame, computed from every row of the tree, decides
/// which columns the row draws and how wide its name may be.
struct Parts {
    host: bool,
    selected: bool,
    /// The indent, the name and the seat tag, as drawn at full width.
    head: Vec<Span<'static>>,
    indent_width: usize,
    guides: usize, // guide spans before the name in `head`
    /// The name alone, and the seat tag after it (0 when the row has none).
    name_width: usize,
    tag_width: usize,
    /// The text a clipped label cuts: the lane's name, or the whole label when it has no seat tag.
    name: String,
    action: String,
    action_color: Color,
    /// The cells of the wait word, the first ` · ` part of a waiting row's action, which a row below 90 columns keeps
    /// whole; 0 when it keeps none, so always 0 with `panel.waitingView` off.
    lead: usize,
    age: String,
    meter: String,
    sum: String,
    /// The model id the row carries, as `row_model` gives it (the host row's from `set_host_model`), empty when none.
    model_id: String,
    /// The model label the frame draws: the tag as `row_parts` draws it until `frame_of` shortens it, empty when none.
    model: String,
    /// The step mark and a space, drawn before `model` and never cut; empty when the lane does not step or draws no model.
    step: String,
    /// The lane's machine until `frame_of` makes it the label the frame draws (`machine_tag`, cut), empty when unknown.
    machine: String,
    bar: Vec<Span<'static>>,
}

/// A line of the tree: a section heading, drawn whole, or a row drawn on its frame's columns.
enum Row {
    Section(Line<'static>),
    Lane(Box<Parts>),
}

/// The paint inputs for one tree row, in paint order. Everything else the paint reads it resolves live, so a palette or setting change reaches the next frame without a miss.
struct PreparedRow {
    id: String,
    /// The guide segments `flatten` built and this row's own guide colour, for its live and reply lines.
    segments: Vec<(String, Color)>,
    own: Color,
    /// Whether this row takes a streaming-reply line in place of the live phrase.
    reply: bool,
    /// The live-phrase text under the row, when the live line is on, else the none marker.
    live: Option<String>,
    /// The streaming text the reply renderer reads at paint.
    streaming: Option<String>,
    /// The failed row's error line under the selected row, built at the paint width.
    error_line: Option<Line<'static>>,
    /// Screen lines this entry takes (`entry_lines` at prepare time, 1 when condensed).
    entry: usize,
    /// The row before its frame: a finished line for a section, the parts for a lane.
    row: Row,
}

/// The progress inputs a row's bar is built from.
#[derive(Clone, PartialEq)]
struct ProgressInputs {
    style: ProgressStyle,
    look: ProgressLook,
    /// Each lane row's stage percent, by row id.
    leaf: BTreeMap<String, Option<u32>>,
    /// Each batch row's member ids and its mean percent.
    batches: BTreeMap<String, (Vec<String>, Option<u32>)>,
}

/// The one cached preparation of the tree. The key is every input the preparation read, so an equal key replays byte-identical parts.
#[derive(PartialEq)]
struct PreparedKey {
    generation: u64,
    view: (AgentsView, bool),
    group_by_playbook: bool,
    scope: Option<PathBuf>,
    screenful: usize,
    fold_settled: bool,
    lift_active: bool,
    expanded: BTreeSet<String>,
    width: usize,
    playbook_tag: bool,
    host_model: Option<String>,
    local_machine: Option<String>,
    selected_id: String,
    progress: ProgressInputs,
    live_line: bool,
    has_reply_renderer: bool,
    condensed: bool,
    redesign: bool,
}

impl PreparedKey {
    /// Whether the counts cached under this key still hold: they read the feed, the scope and the design.
    fn counts_match(&self, generation: u64, scope: &Option<PathBuf>) -> bool {
        self.generation == generation && self.scope == *scope && self.redesign == crate::ui::strip::is_redesign()
    }
}

struct PreparedRows {
    key: PreparedKey,
    flat: Vec<PreparedRow>,
    counts: AgentCounts,
    columns: Columns,
}

/// The selected row's id as `restore_selection` resolves it against the cached rows, for the cache key before any flatten.
fn resolved_selected_id(st: &State) -> String {
    let Some(prepared) = &st.prepared else {
        return st.selected_id.clone();
    };
    let flat = &prepared.flat;
    if flat.is_empty() {
        return String::new();
    }
    if !st.selected_id.is_empty() {
        if let Some(found) = flat.iter().position(|row| row.id == st.selected_id) {
            let row = |i: &usize| !is_group_header(&flat[*i].id);
            let above = (0..=found).rev().find(row);
            let below = (found..flat.len()).find(row);
            return flat[above.or(below).unwrap_or(found)].id.clone();
        }
    }
    let idx = st.selected.min(flat.len() - 1);
    let row = |i: &usize| !is_group_header(&flat[*i].id);
    let above = (0..=idx).rev().find(row);
    let below = (idx..flat.len()).find(row);
    flat[above.or(below).unwrap_or(idx)].id.clone()
}

/// The progress inputs now, over the ids the cached preparation measured, so an equal result is a hit and any changed measure is a miss.
fn progress_inputs_from(previous: &ProgressInputs) -> ProgressInputs {
    read_progress(|state| {
        if state.style == ProgressStyle::Off {
            return ProgressInputs { style: state.style, look: state.look.clone(), leaf: BTreeMap::new(), batches: BTreeMap::new() };
        }
        let leaf: BTreeMap<String, Option<u32>> = previous
            .leaf
            .keys()
            .map(|id| (id.clone(), frank_pct(state.frank_progress.get(id).copied())))
            .collect();
        let batches: BTreeMap<String, (Vec<String>, Option<u32>)> = previous
            .batches
            .iter()
            .map(|(id, (kids, _))| {
                let measured: Vec<u32> = kids.iter().filter_map(|kid| leaf.get(kid).copied().flatten()).collect();
                let measure = if measured.is_empty() || measured.len() != kids.len() {
                    None
                } else {
                    Some(measured.iter().sum::<u32>() / measured.len() as u32)
                };
                (id.clone(), (kids.clone(), measure))
            })
            .collect();
        ProgressInputs { style: state.style, look: state.look.clone(), leaf, batches }
    })
}

/// The progress inputs the preparation is about to read, taken before `row_parts` so a feed update mid-paint misses next frame instead of hitting stale parts.
fn progress_snapshot(every: &Flat) -> ProgressInputs {
    read_progress(|state| {
        if state.style == ProgressStyle::Off {
            return ProgressInputs { style: state.style, look: state.look.clone(), leaf: BTreeMap::new(), batches: BTreeMap::new() };
        }
        let mut leaf: BTreeMap<String, Option<u32>> = BTreeMap::new();
        let mut batches: BTreeMap<String, (Vec<String>, Option<u32>)> = BTreeMap::new();
        for (node, ..) in every {
            if node.kind == Kind::Batch {
                let kids: Vec<String> = node.kids.iter().map(|kid| kid.id.clone()).collect();
                let measured: Vec<u32> = kids.iter().filter_map(|kid| frank_pct(state.frank_progress.get(kid).copied())).collect();
                let measure = if measured.is_empty() || measured.len() != kids.len() {
                    None
                } else {
                    Some(measured.iter().sum::<u32>() / measured.len() as u32)
                };
                batches.insert(node.id.clone(), (kids, measure));
            } else {
                leaf.entry(node.id.clone()).or_insert_with(|| frank_pct(state.frank_progress.get(&node.id).copied()));
            }
        }
        ProgressInputs { style: state.style, look: state.look.clone(), leaf, batches }
    })
}

/// A row before its frame: its label and fields, with the shed left to `frame_of`.
fn row_parts(
    node: &Node,
    depth: usize,
    last: bool,
    segments: &[(String, Color)],
    own: Color,
    width: usize,
    is_open: bool,
    selected: bool,
    redesign: bool,
) -> Row {
    if is_group_header(&node.id) {
        return Row::Section(group_header_line(node, width, own));
    }
    if node.id.contains("/section/") {
        return Row::Section(section_line(node, width, is_open, selected));
    }
    if node.chat.is_some() {
        return Row::Section(chat_line(node, width, is_open, selected, own));
    }
    // A root keeps its 2-cell caret; a child's caret sits between the connector and its label (` ▾ `).
    let marker = match (depth == 0, !node.kids.is_empty(), is_open) {
        (true, true, true) => "▾ ",
        (true, true, false) => "▸ ",
        (false, true, true) => " ▾ ",
        (false, true, false) => " ▸ ",
        _ => "  ",
    };
    let connector = if depth == 0 {
        String::new()
    } else if last {
        "└─".to_owned()
    } else {
        "├─".to_owned()
    };
    let indent_width: usize = segments.iter().map(|(text, _)| crate::ui::kit::cell_width(text)).sum::<usize>() + crate::ui::kit::cell_width(&connector) + crate::ui::kit::cell_width(marker);
    let label = node_label(node);
    let state = node_state(node);
    // The redesign marks a failed row as Home does, seat or not: the mark and the failure colour, not dimmed.
    let failed = redesign && draws_fail_mark(node, state);
    let state_modifiers = (if node.kind == Kind::Lane || node.kind == Kind::Batch {
        Modifier::BOLD
    } else {
        Modifier::empty()
    }) | if !selected && !failed && (state == "done" || state == "fail") {
        Modifier::DIM
    } else {
        Modifier::empty()
    };
    let has_role_tag = node.kind == Kind::Lane && !node.seat.is_empty() && !node.name.trim().is_empty();
    let mut head: Vec<Span<'static>> = segments.iter().map(|(text, colour)| Span::styled(text.clone(), Style::default().fg(*colour))).collect();
    head.push(Span::styled(connector, Style::default().fg(own)));
    // The mark takes the marker's first blank cell, so a failed name starts in its neighbours' column. Only a lane or
    // worker row draws it, and those sit below a root, where that blank is the marker's first cell.
    let mark = if failed {
        Some("fail")
    } else if redesign && state == "cancelled" && node.kind != Kind::Batch && !is_structure(&node.id) {
        Some("cancelled")
    } else {
        None
    };
    match marker.strip_prefix(' ').zip(mark) {
        Some((rest, word)) => {
            head.push(Span::styled(glyph(word), Style::default().fg(state_color(word)).add_modifier(state_modifiers)));
            head.push(Span::styled(rest, Style::default().fg(own)));
        }
        None => head.push(Span::styled(marker, Style::default().fg(own))),
    }
    let guides = head.len(); // the guide spans come first; the name follows, then the tag
    if has_role_tag {
        let tag = &label[node.name.len()..];
        let seat_fg = seat_color(&node.seat);
        let name_fg = if failed { state_color("fail") } else { seat_fg };
        head.push(Span::styled(
            node.name.clone(),
            Style::default().fg(name_fg).add_modifier(state_modifiers),
        ));
        // The tag is `  ⟨seat⟩`, or `  ⟨seat · playbook⟩` when the playbook tag is shown: the playbook part takes its own colour.
        let (seat_part, playbook_part) = match tag.find(" · ") {
            Some(split) => (&tag[..split], Some(&tag[split..])),
            None => (tag, None),
        };
        head.push(Span::styled(
            seat_part.to_owned(),
            Style::default()
                .fg(seat_fg)
                .add_modifier(state_modifiers & !Modifier::DIM),
        ));
        if let Some(playbook_part) = playbook_part {
            let playbook_fg = playbook_color(bare_playbook(node.playbook.as_deref()).unwrap_or("no playbook"));
            head.push(Span::styled(
                playbook_part.to_owned(),
                Style::default()
                    .fg(playbook_fg)
                    .add_modifier(state_modifiers & !Modifier::DIM),
            ));
        }
    } else {
        let fg = if node.kind == Kind::Lane || failed {
            state_color(state)
        } else {
            seat_color(&node.seat)
        };
        head.push(Span::styled(
            label.clone(),
            Style::default().fg(fg).add_modifier(state_modifiers),
        ));
    }
    let cap = if width >= 90 { 10 } else { 6 };
    // A batch row's time is its age column alone: its action is empty, so the dispatch time is not drawn twice. The
    // action is drawn on a wide panel, and below 90 columns on a waiting row that is not stale, which keeps its wait
    // word (`lead`) whole at the head of its action. Only with `panel.waitingView` on: off, a narrow row draws no action.
    let narrow_wait = config::waiting_view() && width < 90 && node.kind != Kind::Batch && agent_subscribe::is_waiting(state) && state != "stale";
    let action = if node.kind == Kind::Batch || (width < 90 && !narrow_wait) { String::new() } else { node.action.clone() };
    let lead = if narrow_wait { crate::ui::kit::cell_width(node.action.split(" · ").next().unwrap_or_default()) } else { 0 };
    let action_color = match (node.kind, state) {
        (Kind::Worker, "fail") => state_color("fail"),
        (Kind::Lane, _) if node.action == REVIVE_HINT => Color::Indexed(245),
        _ => Color::Indexed(250),
    };
    // The host root row shows the chat's model, and nothing when the chat has none. Frank unit and worker rows
    // show their own model; batch and root rows show none. Below 100 columns the tag drops its provider and brackets.
    let is_host_root = depth == 0 && node.id == "root/host";
    let short = width < 100;
    let model_id = if is_host_root {
        get_text(&HOST_MODEL)
    } else if node.kind == Kind::Batch || is_structure(&node.id) {
        None
    } else {
        Some(agent_tree_view::row_model(node))
    }
    .filter(|model| !model.is_empty())
    .unwrap_or_default();
    let model = if model_id.is_empty() { String::new() } else { model_tag(&model_id, short) };
    let step = node.step.as_ref().filter(|_| !model.is_empty()).map(|mark| format!("{mark} ")).unwrap_or_default();
    // The block texts: the time, the child marks and the token total. The host root carries none of them.
    let (age, meter, sum) = if is_host_root {
        (String::new(), String::new(), String::new())
    } else {
        let sum = match node.kind {
            Kind::Batch => agent_tree_view::batch_sum_label(node),
            _ => agent_tree_view::sum_label(node),
        };
        (node.age.clone(), child_dots(node, cap), sum)
    };
    let name_width = if has_role_tag { span_width(&head[guides..guides + 1]) } else { span_width(&head[guides..]) };
    let tag_width = if has_role_tag { span_width(&head[guides + 1..]) } else { 0 };
    let progress_style = read_progress(|state| state.style);
    // Structure rows (roots and `<root>/section/<name>` headings) carry no progress; a batch does.
    let has_progress = node.kind == Kind::Batch || !is_structure(&node.id);
    let bar = if progress_style != ProgressStyle::Off && has_progress {
        let pct = if node.kind == Kind::Batch {
            batch_pct(node)
        } else {
            frank_pct(get_frank_progress(&node.id))
        };
        // A lane that is not a unit (not a Frank unit seat, not a batch) with no measure draws its state word in the
        // cells' place: no bar, no percent. A Frank unit seat with no stage (failed or cancelled) draws nothing.
        if pct.is_none() && node.kind != Kind::Batch && !is_unit_seat(&node.seat) {
            vec![Span::raw(" "), Span::raw(state)]
        } else {
            progress_spans(progress_style, state, pct)
        }
    } else {
        Vec::new()
    };
    Row::Lane(Box::new(Parts {
        host: is_host_root,
        selected,
        head,
        indent_width,
        guides,
        name_width,
        tag_width,
        name: if has_role_tag { node.name.clone() } else { label },
        action,
        action_color,
        lead,
        age,
        meter,
        sum,
        model_id,
        model,
        step,
        machine: node.machine.clone().unwrap_or_default(),
        bar,
    }))
}

/// The body's shed order before the model shortens: every field, then without the seat tag, then without the child marks,
/// then without the progress bar. The first step at which every row fits is drawn.
const SHED_BEFORE_MODEL: [Shed; 4] = [
    Shed { bar: true, total: true, marks: true, time: true, tag: true },
    Shed { bar: true, total: true, marks: true, time: true, tag: false },
    Shed { bar: true, total: true, marks: false, time: true, tag: false },
    Shed { bar: false, total: true, marks: false, time: true, tag: false },
];

/// The fields once the bar has gone: the time and the token total, which go in turn after the names are cut.
const BAR_GONE: Shed = SHED_BEFORE_MODEL[3];

/// The name floor that keeps a name whole.
const WHOLE: usize = usize::MAX;

/// The fewest cells the time column is drawn in once a row draws a time: `10s` fits without the column widening.
const TIME_CELLS: usize = 3;

/// A name is cut to no fewer than this many cells while the time and the total draw, and then to `NAME_CUT_LAST`.
const NAME_CUT_FIRST: usize = 24;
const NAME_CUT_LAST: usize = 12;

/// The fallback steps after the model and machine labels, each a frame and the name floor it must fit: the time, then the
/// total, go in turn.
const TAIL_STEPS: [(Shed, usize); 4] = [
    (BAR_GONE, NAME_CUT_FIRST),
    (Shed { time: false, ..BAR_GONE }, NAME_CUT_FIRST),
    (Shed { time: false, total: false, ..BAR_GONE }, NAME_CUT_FIRST),
    (Shed { time: false, total: false, ..BAR_GONE }, NAME_CUT_LAST),
];
/// The condensed fallback's steps: the total goes first, then the names are cut to `NAME_CUT_LAST`, and the time goes last.
const CONDENSED_TAIL_STEPS: [(Shed, usize); 3] = [
    (Shed { total: false, ..BAR_GONE }, NAME_CUT_FIRST),
    (Shed { total: false, ..BAR_GONE }, NAME_CUT_LAST),
    (Shed { time: false, total: false, ..BAR_GONE }, NAME_CUT_LAST),
];

/// The narrowest a model column is cut to, once the model is shortened and a name still does not fit. A model is never
/// dropped.
const MODEL_MIN: usize = 8;

/// Whether every lane row fits `frame` at `width`, its name at least `floor` cells long (`WHOLE` for the whole name).
fn fits(lanes: &[&Parts], frame: &Columns, width: usize, floor: usize) -> bool {
    lanes.iter().all(|part| {
        let tag = if frame.tag { part.tag_width } else { 0 };
        part.indent_width + part.name_width.min(floor) + tag <= name_room(part, frame, width)
    })
}

/// How many different labels `labels` holds.
fn distinct(labels: &[String]) -> usize {
    labels.iter().collect::<BTreeSet<_>>().len()
}

/// The first `-` segment of a label and what follows it, when something follows.
fn lead_segment(label: &str) -> Option<(&str, &str)> {
    label.split_once('-').filter(|(_, rest)| !rest.is_empty())
}

/// `labels` with one leading `-` segment dropped from every label that starts with a segment two or more different labels
/// share, when the labels stay distinct; `None` when no segment can go.
fn drop_shared_segment(labels: &[String]) -> Option<Vec<String>> {
    let heads: BTreeSet<&str> = labels.iter().filter_map(|label| lead_segment(label)).map(|(head, _)| head).collect();
    for head in heads {
        let sharing: BTreeSet<&String> =
            labels.iter().filter(|label| lead_segment(label).is_some_and(|(lead, _)| lead == head)).collect();
        if sharing.len() < 2 {
            continue;
        }
        let next: Vec<String> = labels
            .iter()
            .map(|label| match lead_segment(label) {
                Some((lead, rest)) if lead == head => rest.to_owned(),
                _ => label.clone(),
            })
            .collect();
        if distinct(&next) == distinct(labels) {
            return Some(next);
        }
    }
    None
}

/// The model labels the rows draw, rung by rung, from the tag `row_parts` drew (rung 0) to the shortest form the rules
/// reach: rung 1 drops the provider prefix and the brackets, rung 2 drops the leading `-` segment that two or more models
/// share. A rung that would make two different models read alike is not taken.
fn model_rungs(lanes: &[&Parts]) -> Vec<Vec<String>> {
    let drawn: Vec<String> = lanes.iter().map(|part| part.model.clone()).collect();
    let bare: Vec<String> = lanes.iter().map(|part| model_tag(&part.model_id, true)).collect();
    let mut rungs = vec![drawn];
    if bare != rungs[0] && distinct(&bare) == distinct(&rungs[0]) {
        rungs.push(bare);
    }
    if let Some(next) = rungs.last().and_then(|last| drop_shared_segment(last)) {
        rungs.push(next);
    }
    rungs
}

/// The frame the body draws and the model and machine labels it draws with: the first step of the shed order at which every
/// row fits. `condensed` starts that ladder at its last step (`BAR_GONE`), so the bar, child marks and seat tag go first.
/// The model shortens rung by rung first, then the widest machine name is cut to `MACHINE_MIN`, then the widest
/// model label is cut, each as far as the names stay whole; then the names are cut to `NAME_CUT_FIRST`, the time and the
/// total go, and the names are cut to `NAME_CUT_LAST`; condensed, the total goes first and the time last (`CONDENSED_TAIL_STEPS`).
/// `here` is this machine's name, as `machine_tag` reads it.
fn fit_body(lanes: &[&Parts], rungs: &[Vec<String>], width: usize, here: Option<&str>, condensed: bool) -> (Columns, Vec<String>, Vec<String>) {
    let drawn = &rungs[0];
    let machines: Vec<String> = lanes.iter().map(|part| machine_tag(&part.machine, here)).collect();
    let first = if condensed { SHED_BEFORE_MODEL.len() - 1 } else { 0 };
    for &shed in &SHED_BEFORE_MODEL[first..] {
        let frame = columns_for(lanes, drawn, &machines, shed);
        if fits(lanes, &frame, width, WHOLE) {
            return (frame, drawn.clone(), machines);
        }
    }
    for labels in &rungs[1..] {
        let frame = columns_for(lanes, labels, &machines, BAR_GONE);
        if fits(lanes, &frame, width, WHOLE) {
            return (frame, labels.clone(), machines);
        }
    }
    let last = &rungs[rungs.len() - 1];
    let widest = machines.iter().map(|label| crate::ui::kit::cell_width(label)).max().unwrap_or(0);
    for cells in (MACHINE_MIN..widest).rev() {
        let cut = cut_labels(&machines, cells);
        let frame = columns_for(lanes, last, &cut, BAR_GONE);
        if fits(lanes, &frame, width, WHOLE) {
            return (frame, last.clone(), cut);
        }
    }
    let machines = cut_labels(&machines, MACHINE_MIN);
    let widest = last.iter().map(|label| crate::ui::kit::cell_width(label)).max().unwrap_or(0);
    for cells in (MODEL_MIN..widest).rev() {
        let labels = cut_labels(last, cells);
        let frame = columns_for(lanes, &labels, &machines, BAR_GONE);
        if fits(lanes, &frame, width, WHOLE) {
            return (frame, labels, machines);
        }
    }
    let labels = cut_labels(last, MODEL_MIN);
    let steps: &[(Shed, usize)] = if condensed { &CONDENSED_TAIL_STEPS } else { &TAIL_STEPS };
    let mut frame = Columns::default();
    for &(shed, floor) in steps {
        frame = columns_for(lanes, &labels, &machines, shed);
        if fits(lanes, &frame, width, floor) {
            break;
        }
    }
    (frame, labels, machines)
}

/// The notice line that names the fields the frame hid at `width` cells, `None` when it hid none.
fn hidden_notice(frame: &Columns, width: usize) -> Option<Line<'static>> {
    let kept = frame.shed;
    let names: Vec<&str> = [(kept.total, "tokens"), (kept.time, "time"), (kept.marks, "marks"), (kept.bar, "bar"), (kept.tag, "seat")]
        .into_iter().filter(|(shown, _)| !shown).map(|(_, name)| name).collect();
    (!names.is_empty()).then(|| {
        let text = hidden_notice_text(&names, width, width, true);
        Line::from(Span::styled(kit::clip(&text, width), Style::default().fg(Color::Indexed(250)).add_modifier(Modifier::DIM)))
    })
}

/// The longest wording of the hidden-fields notice for a `width`-column frame that fits `budget` cells, so a cut
/// never lands inside a name. `ellipsis` also allows `first, …`, which drops the count of the rest. Falls back to
/// "hidden", which may itself exceed `budget`.
pub(crate) fn hidden_notice_text(names: &[&str], width: usize, budget: usize, ellipsis: bool) -> String {
    let head = format!("hidden at {width} columns");
    std::iter::once(format!("{head}: {}", names.join(", ")))
        .chain((1..names.len()).rev().flat_map(|k| {
            let first = names[..k].join(", ");
            [Some(format!("{head}: {first} +{} more", names.len() - k)), ellipsis.then(|| format!("{head}: {first}, …"))]
                .into_iter()
                .flatten()
        }))
        .chain([head.clone()])
        .find(|text| kit::cell_width(text) <= budget)
        .unwrap_or_else(|| "hidden".to_owned())
}

/// The first cell a row's fields draw in: the leftmost of the block, the model column, the machine column and the bar
/// column. `width` when no row draws a field.
fn fields_start(frame: &Columns, width: usize) -> usize {
    let tail = width.saturating_sub(frame.bar);
    let model_end = model_end(frame, width);
    let model_at = model_end.saturating_sub(frame.model);
    let block_end = if frame.model > 0 { model_at.saturating_sub(2) } else { model_end };
    let mut start = width;
    if frame.model > 0 {
        start = start.min(model_at);
    }
    if frame.machine > 0 {
        start = start.min(tail.saturating_sub(frame.machine));
    }
    if frame.bar > 0 {
        start = start.min(tail);
    }
    if let Some(block) = frame.block.starts(block_end).into_iter().flatten().min() {
        start = start.min(block);
    }
    start
}

/// The cells a row's indent, name and seat tag may take: up to two cells short of the fields. The host root draws no
/// time, marks, bar or total, so its label is held to the model and machine columns alone, the machine ending at the bar's
/// edge.
fn name_room(part: &Parts, frame: &Columns, width: usize) -> usize {
    if part.host {
        let end = model_end(frame, width);
        return if frame.model > 0 {
            end.saturating_sub(frame.model + 2)
        } else if frame.machine > 0 {
            end
        } else {
            width
        };
    }
    let start = fields_start(frame, width);
    if start < width { start.saturating_sub(2) } else { width }
}

/// The columns of the fields `shed` keeps, each as wide as its widest value over `lanes`; the model and machine columns are
/// as wide as the widest of `labels` and `machines`, the labels the rows draw in this frame.
fn columns_for(lanes: &[&Parts], labels: &[String], machines: &[String], shed: Shed) -> Columns {
    let mut frame = Columns { tag: shed.tag, shed, ..Columns::default() };
    for ((part, label), machine) in lanes.iter().zip(labels).zip(machines) {
        if !part.host {
            if shed.time {
                frame.block.time = frame.block.time.max(crate::ui::kit::cell_width(&part.age));
            }
            if shed.marks {
                frame.block.meter = frame.block.meter.max(crate::ui::kit::cell_width(&part.meter));
            }
            if shed.total {
                frame.block.sum = frame.block.sum.max(crate::ui::kit::cell_width(&part.sum));
            }
        }
        frame.model = frame.model.max(crate::ui::kit::cell_width(&part.step) + crate::ui::kit::cell_width(label));
        frame.machine = frame.machine.max(crate::ui::kit::cell_width(machine));
        if shed.bar {
            frame.bar = frame.bar.max(span_width(&part.bar));
        }
    }
    // A time column that some row draws keeps `TIME_CELLS` cells, so an age that grows from `9s` to `10s` moves no column.
    if frame.block.time > 0 {
        frame.block.time = frame.block.time.max(TIME_CELLS);
    }
    frame
}

/// The one frame the whole body draws on, from every row of the tree, and the model and machine labels each lane row draws in
/// it (`fit_body`). A name is cut only in `draw_row`, to the room the frame leaves it. `condensed` is passed on to `fit_body`.
fn frame_of(rows: &mut [Row], width: usize, here: Option<&str>, condensed: bool) -> Columns {
    let (columns, labels, machines) = {
        let lanes: Vec<&Parts> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Lane(part) => Some(&**part),
                Row::Section(_) => None,
            })
            .collect();
        fit_body(&lanes, &model_rungs(&lanes), width, here, condensed)
    };
    let parts = rows.iter_mut().filter_map(|row| match row {
        Row::Lane(part) => Some(part),
        Row::Section(_) => None,
    });
    for ((part, label), machine) in parts.zip(labels).zip(machines) {
        part.model = label;
        part.machine = machine;
    }
    columns
}

/// Draws a lane row on the body's columns at `width` cells: its indent and name, cut to the room the fields leave, its
/// seat tag and, on a wide body, its action; then the time, meter and token total in their columns, the model, the
/// machine tag at the edge and the bar after it.
fn draw_row(part: &Parts, frame: &Columns, width: usize) -> Line<'static> {
    let room = name_room(part, frame, width);
    let tag = if frame.tag { part.tag_width } else { 0 };
    let name_cells = room.saturating_sub(part.indent_width + tag);
    // A row that keeps its wait word gives its name the word's cells and a gap, never below NAME_CUT_LAST. A name that
    // cannot give them keeps its width, and the word then shows only where the room left it.
    let name_cells = if part.lead > 0 && name_cells >= part.lead + 2 + NAME_CUT_LAST { name_cells - part.lead - 2 } else { name_cells };
    let guides = part.guides; // the count `row_parts` emitted, not inferred from the tag
    let mut label: Vec<Span<'static>> = part.head[..guides].to_vec();
    if part.name_width <= name_cells {
        label.push(part.head[guides].clone());
    } else {
        label.push(Span::styled(kit::cut(&part.name, name_cells), part.head[guides].style));
    }
    if frame.tag && part.tag_width > 0 {
        label.extend(part.head[guides + 1..part.head.len()].iter().cloned());
    }
    let label_width = span_width(&label);
    let mut pieces = Vec::new();
    // A row with a wait word shows it whole or not at all; any other action needs 8 cells to be worth drawing.
    let min_action = if part.lead > 0 { part.lead } else { 8 };
    if !part.action.is_empty() && room.saturating_sub(label_width + 2) >= min_action {
        let avail = room - label_width - 2;
        let action = if part.lead > 0 { clip_parts(&part.action, avail) } else { clip_words(&part.action, avail) };
        pieces.push((label_width + 2, vec![Span::styled(action, Style::default().fg(part.action_color))]));
    }
    let text = Style::default().fg(Color::Indexed(250));
    let tail = width.saturating_sub(frame.bar);
    let model_end = model_end(frame, width);
    let block_end = if frame.model > 0 { model_end.saturating_sub(frame.model + 2) } else { model_end };
    let starts = frame.block.starts(block_end);
    if !part.age.is_empty()
        && let Some(start) = starts[0]
    {
        let at = start + frame.block.time.saturating_sub(crate::ui::kit::cell_width(&part.age));
        pieces.push((at, vec![Span::styled(part.age.clone(), text)]));
    }
    if !part.meter.is_empty()
        && let Some(start) = starts[1]
    {
        pieces.push((start, vec![Span::styled(part.meter.clone(), text)]));
    }
    if !part.sum.is_empty()
        && let Some(start) = starts[2]
    {
        let at = start + frame.block.sum.saturating_sub(crate::ui::kit::cell_width(&part.sum));
        pieces.push((at, vec![Span::styled(part.sum.clone(), text)]));
    }
    if frame.model > 0 && !part.model.is_empty() {
        let room = frame.model.saturating_sub(kit::cell_width(&part.step));
        let model = format!("{}{}", part.step, kit::cut(&part.model, room));
        let at = model_end.saturating_sub(crate::ui::kit::cell_width(&model));
        pieces.push((at, vec![Span::styled(model, text)]));
    }
    if frame.machine > 0 && !part.machine.is_empty() {
        let machine = kit::cut(&part.machine, frame.machine);
        let at = tail.saturating_sub(crate::ui::kit::cell_width(&machine));
        pieces.push((at, vec![Span::styled(machine, text)]));
    }
    if frame.bar > 0 && !part.bar.is_empty() {
        pieces.push((tail, part.bar.clone()));
    }
    pieces.push((0, label));
    pieces.sort_by_key(|(at, _)| *at);
    let mut spans = Vec::new();
    let mut cursor = 0;
    for (at, cells) in pieces {
        if at > cursor {
            spans.push(Span::raw(" ".repeat(at - cursor)));
            cursor = at;
        }
        cursor += span_width(&cells);
        spans.extend(cells);
    }
    if part.selected {
        for span in &mut spans {
            span.style = span.style.bg(Color::Indexed(237));
        }
    }
    Line::from(spans)
}

/// Screen lines an entry takes. A lane with a live phrase takes a second `↳` line when the live line is on.
fn entry_lines(node: &Node) -> usize {
    if has_streaming_reply(node) {
        1 + REPLY_LINES
    } else if config::agents_live_line() && live_text(node).is_some() {
        2
    } else {
        1
    }
}

/// Where the shell word at the start of `text` ends: the first space, `;`, `&` or newline that is outside quotes,
/// a `\` escape and a `$(...)` substitution. An unclosed quote runs to the end.
fn shell_word_end(text: &str) -> usize {
    let mut quote = None;
    let mut escaped = false;
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (None | Some('"'), '\\') => escaped = true,
            (Some(open), c) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ' ' | ';' | '&' | '\n') if depth == 0 => return i,
            (None, _) => {}
        }
    }
    text.len()
}

/// A bash command without its leading `cd <path>` and the `&&`, `;` or newline after it, when a command follows.
/// The feed calls it before the summary is cut at `taskLastToolChars`: a long worktree path would otherwise cut the
/// command before its separator. The path is one shell word, so quotes, escapes and `$(...)` do not end it early.
pub fn strip_cd(command: &str) -> &str {
    let Some(rest) = command.strip_prefix("cd ").map(|rest| rest.trim_start_matches(' ')) else {
        return command;
    };
    let path_end = shell_word_end(rest);
    let tail = rest[path_end..].trim_start_matches(' ');
    let skip = if tail.starts_with("&&") {
        2
    } else if tail.starts_with([';', '\n']) {
        1
    } else {
        return command;
    };
    let words = tail[skip..].trim_start();
    if words.is_empty() { command } else { words }
}

/// The phrase under a lane row, or `None` when the row has no `↳` line. A waiting lane names what it waits on: the
/// action text from `waiting for` on, with any job id dropped, a queued line (`queued for a build slot`) whole,
/// or a wait reason, which the feed also puts on the tool line of a row with no tool call. With `panel.waitingView`
/// on, a waiting lane shows its whole action instead (`test run · job-3`, `build queue · 2 ahead · <reason>`).
/// A gating lane names its step. A settled lane shows its first line: a failed
/// one its error, a done one its action. Any other lane shows its last tool call, as the daemon carries it.
/// A standing chat row has no `↳` line: its row already names what it waits on.
fn live_text(node: &Node) -> Option<String> {
    if node.kind != Kind::Lane || node.chat.is_some() {
        return None;
    }
    match node.state {
        "wait" if node.action.starts_with("queued for ") => Some(node.action.trim().to_owned()),
        "wait" if !config::waiting_view() => {
            let Some((_, rest)) = node.action.split_once("waiting for") else {
                return node.last_tool.clone().filter(|line| *line == node.action);
            };
            let words: Vec<&str> = rest.split_whitespace().filter(|word| !is_job_id(word)).collect();
            (!words.is_empty()).then(|| format!("waiting for {}", words.join(" ")))
        }
        "wait" | "children" | "build" | "gate" | "land" | "retry" | "ask" => {
            let action = node.action.trim();
            (!action.is_empty()).then(|| action.to_owned())
        }
        "done" => first_line(&node.action),
        "fail" | "cancelled" => first_line(&node.error).or_else(|| first_line(&node.action)),
        _ => node.last_tool.clone(),
    }
}

/// A job id as the feed names it: a `job` word with a digit in it, such as `job-3`.
fn is_job_id(word: &str) -> bool {
    word.starts_with("job") && word.chars().any(|c| c.is_ascii_digit())
}

fn first_line(text: &str) -> Option<String> {
    text.lines().next().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned)
}

/// `text` cut to its whole ` · ` parts that fit `width` cells. The first part is always kept, so the caller passes a
/// `width` that holds it.
fn clip_parts(text: &str, width: usize) -> String {
    let mut parts = text.split(" · ");
    let mut kept = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let next = format!("{kept} · {part}");
        if kit::cell_width(&next) > width {
            break;
        }
        kept = next;
    }
    kept
}

/// `text` cut to `width` cells on a word boundary: the whole words that fit, then `…` when cut. A first word
/// wider than `width` is cut by graphemes.
fn clip_words(text: &str, width: usize) -> String {
    if kit::cell_width(text) <= width {
        return text.to_owned();
    }
    let limit = width.saturating_sub(1);
    let mut kept = String::new();
    for word in text.split_inclusive(' ') {
        let end = format!("{kept}{}", word.trim_end_matches(' '));
        if kit::cell_width(&end) > limit {
            break;
        }
        kept.push_str(word);
    }
    let kept = kept.trim_end();
    if kept.is_empty() {
        return kit::cut(text, width);
    }
    format!("{kept}…")
}

fn live_line(segments: &[(String, Color)], own: Color, text: &str, width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = segments.iter().map(|(segment, colour)| Span::styled(segment.clone(), Style::default().fg(*colour))).collect();
    spans.push(Span::styled("  ↳ ".to_owned(), Style::default().fg(own)));
    let rest = dim_line(text, width.saturating_sub(span_width(&spans)));
    spans.extend(rest.spans);
    Line::from(spans)
}

fn dim_line(text: &str, width: usize) -> Line<'static> {
    Line::from(Span::styled(
        clip_words(text, width),
        Style::default().fg(Color::Indexed(250)).add_modifier(Modifier::DIM),
    ))
}

/// Lines a lane's streaming reply takes under its row.
const REPLY_LINES: usize = 2;

/// Cells the `  ↳ ` marker takes after the tree prefix.
const REPLY_MARK_WIDTH: usize = 4;

/// Whether the lane has streaming reply text to draw; width-free so the scroll cost needs no width.
/// A host with no reply renderer (`frank panel`, `frank --tab`) has none, so its rows keep the live phrase.
fn has_streaming_reply(node: &Node) -> bool {
    crate::has_reply_renderer() && node.streaming.as_deref().is_some_and(|text| !text.trim().is_empty())
}

/// Style marker on a reply cell: the dock's recolour leaves a cell that carries it as drawn.
pub(crate) const KEEP_COLOURS: Modifier = Modifier::from_bits_retain(1 << 15);



/// The progress cells after a row: a bar of the look's `bar_width` cells with its percent, or a rail of
/// `rail_cells` cells with the cells up to the row's stage lit. A row with no stage draws nothing, so it carries
/// no bar and no percent.
fn progress_spans(style: ProgressStyle, frank_state: &str, pct: Option<u32>) -> Vec<Span<'static>> {
    let Some(pct) = pct else {
        return Vec::new();
    };
    match style {
        ProgressStyle::Bars => {
            let width = read_progress(|state| state.look.bar_width);
            let mut spans = vec![Span::raw(" ")];
            spans.extend(bar_and_percent(pct, width, frank_stops(frank_state)));
            spans
        }
        ProgressStyle::Rail => read_progress(|state| {
            let look = &state.look;
            let cells = look.rail_cells;
            let mut spans = vec![Span::raw(" ")];
            // The stage runs over the rail's cells: 0% fills the first cell, 100% fills them all.
            let stage_idx = (pct as usize * cells.saturating_sub(1) / 100).min(cells.saturating_sub(1));
            // `remap_rail` maps the keys to the look's rail colours.
            for i in 0..cells {
                let (glyph, colour) = if i <= stage_idx {
                    (&look.filled_glyph, PROGRESS_KEY_FILLED)
                } else {
                    (&look.empty_glyph, PROGRESS_KEY_EMPTY)
                };
                spans.push(Span::styled(glyph.clone(), Style::default().fg(colour)));
            }
            spans
        }),
        ProgressStyle::Off => Vec::new(),
    }
}

/// A settled section (Idle, Failed, Completed) starts folded when it draws more rows than the pane is tall and no
/// row under it is active, and always with `z` on. The Workers section always starts folded to its one count line. Enter or `l` opens a
/// section. A user key overrides the default: `!id` closed, `id` open.
fn expanded(n: &Node, st: &State) -> bool {
    if st.expanded.contains(&format!("!{}", n.id)) {
        return false;
    }
    st.expanded.contains(&n.id) || (n.kind == Kind::Lane && !folds_by_default(n, st))
}

/// True for the Workers section, and for a settled section that draws more rows than `st.screenful` (or any while
/// `z` holds `st.fold_settled` on) with no active row under it. A running child never folds out of sight.
fn folds_by_default(n: &Node, st: &State) -> bool {
    const SETTLED: [&str; 3] = ["/section/idle", "/section/failed", "/section/completed"];
    if n.id.ends_with(super::agent_roots::WORKERS_SECTION) {
        return true;
    }
    // A standing chat not on screen folds to its name until it is opened, whatever its agents do.
    if n.chat.as_ref().is_some_and(|chat| !chat.current) {
        return true;
    }
    if any_active(&n.kids) {
        return false;
    }
    // `z` closes every Frank unit and section with nothing active under it; a root stays open.
    let closed_by_z = st.fold_settled && (n.id.contains("/section/") || (n.kind == Kind::Lane && !is_structure(&n.id)));
    closed_by_z || (SETTLED.iter().any(|tail| n.id.ends_with(tail)) && drawn_below(n, st) > st.screenful)
}

/// The rows `flatten` draws under `n`: each kid but an open batch, and the rows under each kid that is expanded.
fn drawn_below(n: &Node, st: &State) -> usize {
    n.kids.iter().map(|kid| usize::from(!is_open_batch(kid, st)) + if expanded(kid, st) { drawn_below(kid, st) } else { 0 }).sum()
}

pub(super) fn any_active(nodes: &[Node]) -> bool {
    nodes.iter().any(|n| agent_subscribe::is_active(node_state(n)) || any_active(&n.kids))
}
/// Re-finds the selected row by lane identity after a refreshed snapshot.
/// `st.selected` is a row index into the previous flatten; a live refresh can
/// insert or drop rows above it, so the index alone points at a different
/// lane. When the remembered id still exists, the selection follows it; when
/// a fold above it hides it, the selection goes to that folded row; when
/// the selected lane is gone, the index is clamped and `selected_id` re-syncs
/// to whatever the index now names. A fresh session (empty `selected_id`)
/// keeps the index it starts at, the first row. The clamp lives here, so
/// the function is safe standalone — the key handler calls it before
/// resolving a key against a possibly shifted flat.
// The panel-parity lane owns this file; remove with the nested if fixed there.
#[allow(clippy::collapsible_if)]
pub(super) fn restore_selection(flat: &Flat, st: &mut State) {
    if !st.selected_id.is_empty() {
        let drawn = flat.iter().position(|(node, ..)| node.id == st.selected_id);
        // The walk is top down, so the last row holding the hidden one is the fold nearest to it.
        let folded = || flat.iter().rposition(|(node, ..)| ancestors_of(&node.kids, &st.selected_id).is_some());
        if let Some(found) = drawn.or_else(folded) {
            st.selected = found;
        }
    }
    if flat.is_empty() {
        // An empty tree must not carry a stale identity into the next frame.
        st.selected_id = String::new();
        return;
    }
    st.selected = settle_on_row(flat, st.selected.min(flat.len() - 1), false);
    st.selected_id = flat[st.selected].0.id.clone();
}
pub(super) fn state_color(s: &str) -> Color {
    Color::Indexed(match s {
        "run" | "children" | "build" => 220,
        "gate" | "land" => 177,
        "wait" => 75,
        "retry" => 208,
        "done" => 78,
        "idle" | "stale" => 245,
        "fail" | "ask" => 203,
        "cancelled" => 245,
        _ => 250,
    })
}
/// The key a seat is looked up by: the `frank-` prefix is dropped and the two retired unit seat names map to their roles.
pub(super) fn seat_role(seat: &str) -> &str {
    match seat.strip_prefix("frank-").unwrap_or(seat) {
        "poteto-agent-deep" => "deep",
        "poteto-agent" | "pot" | "frank" => "frank",
        "lead" => "lead",
        role => role,
    }
}

pub(super) fn glyph(s: &str) -> &'static str {
    match s {
        "run" => "●",
        "gate" => "◉",
        "wait" => "◔",
        "children" => "◑",
        "build" => "▲",
        "land" => "▶",
        "retry" => "↻",
        "ask" => "◆",
        "done" => "✓",
        "idle" => "◌",
        "stale" => "◌",
        "fail" => "✗",
        "cancelled" => "⊘",
        _ => "?",
    }
}
/// The state dot a lane's state word draws on the lane view's header: the glyph and colour the Agents
/// row draws for the tree key that word maps to (`agent_subscribe::state`).
pub fn state_dot(word: &str) -> (&'static str, Color) {
    let key = super::agent_subscribe::state(word);
    (glyph(key), state_color(key))
}
/// A batch row's text. The count comes first (`2x explorer`), then the progress
/// counts `· 1 running · 1 done` for each state some member is in; a state no member is in is omitted.
/// `pending` is every member in no drawn state (waiting), so the suffix sums to
/// `count` (`node_label` counts it as the `_` arm).
pub(super) fn batch_label(count: usize, seat: &str, running: usize, done: usize, failed: usize, cancelled: usize, pending: usize) -> String {
    let mut label = format!("{count}x {seat}");
    for (n, word) in [(running, "running"), (done, "done"), (failed, "failed"), (cancelled, "cancelled"), (pending, "pending")] {
        if n > 0 {
            label.push_str(" · ");
            label.push_str(&format!("{n} {word}"));
        }
    }
    label
}
fn node_label(n: &Node) -> String {
    match n.kind {
        Kind::Lane => {
            if n.name.trim().is_empty() {
                n.seat.clone()
            } else if n.seat.is_empty() {
                n.name.clone()
            } else {
                let seat = n.seat.replace("frank-", "f·").replace("poteto-agent", "unit").replace("frank", "unit");
                if config::agents_playbook_tag() {
                    let playbook = n.playbook.as_deref().unwrap_or("-");
                    format!("{}  ⟨{seat} · {playbook}⟩", n.name)
                } else {
                    format!("{}  ⟨{seat}⟩", n.name)
                }
            }
        },
        Kind::Batch => {
            let (mut running, mut done, mut failed, mut cancelled, mut pending) = (0usize, 0usize, 0usize, 0usize, 0usize);
            for kid in &n.kids {
                match node_state(kid) {
                    s if agent_subscribe::is_running(s) => running += 1,
                    "done" => done += 1,
                    "fail" => failed += 1,
                    "cancelled" => cancelled += 1,
                    _ => pending += 1,
                }
            }
            batch_label(n.kids.len(), &n.seat, running, done, failed, cancelled, pending)
        }
        Kind::Worker => n.name.clone(),
    }
}
/// The scoped tree's own counts, nested children included. Section, root and batch rows are structure, not agents, so
/// they are never counted. How many lanes run is the daemon's tally (`running::running`), not counted here.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct AgentCounts {
    /// The running lanes the tree holds, waiting ones included: the tally's total less those the scope leaves out.
    pub(crate) shown: usize,
    /// The settled lane rows (`Kind::Lane`).
    pub(crate) complete: usize,
    /// The rows that draw the failed mark under the redesign, workers too, and lane rows only in the classic design.
    pub(crate) failed: usize,
    /// The rows in the cancelled state, counted where the failed mark is: a cancelled row is not a failure.
    pub(crate) cancelled: usize,
}

/// A structure row's id (a root or a `<root>/section/<name>` heading) starts with `root/`. A lane id may
/// contain `/`: a peer's lane is `<machine>/<lane id>`, so the test is the prefix, not a slash.
pub(super) fn is_structure(id: &str) -> bool {
    id.starts_with("root/")
}

/// Every root's kids, at any depth, through the state sections the feed draws.
pub(crate) fn agent_counts(roots: &[Node]) -> AgentCounts {
    let mut counts = AgentCounts::default();
    let redesign = crate::ui::strip::is_redesign();
    for root in roots {
        count_agents(&root.kids, &mut counts, redesign);
    }
    counts
}

/// `(blocked, ready)` counted over the unit stages the Units tab's section headings count
/// (`units_sections::count` over the one `units_stage::derive`), from the rows the chat's feed published: no
/// filesystem or process read, so the column's status strip reads them on any tab. `None` until the feed
/// publishes, never a false zero.
pub(crate) fn pipeline_counts() -> Option<(usize, usize)> {
    let inputs = units_source::published_inputs()?;
    // A pending task with no claimant is not waiting on anything, so it does not count as Waiting.
    let stages = units_stage::derive(&inputs, SystemTime::now())
        .into_iter()
        .filter(|unit| !matches!(unit.stage, units_stage::Stage::Unclaimed))
        .collect();
    let board = Board { stages, ..Board::default() };
    Some((
        units_sections::count(&board, Section::Blocked),
        units_sections::count(&board, Section::ReadyToBatch),
    ))
}

/// Whether the redesign draws the failed mark on this row. A batch row draws none: it names its failed members in
/// its label, and each member row draws its own.
fn draws_fail_mark(node: &Node, state: &str) -> bool {
    state == "fail" && node.kind != Kind::Batch && !is_structure(&node.id)
}

/// Lane rows (`Kind::Lane`) are the pipeline rows the state sections draw, so only they count toward complete, and
/// toward failed in the classic design. The redesign counts every row that draws the failed mark. A worker row is a lane
/// too, so it counts toward `shown` like any other.
fn count_agents(nodes: &[Node], counts: &mut AgentCounts, redesign: bool) {
    for node in nodes {
        let structure = node.kind == Kind::Batch || node.id.contains("/section/");
        let state = node_state(node);
        if node.kind == Kind::Lane && !structure {
            match state {
                "done" => counts.complete += 1,
                "fail" if !redesign => counts.failed += 1,
                _ => {}
            }
        }
        if redesign && draws_fail_mark(node, state) {
            counts.failed += 1;
        }
        if !structure && state == "cancelled" {
            counts.cancelled += 1;
        }
        if !structure && agent_subscribe::is_active(state) {
            counts.shown += 1;
        }
        count_agents(&node.kids, counts, redesign);
    }
}
/// The child marks a row draws: one per child, a batch child one per member. A row with no children draws none, so
/// the meter column exists only when a row on screen has children.
fn child_dots(n: &Node, cap: usize) -> String {
    if n.kids.is_empty() {
        return String::new();
    }
    let order = [
        "fail", "cancelled", "done", "run", "children", "build", "land", "gate", "wait", "retry", "ask", "stale",
    ];
    let mut states: Vec<&str> = Vec::new();
    for kid in n.kids.iter().filter(|kid| !is_group_header(&kid.id)) {
        if kid.kind == Kind::Batch {
            states.extend(kid.kids.iter().map(|member| member.state));
        } else {
            states.push(node_state(kid));
        }
    }
    states.sort_by_key(|s| order.iter().position(|x| x == s).unwrap_or(6));
    let mut out = String::new();
    for s in states.iter().take(cap) {
        out.push_str(glyph(s));
    }
    if states.len() > cap {
        out.push_str(&format!("+{}", states.len() - cap));
    }
    out
}
/// A batch's state is its members' derived state. With `panel.waitingView` off, a Frank unit in `wait` with a running
/// or gating child also shows `run`, since the child is doing the work the Frank unit waits on. Any other row shows its own.
pub(super) fn node_state(n: &Node) -> &'static str {
    if n.kind == Kind::Batch {
        derive_state(&n.kids.iter().map(|x| x.state).collect::<Vec<_>>())
    } else if !crate::ui::config::waiting_view()
        && agent_subscribe::is_waiting(n.state)
        && n.kids.iter().any(|kid| agent_subscribe::is_running(node_state(kid)))
    {
        "run"
    } else {
        n.state
    }
}
/// The state a batch's members add up to. With `panel.waitingView` on, `run` while any member runs, `wait` while
/// any waits. With it off, the old keys (`run`/`children`/`build`/`land` then `gate`) apply. With no unfinished
/// member it is `fail` when every member failed, else `done`, so it never holds its section open.
pub(super) fn derive_state(states: &[&str]) -> &'static str {
    if crate::ui::config::waiting_view() {
        if states.iter().any(|s| *s == "run") {
            return "run";
        }
    } else {
        if states.iter().any(|s| matches!(*s, "run" | "children" | "build" | "land")) {
            return "run";
        }
        if states.contains(&"gate") {
            return "gate";
        }
    }
    if states.iter().any(|s| agent_subscribe::is_waiting(s)) {
        "wait"
    } else if states.iter().all(|s| *s == "fail") {
        "fail"
    } else if states.iter().all(|s| *s == "cancelled") {
        "cancelled"
    } else {
        "done"
    }
}
fn collect_batches(nodes: &[Node], out: &mut Vec<String>) {
    for n in nodes {
        if n.kind == Kind::Batch {
            out.push(n.id.clone());
        }
        collect_batches(&n.kids, out);
    }
}
fn expanded_id(id: &str, set: &BTreeSet<String>) -> bool {
    if set.contains(&format!("!{}", id)) {
        false
    } else {
        set.contains(id)
    }
}
// Per grapheme, as clip_tree_line paints them: ratatui drops control characters there, and a whole-string
// CellWidth casts its sum to u16.
fn span_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .flat_map(|span| span.styled_graphemes(Style::default()))
        .map(|grapheme| usize::from(grapheme.symbol.cell_width()))
        .sum()
}

/// Folds or opens row `n`: an open row closes (`!id`), a closed one opens (`id`). Enter, Space, `l`, Right and a click on a
/// row with kids all fold it this way; a caller with a chat view opens a chat or lane row on Enter before calling this,
/// and a standalone `frank --tab` installs none and folds every row with kids.
fn toggle_fold(st: &mut State, n: &Node) {
    if expanded(n, st) {
        st.expanded.remove(&n.id);
        st.expanded.insert(format!("!{}", n.id));
    } else {
        st.expanded.remove(&format!("!{}", n.id));
        st.expanded.insert(n.id.clone());
        select_first_worker(st, n);
    }
}

/// Puts the highlight on the first worker of `n` when `n` is a batch being opened: its workers take its row's place.
fn select_first_worker(st: &mut State, n: &Node) {
    if n.kind == Kind::Batch && let Some(first) = n.kids.first() {
        st.selected_id = first.id.clone();
    }
}

/// Folds the open batch row `id` sits in back to its one row and highlights that row. False when `id` sits in none.
fn close_batch_of(st: &mut State, roots: &[Node], id: &str) -> bool {
    let Some(batch) = ancestors_of(roots, id).and_then(|mut path| path.pop()).filter(|above| above.starts_with("batch/")) else {
        return false;
    };
    st.expanded.remove(&batch);
    st.expanded.insert(format!("!{batch}"));
    st.selected_id = batch;
    true
}

pub fn handle_key(key: KeyCode) -> bool {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(roots) = visible_roots(&st) else {
            return false;
        };
        let keys = tab_project_colour_keys();
        let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let mut flat: Flat = Vec::new(); flatten(&roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
        if flat.is_empty() {
            return false;
        }
        // Recover the selection by lane identity first: a key can arrive
        // between renders, when a refreshed snapshot has shifted the row the
        // index still names. Then resolve the key against that row.
        restore_selection(&flat, &mut st);
        let mut folded = false;
        match key {
            KeyCode::Char('j') | KeyCode::Down => {
                st.selected = (st.selected + 1).min(flat.len() - 1)
            }
            KeyCode::Char('k') | KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::PageDown => st.selected = st.selected.saturating_add(10).min(flat.len() - 1),
            KeyCode::PageUp => st.selected = st.selected.saturating_sub(10),
            KeyCode::Home => st.selected = 0,
            KeyCode::End => st.selected = flat.len() - 1,
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('l') | KeyCode::Right
                if !flat[st.selected].0.kids.is_empty() =>
            {
                let n = &flat[st.selected].0;
                toggle_fold(&mut st, n);
                folded = true;
            }
            KeyCode::Char('h') | KeyCode::Left => {
                let n = &flat[st.selected].0;
                if !n.kids.is_empty() && expanded(n, &st) {
                    st.expanded.remove(&n.id);
                    st.expanded.insert(format!("!{}", n.id));
                    folded = true;
                } else if close_batch_of(&mut st, &roots, &n.id) {
                    folded = true;
                } else if st.selected > 0 {
                    st.selected -= 1;
                }
            }
            KeyCode::Char('z') => {
                // Fold (or stop folding) every settled section, then lay out again for the resync below.
                st.fold_settled = !st.fold_settled;
                let Some(view_roots) = visible_roots(&st) else {
                    return true;
                };
                flat.clear();
                let keys = tab_project_colour_keys();
                let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
                flatten(&view_roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
                if flat.is_empty() {
                    st.selected = 0;
                    st.selected_id.clear();
                    return true;
                }
                restore_selection(&flat, &mut st);
            }
            KeyCode::Char('a') => {
                // Lift (or stop lifting) the active rows, then lay out its rows again for the resync.
                st.lift_active = !st.lift_active;
                let Some(view_roots) = visible_roots(&st) else {
                    return true;
                };
                flat.clear();
                let keys = tab_project_colour_keys();
                let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
                flatten(&view_roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
                if flat.is_empty() {
                    st.selected = 0;
                    st.selected_id.clear();
                    return true;
                }
                restore_selection(&flat, &mut st);
            }
            KeyCode::Char('e') => {
                let mut batches = Vec::new();
                collect_batches(&roots, &mut batches);
                let target = !batches.iter().all(|id| expanded_id(id, &st.expanded));
                if target {
                    let n = &flat[st.selected].0;
                    select_first_worker(&mut st, n);
                }
                for id in batches {
                    if target {
                        st.expanded.remove(&format!("!{}", id));
                        st.expanded.insert(id);
                    } else {
                        st.expanded.remove(&id);
                        st.expanded.insert(format!("!{}", id));
                    }
                }
                folded = true;
            }
            _ => return false,
        }
        if folded {
            // A batch's one row and its workers' rows replace each other, so lay the rows out again and find the highlight.
            flat.clear();
            flatten(&roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
            restore_selection(&flat, &mut st);
        }
        // Navigation and a fold can move `selected`. Re-sync the identity so
        // the next render's `restore_selection` keeps the row the user
        // actually landed on instead of snapping back.
        let up = matches!(key, KeyCode::Char('k' | 'h' | 'g') | KeyCode::Up | KeyCode::Left | KeyCode::PageUp | KeyCode::Home);
        st.selected = settle_on_row(&flat, st.selected.min(flat.len() - 1), up);
        st.selected_id = flat[st.selected].0.id.clone();
        true
    })
}
/// Move the selected agent by one row per panel wheel turn.
pub fn handle_wheel(up: bool) -> bool {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(roots) = visible_roots(&st) else {
            return false;
        };
        let keys = tab_project_colour_keys();
        let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let mut flat: Flat = Vec::new(); flatten(&roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
        if flat.is_empty() {
            return false;
        }
        restore_selection(&flat, &mut st);
        st.selected = if up {
            st.selected.saturating_sub(1)
        } else {
            st.selected.saturating_add(1).min(flat.len() - 1)
        };
        st.selected = settle_on_row(&flat, st.selected, up);
        st.selected_id = flat[st.selected].0.id.clone();
        true
    })
}

/// The id Enter or a click opens for `node`: a chat row's own session when it has one, else a lane's own id.
fn open_target(node: &Node) -> Option<String> {
    // A batch is a synthetic `batch/` id: it names no lane.
    if node.kind == Kind::Batch {
        return None;
    }
    if let Some(chat) = &node.chat && !chat.session.is_empty() {
        return Some(chat.session.clone());
    }
    (!is_structure(&node.id)).then(|| node.id.clone())
}

/// The lane id of the row the Agents tab highlights, when that row is an agent: a lane, a worker or a standing chat.
/// A batch, a section or a root heading names no lane, so it reads as None. Lane ids never carry a
/// `/`; batch, section and root ids always do, which is how they are told apart here.
pub fn selected_agent_lane() -> Option<String> {
    cursor_node().and_then(|node| open_target(&node))
}

/// The lane under the cursor and whether it is still live: doing work, or waiting. None on a batch or a heading.
pub(super) fn cursor_lane_live() -> Option<(String, bool)> {
    let node = cursor_node().filter(|node| node.kind != Kind::Batch)?;
    let id = open_target(&node)?;
    // A standing chat's row is always openable, quiet or not: Enter opens its chat.
    let live = node.chat.is_some() || agent_subscribe::is_running(node.state) || agent_subscribe::is_waiting(node.state);
    Some((id, live))
}

/// The row under the cursor, found by its id first, since a new snapshot can shift the rows.
fn cursor_node() -> Option<Node> {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let roots = visible_roots(&st)?;
        let keys = tab_project_colour_keys();
        let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let mut flat: Flat = Vec::new();
        flatten(&roots, &st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
        if flat.is_empty() {
            return None;
        }
        restore_selection(&flat, &mut st);
        Some(flat.swap_remove(st.selected).0)
    })
}

pub(super) fn jump_to_end(last: bool) -> bool { super::agents_nav::jump_to_end(last) }

/// A paint that draws no tree (a lane view takes its place) forgets the rows the last tree paint mapped, so no row
/// stays clickable from it.
pub(crate) fn forget_rows() {
    STATE.with(|cell| cell.borrow_mut().hit_room = 0);
}

/// The agent lane painted on screen `row`, when that row is a lane or worker. Selects it. On the two connector cells
/// (`├─`, `└─`) of an open batch's worker, `column` folds the batch instead and highlights its one row.
pub fn click_row(column: u16, row: u16) -> Option<String> {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if row < st.hit_top || usize::from(row - st.hit_top) >= st.hit_room {
            return None;
        }
        let line = usize::from(row - st.hit_top);
        // Walk the entries the last paint drew, each as many lines as that paint gave it.
        let mut top = 0;
        let (index, id, first_line) = st.hit_rows.iter().find_map(|(index, id, lines)| {
            let start = top;
            top += lines;
            (line < top).then(|| (*index, id.clone(), line == start))
        })?;
        // A playbook header is never selected: a click on one leaves the selection where it was.
        if is_group_header(&id) {
            return None;
        }
        st.selected = index;
        st.selected_id = id.clone();
        // The connector follows the row's guide segments, on the entry's first line.
        let on_connector = first_line && st.prepared.as_ref().and_then(|prepared| prepared.flat.get(index)).is_some_and(|row| {
            let start = usize::from(st.hit_left) + row.segments.iter().map(|(text, _)| kit::cell_width(text)).sum::<usize>();
            (start..start + 2).contains(&usize::from(column))
        });
        if on_connector && let Some(roots) = visible_roots(&st) && close_batch_of(&mut st, &roots, &id) {
            return None;
        }
        match painted_row(&st, &id) {
            // A row with a caret folds on a click, as Space, `l` and Right do, and opens no lane: a standing chat, a root or section
            // heading, or a batch. A lane or worker with kids still opens.
            Some(node)
                if !node.kids.is_empty() && (node.chat.is_some() || node.kind == Kind::Batch || is_structure(&node.id)) =>
            {
                toggle_fold(&mut st, &node);
                None
            }
            Some(node) => open_target(&node),
            None => (!is_structure(&id) && !id.starts_with("batch/")).then_some(id),
        }
    })
}

// Whether the last `select_agent_lane` refused because the tab's view hides the lane. The chat reads
// it right after the call to say one line naming `panel.agentsActiveOnly`; an id the tree does not
// hold at all is not a refusal. One cell beside `STATE`: the same thread reads what it wrote.
thread_local! {
    static REFUSED_HIDDEN: Cell<bool> = const { Cell::new(false) };
}

fn set_refused_hidden(refused: bool) {
    REFUSED_HIDDEN.with(|cell| cell.set(refused));
}

/// True when the last `select_agent_lane` refused because the tab's view hides the lane: the chat
/// says one line naming `panel.agentsActiveOnly` instead of letting the enter flip the column.
pub fn select_refused_hidden() -> bool {
    REFUSED_HIDDEN.with(Cell::get)
}

/// Selects agent lane `id` the way `click_row` selects a painted row, so `selected_agent_lane` reads it. Says
/// whether the lane is in the full tree. The lane's collapsed ancestors open so its row paints; a row the view
/// hides (a settled child under the Active view) is refused — the column keeps the view `panel.agentsActiveOnly`
/// names, or the one alt+s chose, and `select_refused_hidden` reports the refusal so the chat can name the
/// setting. The view is never latched here: it is derived from the setting on every paint.
pub fn select_agent_lane(id: &str) -> bool {
    set_refused_hidden(false);
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(all) = tab_nodes() else {
            return false;
        };
        // `id` is a lane's id or a standing chat's session; the row it names is the one whose id the tree keeps.
        let Some(node_id) = node_id_of(&all, id) else {
            return false;
        };
        let Some(path) = ancestors_of(&all, &node_id) else {
            return false;
        };
        for ancestor in path {
            st.expanded.remove(&format!("!{ancestor}"));
            st.expanded.insert(ancestor);
        }
        let Some(index) = flat_index(&st, &visible(&st, all.clone()), &node_id) else {
            set_refused_hidden(true);
            return false;
        };
        st.selected = index;
        st.selected_id = node_id;
        true
    })
}

/// The id of the row `id` names in `nodes`: the row's own id, or the id of the standing chat whose session is `id`.
/// None when no row names it.
fn node_id_of(nodes: &[Node], id: &str) -> Option<String> {
    nodes.iter().find_map(|node| {
        if node.id == id || node.chat.as_ref().is_some_and(|chat| chat.session == id) {
            return Some(node.id.clone());
        }
        node_id_of(&node.kids, id)
    })
}

/// The painted index of lane `id` in `nodes` under the current expansion; None when it is not painted.
fn flat_index(st: &State, nodes: &[Node], id: &str) -> Option<usize> {
    let keys = tab_project_colour_keys();
    let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    let mut flat: Flat = Vec::new(); flatten(nodes, st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
    flat.iter().position(|entry| entry.0.id == id)
}

/// The row `id` names in the visible tree under the current expansion, as a copy; None when it is not painted.
fn painted_row(st: &State, id: &str) -> Option<Node> {
    let roots = visible_roots(st)?;
    let keys = tab_project_colour_keys();
    let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    let mut flat: Flat = Vec::new();
    flatten(&roots, st, &mut flat, 0, true, Vec::new(), false, GUIDE_GREY, None, &listed);
    flat.into_iter().map(|entry| entry.0).find(|node| node.id == id)
}

/// The ids above node `id` in `nodes`, outermost first; None when `id` is not in `nodes`.
fn ancestors_of(nodes: &[Node], id: &str) -> Option<Vec<String>> {
    nodes.iter().find_map(|node| {
        if node.id == id {
            return Some(Vec::new());
        }
        let mut path = ancestors_of(&node.kids, id)?;
        path.insert(0, node.id.clone());
        Some(path)
    })
}
