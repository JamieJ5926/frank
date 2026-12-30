//! The role table: the `modelRoles` keys and the model each resolves to, under the model table, then
//! the rows read from role folders and playbooks. Lifts old Frank `ui/tabs/models_roles_view.rs`,
//! cut to the single Model column Frank v2 has.

use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::{FileRowView, ModelsInfo};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::roles_edit_table::{
    BODY_COLUMNS, Editor, FILE_FALLBACKS_COLUMN, FILE_MODEL_COLUMN, FILE_NAME_COLUMN,
    FILE_THINKING_COLUMN, FILE_WIDTH_COLUMN, ROLE_COLUMN, ROLE_MODEL_COLUMN, catalog_value, cell,
    clip, number, wrap,
};

/// The header, the `modelRoles` rows, then when there are file rows a blank line, their header and
/// one row per file row. The cursor walks the `modelRoles` rows and then the file rows. While an
/// edit is open, the candidate the pick rests on is drawn in the cursor's row. A failed save is
/// drawn last, dim, cause first and wrapped to the panel body so the cause is never cut off.
pub fn rows(models: &ModelsInfo, look: &PanelLook, editor: &Editor) -> Vec<Line<'static>> {
    let mut rows = vec![header(look, editor.editing)];
    for (index, role) in models.roles.iter().enumerate() {
        let cursor = editor.cursor == index;
        let editing = cursor && editor.editing;
        let marker = if cursor { "›" } else { " " };
        let name = cell(&role.role, ROLE_COLUMN);
        let style = if cursor {
            Style::default()
                .fg(Color::Indexed(look.theme.panel_tab_selected))
                .add_modifier(look.selected_row_style)
        } else {
            Style::default().fg(Color::Indexed(look.theme.panel_body))
        };
        let model = match (&role.model, editing) {
            (_, true) => pick_text(models, editor.pick),
            (Some(model), false) => model.clone(),
            (None, false) => String::new(),
        };
        let model_style = if editing {
            Style::default().fg(Color::Indexed(look.theme.panel_tab_selected))
        } else if role.model.is_some() && resolved(&model, models) {
            Style::default().fg(Color::Indexed(look.theme.panel_value))
        } else {
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim))
        };
        let spans = vec![
            Span::styled(format!("{marker} "), style),
            Span::styled(name, style),
            Span::raw(" "),
            Span::styled(cell(&model, ROLE_MODEL_COLUMN), model_style),
        ];
        rows.push(Line::from(spans));
    }
    if !models.files.is_empty() {
        rows.push(Line::default());
        rows.push(file_header(look));
        let first = models.roles.len();
        for (index, row) in models.files.iter().enumerate() {
            let cursor = editor.cursor == first + index;
            rows.push(file_row(models, look, row, editor, cursor));
        }
    }
    if let Some(error) = &editor.error {
        rows.extend(error_rows(error, look));
    }
    rows
}

/// A failed save's text as wrapped rows, the cause ahead of what could not be done. The loader
/// words a failure `<what>: <cause>`, so the last `: ` splits them.
fn error_rows(error: &str, look: &PanelLook) -> Vec<Line<'static>> {
    let ordered = match error.rsplit_once(": ") {
        Some((what, cause)) => format!("{cause}: {what}"),
        None => error.to_owned(),
    };
    wrap(&ordered, BODY_COLUMNS)
        .into_iter()
        .map(|row| {
            Line::from(Span::styled(
                row,
                Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
            ))
        })
        .collect()
}

/// The role table's heading row, drawn in the title colour like the model table's. While an edit is
/// open it also carries the edit's key hint, which the role row no longer has room for.
fn header(look: &PanelLook, editing: bool) -> Line<'static> {
    let mut spans = vec![
        Span::styled("  ", Style::default()),
        Span::styled(
            cell(&look.theme.panel_column_role, ROLE_COLUMN),
            Style::default()
                .fg(Color::Indexed(look.theme.panel_title))
                .add_modifier(look.column_header_style),
        ),
        Span::raw(" "),
        Span::styled(
            clip(&look.theme.panel_column_model, ROLE_MODEL_COLUMN),
            Style::default()
                .fg(Color::Indexed(look.theme.panel_title))
                .add_modifier(look.column_header_style),
        ),
    ];
    if editing {
        spans.push(Span::styled(
            "  ⏎ save · esc cancel",
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ));
    }
    Line::from(spans)
}

