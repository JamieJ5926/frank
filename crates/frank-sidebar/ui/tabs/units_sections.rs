//! Units board body and the Todos summary, both drawn from the cached `Board`.
//! The renderer matches no `Stage` variant: it reads `kind()`, `info()` and `detail()`.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::units_devices::{self, HostLine};
use super::units_source;
use super::units_stage::{self, SECTIONS, Section, Stage, UnitStatus, info};
use crate::ui::kit::cell_width;

/// The mockup's mute colour, for the Units body's unit status.
const STATUS_MUTE: Color = Color::Rgb(138, 138, 138);

/// One refresh of the Units board. `taken_at` stays at the epoch until the first build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Board {
    pub stages: Vec<UnitStatus>,
    pub hosts: Vec<HostLine>,
    pub taken_at: SystemTime,
    /// Store rows skipped as malformed by the last load; shown in the header even when zero.
    pub malformed: usize,
    /// Config read failure from the last load (missing or invalid paths.toml key); shown in the header.
    pub config_error: Option<String>,
    /// The units load failed on the last refresh. A device-table note is not a load failure.
    pub load_error: Option<String>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            stages: Vec::new(),
            hosts: Vec::new(),
            taken_at: UNIX_EPOCH,
            malformed: 0,
            config_error: None,
            load_error: None,
        }
    }
}

impl Board {
    fn is_pending(&self) -> bool {
        self.taken_at == UNIX_EPOCH
    }
}

/// The ref a head's UI diff is read against, set by the host from its settings.
static TRUNK: Mutex<Option<String>> = Mutex::new(None);

/// Sets the trunk `build_board` diffs a head against. The host calls it with its configured trunk ref.
pub fn set_trunk(trunk: String) {
    *TRUNK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(trunk);
}

/// Load the store, derive the stages and read the gate hosts. The trunk a head's UI diff is read
/// against is the one the host set (`set_trunk`). Background thread only.
pub fn build_board(store: &Path, now: SystemTime) -> Board {
    let trunk = TRUNK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let trunk = trunk.ok_or_else(|| "no trunk ref set by the host".to_owned());
    let (inputs, config_error) = match trunk.and_then(|trunk| units_source::load(store, &trunk)) {
        Ok(inputs) => (inputs, None),
        Err(error) => (units_source::StageInputs::default(), Some(error)),
    };
    let stages = units_stage::derive(&inputs, now);
    let (hosts, host_error) = match units_devices::load_hosts(&inputs) {
        Ok(hosts) => (hosts, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    Board {
        stages,
        hosts,
        taken_at: now,
        malformed: inputs.malformed,
        load_error: config_error.clone(),
        config_error: config_error.or(host_error),
    }
}

pub(crate) fn count(board: &Board, section: Section) -> usize {
    board
        .stages
        .iter()
        .filter(|status| info(status.stage.kind()).section == section)
        .count()
}

fn short_sha(head: Option<&str>) -> String {
    head.map_or_else(
        || "-".to_owned(),
        |head| head.chars().take(12).collect::<String>(),
    )
}

/// The `kit::state_dot` key for a stage, so a unit's glyph matches the Agents tab's.
fn state_key(stage: &Stage) -> &'static str {
    match stage {
        Stage::Queued => "queue",
        Stage::Running | Stage::Framing | Stage::Reviewing => "run",
        Stage::Waiting { .. } | Stage::Unclaimed => "wait",
        Stage::Gating { .. } | Stage::Landing { .. } => "gate",
        Stage::Ready | Stage::Landed { .. } => "done",
        Stage::Blocked { .. } | Stage::Dropped => "fail",
    }
}

/// One line per unit on the Units body: state glyph, unit name, head, and the status right-aligned to the column.
/// A landed unit's status is its gate result; any other unit's is its detail, else its label. A board task has
/// no commit: its head column is blank, and a landed one reads done. No land queue place (`land #N`) is drawn:
/// neither the feed nor the store carries one.
/// The unit name's least width in cells. A narrower panel still shows this much and clips at its edge.
const NAME_MIN: usize = 27;

fn unit_row(status: &UnitStatus, width: usize) -> Line<'static> {
    let stage = info(status.stage.kind());
    // A board task's name is `<id> <title>`, and its head is that id, the key its landed record is written
    // under, not a commit.
    let board_task = status.unit.contains(' ');
    let landed = stage.section == Section::LandedToday;
    let text = status
        .gate
        .as_deref()
        .filter(|_| landed)
        .map(str::to_owned)
        .or_else(|| (board_task && landed).then(|| "done".to_owned()))
        .or_else(|| status.stage.detail())
        .unwrap_or_else(|| stage.label.to_owned());
    // The indent, glyph, a space, the name, a space and the 14-cell head come before the status, 19 cells in all.
    // The status takes what the name minimum leaves, and the name takes the rest, so a short status frees room
    // for the title. Every width here is in cells: `kit::clip` pads in cells, so no format width may count characters.
    let shown = crate::ui::kit::clip(&text, width.saturating_sub(19 + NAME_MIN));
    let shown = shown.trim_end();
    let name_width = width.saturating_sub(19 + cell_width(shown)).max(NAME_MIN);
    let head = if board_task { String::new() } else { short_sha(status.head.as_deref()) };
    Line::from(vec![
        Span::raw("  "),
        crate::ui::kit::state_dot(state_key(&status.stage)),
        Span::raw(format!(
            " {} {:<14}",
            crate::ui::kit::clip(&status.unit, name_width),
            head
        )),
        Span::styled(shown.to_owned(), Style::default().fg(STATUS_MUTE)),
    ])
}

