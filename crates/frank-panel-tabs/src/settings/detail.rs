//! The Settings tab's detail block: the selected key's id, then its value, the layer that set it
//! and the registry default, so a key that reads differently from its default names the file that
//! changed it; then when a change applies, and what the key does.

use frank_tui::utils::{truncate_plain, wrap_text_with_ansi};
use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::SettingView;
use ratatui::style::{Color, Style};
use ratatui::text::Line;

/// The most rows the description takes. Its rows come from the body's height, and every key gets the same
/// count, so the key list starts on the same line for every selected key and moving the cursor never shifts it.
const DOC_MAX_ROWS: usize = 8;

/// The detail block for `view`, or the no-match line when the filter leaves no key. While `editing`
/// is `Some`, the value row shows the open edit's value instead of the saved one. The description
/// wraps to `width` and takes its rows from `height`.
pub fn lines(
    look: &PanelLook,
    view: Option<&SettingView>,
    editing: Option<String>,
    width: usize,
    height: u16,
) -> Vec<Line<'static>> {
    let Some(view) = view else {
        return vec![Line::styled(
            look.theme.panel_settings_no_match.clone(),
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        )];
    };
    let value = editing.unwrap_or_else(|| super::shown(look, &view.value).to_owned());
    let mut out = vec![
        Line::styled(
            view.id.clone(),
            Style::default()
                .fg(Color::Indexed(look.theme.panel_value))
                .add_modifier(look.settings_id_style),
        ),
        super::panel_row(look, &look.theme.panel_label_value, &value),
        super::panel_row(look, &look.theme.panel_label_source, &view.source.label()),
        super::panel_row(
            look,
            &look.theme.panel_label_default,
            super::shown(look, &view.default),
        ),
        super::panel_row(look, "applies", applies(view.applies.as_deref())),
    ];
    out.extend(doc_rows(
        look,
        view.doc.as_deref().unwrap_or_default(),
        width,
        height,
    ));
    out
}

/// When a change takes effect, from the listing's word for it. A word this build does not know, from
/// a newer daemon, prints as it came.
fn applies(word: Option<&str>) -> &str {
    match word {
        None => "now",
        Some("new agent") => "to new sessions",
        Some("next start") => "after a restart",
        Some(word) => word,
    }
}

/// `doc` wrapped to `width` in a sixth of `height` rows, at least one and at most [`DOC_MAX_ROWS`]: a longer
/// one ends in `…`, a shorter one is padded with blank rows.
fn doc_rows(look: &PanelLook, doc: &str, width: usize, height: u16) -> Vec<Line<'static>> {
    let count = usize::from(height / 6).clamp(1, DOC_MAX_ROWS);
    let width = width.max(1);
    let mut rows = wrap_text_with_ansi(doc, width);
    if rows.len() > count {
        rows.truncate(count);
        if let Some(last) = rows.last_mut() {
            *last = truncate_plain(&format!("{last}…"), width, "…");
        }
    }
    rows.resize(count, String::new());
    let style = Style::default().fg(Color::Indexed(look.theme.panel_body));
    rows.into_iter()
        .map(|row| Line::styled(row, style))
        .collect()
}
