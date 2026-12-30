//! The Models tab: every catalog row with its provider, window and token total, the `HOME` marker
//! on the model a new session starts on, and the `modelRoles` table under it. Lifts old Frank
//! `ui/tabs/models.rs`, cut to the catalog v2 keeps in `frank_ai::catalog`, which the tab never
//! copies: the rows arrive in the panel document from `Runtime::catalog_models`.

use frank_settings::panel::PanelTab;
use frank_fmt::token_format::{TokenFormat, format_tokens};
use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::{ModelRowView, ModelsInfo};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::*;

pub mod role_layers;
pub mod roles_edit_table;
pub mod roles_order;
pub mod roles_view;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Models.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_models.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        tokens,
        ..
    } = *source;
    let tokens = &tokens;
    let Some(models) = document.models.as_ref() else {
        return empty_rows(look, &look.theme.panel_empty);
    };
    let mut editor = roles_edit_table::editor();
    editor.settle(models.roles.len() + models.files.len());
    let mut rows = model_rows(models, look, tokens);
    if !models.roles.is_empty() || !models.files.is_empty() {
        rows.push(Line::default());
        rows.extend(roles_view::rows(models, look, &editor));
    }
    rows
}

/// The body row the editor's cursor draws on, so the panel can scroll it into view. The rows run: the
/// catalog header and its models, a blank line, the role table's header, the `modelRoles` rows,
/// then with file rows a blank line, their header and the file rows.
pub fn cursor_row(models: &ModelsInfo, cursor: usize) -> usize {
    let roles_start = models.models.len() + 3;
    match cursor.checked_sub(models.roles.len()) {
        None => roles_start + cursor,
        Some(file) => roles_start + models.roles.len() + 2 + file,
    }
}

/// The header and one row per catalog model, in catalog order: the home marker, the provider, the
/// model, its window and, when `panel.modelsShowUsage` is on, its token total. An unknown window or
/// total is drawn as an empty cell, never as a zero.
fn model_rows(
    models: &ModelsInfo,
    look: &PanelLook,
    tokens: &TokenFormat<'_>,
) -> Vec<Line<'static>> {
    let columns = roles_edit_table::COLUMNS;
    let mut rows = vec![header(look, models.show_usage)];
    for row in &models.models {
        let style = Style::default().fg(Color::Indexed(look.theme.panel_body));
        let mut spans = vec![
            Span::styled(
                if row.home {
                    roles_edit_table::cell(
                        &look.theme.panel_home_marker,
                        roles_edit_table::MARKER_COLUMN,
                    )
                } else {
                    " ".repeat(roles_edit_table::MARKER_COLUMN)
                },
                Style::default().fg(Color::Indexed(look.theme.panel_title)),
            ),
            Span::raw(" "),
            Span::styled(
                roles_edit_table::cell(&row.provider, columns.provider),
                Style::default().fg(Color::Indexed(look.theme.panel_value)),
            ),
            Span::raw(" "),
            Span::styled(
                roles_edit_table::cell(&model_text(row), columns.model),
                style,
            ),
            Span::raw(" "),
            Span::styled(
                roles_edit_table::number(
                    &row.window_tokens
                        .map_or_else(String::new, |value| format_tokens(value, tokens)),
                    columns.window,
                ),
                Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
            ),
        ];
        if models.show_usage {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                roles_edit_table::number(
                    &row.usage_tokens
                        .map_or_else(String::new, |value| format_tokens(value, tokens)),
                    columns.usage,
                ),
                Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
            ));
        }
        rows.push(Line::from(spans));
    }
    rows
}

/// The model column's text: the id, and the display name after it when the two differ.
fn model_text(row: &ModelRowView) -> String {
    match &row.name {
        Some(name) => format!("{} ({name})", row.id),
        None => row.id.clone(),
    }
}

fn header(look: &PanelLook, show_usage: bool) -> Line<'static> {
    let columns = roles_edit_table::COLUMNS;
    let bold = Style::default()
        .fg(Color::Indexed(look.theme.panel_title))
        .add_modifier(look.column_header_style);
    let mut spans = vec![
        Span::styled(
            " ".repeat(roles_edit_table::MARKER_COLUMN),
            Style::default(),
        ),
        Span::raw(" "),
        Span::styled(
            roles_edit_table::cell(&look.theme.panel_column_provider, columns.provider),
            bold,
        ),
        Span::raw(" "),
        Span::styled(
            roles_edit_table::cell(&look.theme.panel_column_model, columns.model),
            bold,
        ),
        Span::raw(" "),
        Span::styled(
            roles_edit_table::number(&look.theme.panel_column_window, columns.window),
            bold,
        ),
    ];
    if show_usage {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            roles_edit_table::number(&look.theme.panel_column_usage, columns.usage),
            bold,
        ));
    }
    Line::from(spans)
}
