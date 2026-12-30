//! The Agents tab: the daemon's `task` children grouped by role, the selected node's detail strip,
//! and an observer strip for a selected agent.

mod detail;
mod observer;
pub(crate) mod roots;
pub mod subscribe;
mod tree_view;

use frank_settings::panel::PanelTab;
use frank_settings::remote::LOCAL;
use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::{AgentInfo, AgentRequest, PanelState, SubagentState, WhereRuns};
use ratatui::style::{Color, Style};
use ratatui::text::Line;

use crate::{TabDef, TabSource, Title, panel_row};
use std::borrow::Cow;
use subscribe::{AgentsView, Selected};
use tree_view::{Row, visible};

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Agents.id()),
    title: Title::Themed(title),
    rows,
};

/// What a click on a body line lands on. Same shape as the selection, so a click and the cursor agree.
pub type RowTarget<'a> = Selected<'a>;

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_agents.clone()
}

/// The lines the tab draws: the body rows (headings, agents, the count row), then the detail strip of
/// the selected node and, for an agent, its observer strip.
fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        agent_rows,
        views,
        ..
    } = *source;
    let agents = &views.agents;
    let groups = roots::groups(document);
    if groups.is_empty() {
        return vec![Line::styled(
            look.theme.panel_no_agents.clone(),
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        )];
    }
    let mut lines: Vec<Line<'static>> = where_runs(document.where_runs.as_ref())
        .map(|text| {
            Line::styled(
                text,
                Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
            )
        })
        .into_iter()
        .collect();
    lines.extend(
        visible(&groups, agents, agent_rows)
            .into_iter()
            .map(|row| body_line(look, document, row)),
    );
    if let Some(selected) = agents.selected(&groups, agent_rows) {
        lines.extend(detail::strip(look, selected, &groups));
        if let Selected::Agent(agent) = selected {
            lines.extend(observer::strip(look, agent));
        }
    }
    lines
}

fn body_line(look: &PanelLook, document: &PanelState, row: Row<'_>) -> Line<'static> {
    match row {
        Row::Role {
            role,
            running,
            total,
            collapsed,
        } => {
            let mark = if collapsed {
                &look.theme.panel_agent_closed_mark
            } else {
                &look.theme.panel_agent_open_mark
            };
            Line::styled(
                format!("{mark} {role} {running}/{total}"),
                Style::default().fg(Color::Indexed(look.theme.panel_title)),
            )
        }
        Row::Agent(agent) => panel_row(look, &agent_name(agent), &agent_value(document, agent)),
        Row::Hidden(count) => Line::styled(
            look.theme
                .panel_agents_more
                .replace("{count}", &count.to_string()),
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ),
    }
}

/// The agent line a click lands on, for the same `document`, view and cap `rows` draws. `index` is a line
/// of `rows`, so the where-it-runs line counts when it is drawn. The count row and every line past the body
/// (the detail and observer strips) are `None`.
pub fn row_target<'a>(
    document: &'a PanelState,
    view: &AgentsView,
    cap: usize,
    index: usize,
) -> Option<RowTarget<'a>> {
    let body = index.checked_sub(usize::from(has_where_runs(document)))?;
    let groups = roots::groups(document);
    match visible(&groups, view, cap).get(body)? {
        Row::Role { role, .. } => Some(Selected::Role(role)),
        Row::Agent(agent) => Some(Selected::Agent(agent)),
        Row::Hidden(_) => None,
    }
}

/// The cancel the column's highlighted lane asks for. A heading names no lane, so the key falls
/// through. The docked column owns that highlight; the HUD cursor does not.
pub fn cancel_for_lane<'a>(document: &'a PanelState, lane: &str) -> Option<Cancel<'a>> {
    let agent = document
        .agents
        .as_deref()?
        .iter()
        .find(|agent| agent.lane.as_deref() == Some(lane) || agent.id == lane)?;
    let id = row_name(agent);
    Some(match (agent.state, agent.lane.as_deref()) {
        (SubagentState::Running, Some(lane)) => Cancel::Lane { id, lane },
        (SubagentState::Running, None) => Cancel::NoLane { id },
        (state, _) => Cancel::Settled {
            id,
            state: state_word(state),
        },
    })
}

/// What the cancel key does to the node under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cancel<'a> {
    /// A running child on a lane: cancel `lane`. `id` is the name the row shows.
    Lane { id: &'a str, lane: &'a str },
    /// A running child whose lane has not spawned yet, so there is nothing to name.
    NoLane { id: &'a str },
    /// A child that already settled, in the word the row shows.
    Settled { id: &'a str, state: &'static str },
}

/// The name the row shows: the label the spawn gave the agent, falling back to the id.
fn row_name(agent: &AgentInfo) -> &str {
    agent.label.as_deref().unwrap_or(&agent.id)
}

