use frank_chat_look::ChatLook;

/// The theme's Agents-tab progress look, read from the chat's resolved look. `frank --tab` and the
/// chat's docked column both set it here, so the tab draws the same bars.
pub fn set_progress_look(theme: &ChatLook) {
    frank_sidebar::set_progress(
        match theme.panel_agents_progress.as_str() {
            "bars" => frank_sidebar::ProgressStyle::Bars,
            "rail" => frank_sidebar::ProgressStyle::Rail,
            _ => frank_sidebar::ProgressStyle::Off,
        },
        theme.panel_hud_progress == "strip",
        frank_sidebar::ProgressLook {
            colour: theme.panel_progress_colour,
            empty_colour: theme.panel_progress_empty_colour,
            filled_glyph: theme.panel_progress_filled_glyph.clone(),
            empty_glyph: theme.panel_progress_empty_glyph.clone(),
            bar_width: usize::from(theme.panel_progress_bar_width),
            rail_cells: usize::from(theme.panel_progress_rail_cells),
            hud_strip_format: theme.panel_hud_strip_format.clone(),
        },
    );
}
