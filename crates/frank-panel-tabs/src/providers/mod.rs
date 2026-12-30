//! The Providers tab: the catalog's models under one heading per provider, each over two lines that
//! carry where its key comes from, the url it calls and the wire it speaks. Nothing in the tab reads
//! a key or a credential command's output; the doc's `providers` section holds only the source's
//! name and a failing exit code. A header names the columns. The second line runs source, url, api,
//! so a narrow column cuts the api word and keeps the host and the exit code.
//!
//! Source: old Frank `crates/frank_chat/src/ui/tabs/providers.rs@362917b0` for the table itself.
//! The details come from Frank's own catalog, so no `[providers]` table exists: a provider is a
//! label on its `[[models]]` rows.

use frank_settings::panel::PanelTab;
use frank_tui_chat::chat::PanelLook;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use frank_panel_wire::CredentialInfo;

use super::{Cow, TabDef, TabSource, Title, Tone, empty_rows, tone_colour};

pub mod keys;
pub mod watch;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Providers.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_providers.clone()
}

/// Spaces before the header and each model's credential line. Two cells, so a narrow panel keeps the
/// host in view instead of spending the `HOME` marker's column on every line.
const DETAIL_INDENT: &str = "  ";

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource { document, look, .. } = *source;
    let providers = match document.providers.as_deref() {
        None => return empty_rows(look, &look.theme.panel_providers_unread),
        Some([]) => return empty_rows(look, &look.theme.panel_providers_none),
        Some(providers) => providers,
    };
    let credentials: Vec<String> = providers
        .iter()
        .map(|provider| provider.credential.text())
        .collect();
    let urls: Vec<String> = providers
        .iter()
        .map(|provider| frank_panel_wire::redact_url(&provider.base_url))
        .collect();
    let widest = |cells: &[String], title: &str| {
        cells
            .iter()
            .map(|cell| cell.chars().count())
            .max()
            .unwrap_or(0)
            .max(title.chars().count())
    };
    let credential_cells = widest(&credentials, &look.theme.panel_label_source);
    let url_cells = widest(&urls, &look.theme.panel_label_url);

    let dim = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
    let label = Style::default().fg(Color::Indexed(look.theme.panel_label));
    let value = Style::default().fg(Color::Indexed(look.theme.panel_value));
    let failing = Style::default().fg(Color::Indexed(tone_colour(look, Tone::Fail)));
    let unmarked = " ".repeat(look.theme.panel_home_marker.chars().count());

    let mut rows = vec![
        Line::styled(
            format!(
                "{DETAIL_INDENT}{:<credential_cells$}  {:<url_cells$}  {}",
                look.theme.panel_label_source,
                look.theme.panel_label_url,
                look.theme.panel_label_api
            ),
            dim,
        ),
        Line::styled(look.theme.panel_providers_hint.clone(), dim),
    ];
    let mut names: Vec<&str> = Vec::new();
    for provider in providers {
        if !names.contains(&provider.provider.as_str()) {
            names.push(&provider.provider);
        }
    }
    for name in names {
        rows.push(Line::styled(
            name.to_owned(),
            Style::default().fg(Color::Indexed(look.theme.panel_title)),
        ));
        for (at, provider) in providers.iter().enumerate() {
            if provider.provider != name {
                continue;
            }
            let marker = if provider.home {
                &look.theme.panel_home_marker
            } else {
                &unmarked
            };
            let mut id_line = vec![Span::styled(format!("{marker} {}", provider.id), value)];
            if provider.off {
                id_line.push(Span::styled(" off", failing));
            }
            rows.push(Line::from(id_line));
            let credential_style = match provider.credential {
                CredentialInfo::Failing { .. } => failing,
                _ => label,
            };
            rows.push(Line::from(vec![
                Span::raw(DETAIL_INDENT),
                Span::styled(
                    format!("{:<credential_cells$}", credentials[at]),
                    credential_style,
                ),
                Span::styled(
                    format!("  {:<url_cells$}  {}", urls[at], provider.api),
                    label,
                ),
            ]));
        }
    }
    rows
}