/// The file rows' heading: name, model, fallbacks, thinking and width.
fn file_header(look: &PanelLook) -> Line<'static> {
    let style = Style::default()
        .fg(Color::Indexed(look.theme.panel_title))
        .add_modifier(look.column_header_style);
    Line::from(vec![
        Span::styled("  ", Style::default()),
        Span::styled(cell(&look.theme.panel_column_role, FILE_NAME_COLUMN), style),
        Span::raw(" "),
        Span::styled(
            cell(&look.theme.panel_column_model, FILE_MODEL_COLUMN),
            style,
        ),
        Span::raw(" "),
        Span::styled(
            cell(&look.theme.panel_column_fallbacks, FILE_FALLBACKS_COLUMN),
            style,
        ),
        Span::raw(" "),
        Span::styled(
            cell(&look.theme.panel_column_thinking, FILE_THINKING_COLUMN),
            style,
        ),
        Span::raw(" "),
        Span::styled(
            number(&look.theme.panel_column_width, FILE_WIDTH_COLUMN),
            style,
        ),
    ])
}

/// One file row. Its model is the value that wins, and the file that owns it is what an edit
/// writes, so the owner is not drawn. A row no file gives a model shows the inherit text, dim.
fn file_row(
    models: &ModelsInfo,
    look: &PanelLook,
    row: &FileRowView,
    editor: &Editor,
    cursor: bool,
) -> Line<'static> {
    let editing = cursor && editor.editing;
    let marker = if cursor { "›" } else { " " };
    let style = if cursor {
        Style::default()
            .fg(Color::Indexed(look.theme.panel_tab_selected))
            .add_modifier(look.selected_row_style)
    } else {
        Style::default().fg(Color::Indexed(look.theme.panel_body))
    };
    let value = row.model.as_ref().map(|held| held.value.as_str());
    let model = if editing {
        pick_text(models, editor.pick)
    } else {
        value
            .unwrap_or(&look.theme.panel_model_inherited)
            .to_owned()
    };
    let model_style = if editing {
        Style::default().fg(Color::Indexed(look.theme.panel_tab_selected))
    } else if value.is_some_and(|value| resolved(value, models)) {
        Style::default().fg(Color::Indexed(look.theme.panel_value))
    } else {
        Style::default().fg(Color::Indexed(look.theme.panel_tab_dim))
    };
    let fallbacks = row.fallbacks.join(", ");
    let width = row
        .width
        .map_or_else(String::new, |width| width.to_string());
    let mut spans = vec![
        Span::styled(format!("{marker} "), style),
        Span::styled(cell(&row.name, FILE_NAME_COLUMN), style),
        Span::raw(" "),
        Span::styled(cell(&model, FILE_MODEL_COLUMN), model_style),
        Span::raw(" "),
        Span::styled(cell(&fallbacks, FILE_FALLBACKS_COLUMN), style),
        Span::raw(" "),
    ];
    spans.push(thinking_strip(row.thinking.as_deref(), look));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(number(&width, FILE_WIDTH_COLUMN), style));
    Line::from(spans)
}

/// The thinking strip's cell: the row's `current` level drawn selected, or an empty cell dim when
/// the row holds no level. All seven level names joined need 37 cells, too wide for the 44-cell
/// file row beside its other columns, so the strip shows only the current level.
fn thinking_strip(current: Option<&str>, look: &PanelLook) -> Span<'static> {
    let style = if current.is_some() {
        Style::default()
            .fg(Color::Indexed(look.theme.panel_tab_selected))
            .add_modifier(look.selected_row_style)
    } else {
        Style::default().fg(Color::Indexed(look.theme.panel_tab_dim))
    };
    Span::styled(cell(current.unwrap_or_default(), FILE_THINKING_COLUMN), style)
}

/// The catalog row the pick sits on, as `provider/id`, or an empty cell with no catalog.
fn pick_text(models: &ModelsInfo, pick: usize) -> String {
    models
        .models
        .get(pick)
        .map(catalog_value)
        .unwrap_or_default()
}

/// Whether `model` names a catalog row, the same rule `role_layers::resolves` applies to settings.
fn resolved(model: &str, models: &ModelsInfo) -> bool {
    match model.split_once('/') {
        Some((provider, id)) => models
            .models
            .iter()
            .any(|row| row.provider == provider && row.id == id),
        None => models.models.iter().any(|row| row.id == model),
    }
}
