//! The detail strip under the selected node: an agent's facts, or a role's running count.

use frank_tui_chat::chat::PanelLook;
use ratatui::style::{Color, Style};
use ratatui::text::Line;

use super::roots::Group;
use super::subscribe::Selected;
use super::{duration_or_dash, model_or_dash, state_word};
use crate::panel_row;

pub fn strip(look: &PanelLook, selected: Selected<'_>, groups: &[Group<'_>]) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(
        look.theme.panel_agent_detail.clone(),
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )];
    match selected {
        Selected::Role(role) => {
            let (running, total) = groups
                .iter()
                .find(|group| group.role == role)
                .map_or((0, 0), |group| (group.running(), group.agents.len()));
            lines.push(panel_row(look, &look.theme.panel_label_role, role));
            lines.push(panel_row(
                look,
                &look.theme.panel_label_state,
                &format!("{running}/{total} running"),
            ));
        }
        Selected::Agent(agent) => {
            let named = match (agent.label.as_deref(), agent.lane.as_deref()) {
                (Some(label), Some(lane)) => format!("{label} ({lane})"),
                (Some(label), None) => label.to_owned(),
                (None, Some(lane)) => format!("{} ({lane})", agent.id),
                (None, None) => agent.id.clone(),
            };
            lines.push(panel_row(look, &look.theme.panel_label_name, &named));
            lines.push(panel_row(look, &look.theme.panel_label_role, &agent.role));
            lines.push(panel_row(
                look,
                &look.theme.panel_label_state,
                state_word(agent.state),
            ));
            lines.push(panel_row(
                look,
                &look.theme.panel_label_model,
                model_or_dash(agent),
            ));
            lines.push(panel_row(
                look,
                &look.theme.panel_label_last_event,
                agent.last_event.as_deref().unwrap_or("-"),
            ));
            lines.push(panel_row(
                look,
                &look.theme.panel_label_duration,
                &duration_or_dash(agent),
            ));
            lines.push(panel_row(
                look,
                &look.theme.panel_label_parent,
                agent.parent.as_deref().unwrap_or("-"),
            ));
        }
    }
    lines
}