/// The Units header: the unit count, the snapshot's age, the malformed rows and any config error, as whole fields
/// fitted to `width` (`kit::fit_fields`): a narrower row drops its trailing fields and ends with `…`.
fn header_line(board: &Board, now: SystemTime, width: usize) -> Line<'static> {
    let units = board.stages.len();
    let snapshot = if board.is_pending() {
        "snapshot pending".to_owned()
    } else {
        let secs = now
            .duration_since(board.taken_at)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        format!("snapshot {secs}s ago")
    };
    let mut fields = vec![format!("Units  {units} units"), snapshot, format!("malformed rows {}", board.malformed)];
    fields.extend(board.config_error.as_deref().map(|error| format!("config: {error}")));
    Line::from(Span::styled(
        crate::ui::kit::fit_fields(&fields, "  ", width),
        Style::default().add_modifier(Modifier::BOLD),
    ))
}

fn section_lines(board: &Board, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for &(section, title) in SECTIONS {
        lines.push(crate::ui::kit::section_header(
            title,
            width,
            &format!("({})", count(board, section)),
        ));
        lines.extend(
            board
                .stages
                .iter()
                .filter(|status| info(status.stage.kind()).section == section)
                .map(|status| unit_row(status, width)),
        );
    }
    lines
}

/// One Units row for the docked Work body, read without drawing. A value the store does not carry is `None`.
pub(crate) struct UnitLine<'a> {
    pub unit: &'a str,
    /// The `kit::state_dot` key of the unit's stage, the one the Units tab's glyph takes.
    pub state: &'static str,
    /// The stage's label, as the Units tab's row names it.
    pub label: &'static str,
    /// Time since the stage began, where the store records its start.
    pub age: Option<Duration>,
    /// The lane that claimed the unit, where the feed names one.
    pub lane: Option<&'a str>,
}

/// The unit rows in the order the Units tab lists them: section by section, in pipeline order. Reads `board`
/// and draws nothing.
pub(crate) fn unit_lines(board: &Board, now: SystemTime) -> Vec<UnitLine<'_>> {
    SECTIONS
        .iter()
        .flat_map(|&(section, _)| {
            board.stages.iter().filter(move |status| info(status.stage.kind()).section == section)
        })
        .map(|status| UnitLine {
            unit: &status.unit,
            state: state_key(&status.stage),
            label: info(status.stage.kind()).label,
            age: status.since.and_then(|since| now.duration_since(since).ok()),
            lane: status.lane.as_deref(),
        })
        .collect()
}

/// Units tab body: the header with snapshot age, device strip, then the pipeline sections. The pipeline counts
/// are the strip's people/flow data.
pub(crate) fn render(f: &mut Frame<'_>, area: Rect, board: &Board) {
    let now = SystemTime::now();
    let strip_rows = u16::try_from(board.hosts.len()).unwrap_or(u16::MAX);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(strip_rows),
        Constraint::Min(0),
    ])
    .split(area);
    f.render_widget(Paragraph::new(header_line(board, now, usize::from(area.width))), parts[0]);
    units_devices::render_strip(f, parts[1], &board.hosts);
    f.render_widget(
        Paragraph::new(section_lines(board, usize::from(area.width))),
        parts[2],
    );
}