/// The name the body row draws: the glyph the agent's machine has, then the name. No glyph, just the name.
pub fn agent_name(agent: &AgentInfo) -> String {
    match agent.glyph.as_str() {
        "" => row_name(agent).to_owned(),
        glyph => format!("{glyph} {}", row_name(agent)),
    }
}

/// The summary row above the body: the lanes each machine runs and the build steps each ran, drawn
/// from the counts the document carries. `None` when it carries no lane. A machine's glyph, when it
/// has one, draws before its name.
/// Whether the document draws the where-it-runs line, which `rows` starts with on the Agents tab.
pub fn has_where_runs(document: &PanelState) -> bool {
    where_runs(document.where_runs.as_ref()).is_some()
}

pub fn where_runs(runs: Option<&WhereRuns>) -> Option<String> {
    let runs = runs.filter(|runs| !runs.lanes.is_empty())?;
    let lanes: Vec<String> = runs
        .lanes
        .iter()
        .map(|row| format!("{} {}", host_text(&row.glyph, &row.host), row.count))
        .collect();
    let builds: Vec<String> = runs
        .builds
        .iter()
        .map(|row| {
            let host = host_text(&row.glyph, &row.host);
            if row.host == LOCAL {
                let mut entry = format!("{host} {}", row.clippy + row.test + row.other);
                if row.fallback > 0 {
                    entry.push_str(&format!(" (fallback {})", row.fallback));
                }
                entry
            } else {
                let mut entry = format!("{host} clippy {} test {}", row.clippy, row.test);
                if row.other > 0 {
                    entry.push_str(&format!(" other {}", row.other));
                }
                entry
            }
        })
        .collect();
    let builds = if builds.is_empty() {
        "none".to_owned()
    } else {
        builds.join(", ")
    };
    Some(format!(
        "where it runs: lanes {} · builds {builds}",
        lanes.join(", ")
    ))
}

/// The host as the summary names it: its glyph, when it has one, then its name.
fn host_text(glyph: &str, host: &str) -> String {
    if glyph.is_empty() {
        host.to_owned()
    } else {
        format!("{glyph} {host}")
    }
}

/// The wait reason on the agent's lane row, which its activity word reads; the agent's own row carries none.
pub fn wait_reason<'a>(document: &'a PanelState, agent: &AgentInfo) -> Option<&'a str> {
    let lane = agent.lane.as_deref().unwrap_or(&agent.id);
    document
        .lanes
        .as_deref()?
        .iter()
        .find(|row| row.id == lane)?
        .wait_reason
        .as_deref()
}

fn agent_value(document: &PanelState, agent: &AgentInfo) -> String {
    let duration = agent
        .duration_ms
        .map(|ms| format!(" {}", elapsed(ms)))
        .unwrap_or_default();
    let request = agent
        .request
        .as_ref()
        .map(|request| format!(" {}", request_text(request)))
        .unwrap_or_default();
    // A running agent with a lane activity names it. The web panel and `frank status` show the word
    // whatever `panel.waitingView` says.
    let state = agent
        .activity
        .as_ref()
        .filter(|_| agent.state == SubagentState::Running)
        .map_or_else(
            || state_word(agent.state),
            |activity| activity.word(wait_reason(document, agent)),
        );
    format!("{} {state}{duration}{request}", model_or_dash(agent))
}

/// An open model request as the Agents tab words it: how long it has waited, and the bytes sent
/// and received so far. The sidebar's row action reads the same words.
pub fn request_text(request: &AgentRequest) -> String {
    format!(
        "waiting {}, sent {}, rx {}",
        waited(request.waiting_ms),
        size(request.bytes_out),
        size(request.bytes_in)
    )
}

/// How long a model request has waited: seconds under a minute, else minutes and any seconds.
fn waited(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    match secs % 60 {
        0 => format!("{}m", secs / 60),
        rest => format!("{}m {rest}s", secs / 60),
    }
}

/// A byte count as KB or MB: one decimal under ten, whole numbers from ten up.
fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let (value, unit) = if bytes < 1024 * 1024 {
        (bytes as f64 / 1024.0, "KB")
    } else {
        (bytes as f64 / (1024.0 * 1024.0), "MB")
    };
    if value < 10.0 {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}

fn model_or_dash(agent: &AgentInfo) -> &str {
    agent.model.as_deref().unwrap_or("-")
}

pub fn duration_or_dash(agent: &AgentInfo) -> String {
    agent.duration_ms.map_or_else(|| "-".to_owned(), elapsed)
}

fn elapsed(ms: u64) -> String {
    format!("{:.1}s", ms as f64 / 1000.0)
}

pub(crate) fn state_word(state: SubagentState) -> &'static str {
    match state {
        SubagentState::Running => "running",
        SubagentState::Completed => "completed",
        SubagentState::Failed => "failed",
        SubagentState::Cancelled => "cancelled",
    }
}
