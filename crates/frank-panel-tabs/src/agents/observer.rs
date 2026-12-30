//! The observer strip under a selected agent: its model, state, elapsed time, last event, and, when
//! its role has a loaded manifest, the parts that role loaded with their totals and diagnostics.

use frank_tui_chat::chat::PanelLook;
use frank_types::loader::{LoadedManifest, LoadedPart};
use frank_panel_wire::AgentInfo;
use ratatui::style::{Color, Style};
use ratatui::text::Line;

use super::{duration_or_dash, model_or_dash, state_word};
use crate::panel_row;

pub fn strip(look: &PanelLook, agent: &AgentInfo) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::styled(
            look.theme.panel_agent_observer.clone(),
            Style::default().fg(Color::Indexed(look.theme.panel_title)),
        ),
        panel_row(look, &look.theme.panel_label_model, model_or_dash(agent)),
        panel_row(look, &look.theme.panel_label_state, state_word(agent.state)),
        panel_row(
            look,
            &look.theme.panel_label_duration,
            &duration_or_dash(agent),
        ),
        panel_row(
            look,
            &look.theme.panel_label_last_event,
            agent.last_event.as_deref().unwrap_or("-"),
        ),
    ];
    if let Some(manifest) = &agent.loaded {
        lines.extend(loaded_lines(look, manifest));
    }
    lines
}

/// The loaded block: a heading, one row per part, the totals row, then the diagnostics. A role that
/// failed to load has no parts, so its diagnostics stand in for the rows and the totals.
fn loaded_lines(look: &PanelLook, manifest: &LoadedManifest) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(
        look.theme.panel_agent_loaded.clone(),
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )];
    if manifest.parts.is_empty() && !manifest.diagnostics.is_empty() {
        lines.extend(
            manifest
                .diagnostics
                .iter()
                .map(|problem| diagnostic_line(look, problem)),
        );
        return lines;
    }
    lines.extend(
        manifest
            .parts
            .iter()
            .map(|part| panel_row(look, &part.name, &part_value(look, part))),
    );
    lines.push(panel_row(
        look,
        &look.theme.panel_label_total,
        &total_value(look, manifest),
    ));
    lines.extend(
        manifest
            .diagnostics
            .iter()
            .map(|problem| diagnostic_line(look, problem)),
    );
    lines
}

fn diagnostic_line(look: &PanelLook, problem: &str) -> Line<'static> {
    Line::styled(
        problem.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_body)),
    )
}

fn part_value(look: &PanelLook, part: &LoadedPart) -> String {
    look.theme
        .panel_loaded_value
        .replace("{bytes}", &part.bytes.to_string())
        .replace("{tokens}", &tokens_or_dash(part.tokens))
        .replace("{mode}", part.mode.as_str())
        .replace("{source}", &source_column(&part.source))
}

fn total_value(look: &PanelLook, manifest: &LoadedManifest) -> String {
    look.theme
        .panel_loaded_total
        .replace("{bytes}", &manifest.totals.bytes.to_string())
        .replace("{tokens}", &tokens_or_dash(manifest.totals.tokens))
}

fn tokens_or_dash(tokens: Option<usize>) -> String {
    tokens.map_or_else(|| "-".to_owned(), |tokens| tokens.to_string())
}

/// A source longer than 50 characters keeps its last 47 behind `...`, so the file name that tells
/// the parts apart stays visible. Mirrors `source_column` in `frank-commands`' `role_show`, which this
/// crate cannot reach.
fn source_column(source: &str) -> String {
    let count = source.chars().count();
    if count <= 50 {
        return source.to_owned();
    }
    let tail: String = source.chars().skip(count - 47).collect();
    format!("...{tail}")
}
