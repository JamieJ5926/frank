//! The chat theme's colours as the CSS variables of the side panel's web page.

use std::path::Path;

use anyhow::Result;
use frank_theme::chat_theme::{self, Look};
use frank_tui::mermaid::ansi::ColorMode;
use frank_tui_chat::chat::palette;
use ratatui::style::Color;

/// A one-line stylesheet for the page, from the theme the `theme` setting names. `None` is `auto`,
/// where the browser's colour scheme picks between `light` and `dark`, the `chat.lightTheme` and
/// `chat.darkTheme` names. A named theme also fixes the page's colour scheme: light text means a
/// dark page.
pub fn page_css(theme: Option<&str>, light: &str, dark: &str, agent_dir: &Path) -> Result<String> {
    let theme = theme.unwrap_or(chat_theme::AUTO_THEME);
    if theme != chat_theme::AUTO_THEME {
        let look = chat_theme::resolve_chat(theme, agent_dir)?;
        let [r, g, b] = palette::rgb(look.panel_body).map(u16::from);
        let scheme = if r + g + b > 382 { "dark" } else { "light" };
        return Ok(format!(
            ":root{{color-scheme:{scheme};{}}}",
            variables(&look)
        ));
    }
    let light = variables(&chat_theme::resolve_chat(light, agent_dir)?);
    let dark = variables(&chat_theme::resolve_chat(dark, agent_dir)?);
    Ok(format!(
        "@media (prefers-color-scheme:light){{:root{{{light}}}}}@media (prefers-color-scheme:dark){{:root{{{dark}}}}}"
    ))
}

/// The page variables `look` sets. A `"default"` colour is the terminal's own, so it sets nothing
/// and the page keeps its own colour.
fn variables(look: &Look) -> String {
    let index = |index: u8| Some(palette::rgb(index));
    let colour = |colour| match palette::terminal_colour(colour, ColorMode::Truecolor) {
        Color::Rgb(r, g, b) => Some([r, g, b]),
        Color::Indexed(n) => Some(palette::rgb(n)),
        _ => None,
    };
    [
        ("--bg", colour(look.panel_bg)),
        ("--ink", index(look.panel_body)),
        ("--muted", index(look.panel_label)),
        ("--line", index(look.panel_border)),
        ("--accent", index(look.panel_title)),
        ("--good", colour(look.meter_ok)),
        ("--warn", colour(look.meter_warm)),
        ("--bad", colour(look.meter_hot)),
    ]
    .into_iter()
    .filter_map(|(name, rgb)| rgb.map(|[r, g, b]| format!("{name}:#{r:02x}{g:02x}{b:02x};")))
    .collect()
}
