/// The cell width of the startup block: the `chat.nativeSurfaceWidth` setting (`look.native_surface_width`, a `<n>ch` Tern
/// width) clipped to the wordmark's full width, and floored at `lettering`'s narrow cut so the rows never exceed the card.
/// A width that is not `<n>ch` takes the full width.
fn startup_cells(width: &str, lettering: frank_tui::wordmark::Lettering) -> u16 {
    let full = lettering.full_width();
    let cells = width
        .strip_suffix("ch")
        .and_then(|cells| cells.parse::<u16>().ok());
    cells.map_or(full, |cells| {
        cells.clamp(lettering.narrow_width(), full)
    })
}

/// The cell width of the startup card: the `chat.nativeSurfaceWidth` setting, widened to the block's narrow cut, so the
/// card never declares a narrower width than the rows it holds, then narrowed to `pane` cells, the frame's width, so the
/// rows fit the pane Tern shows. The rows are centred across it.
pub(super) fn startup_surface(
    width: &str,
    lettering: frank_tui::wordmark::Lettering,
    pane: u16,
) -> u16 {
    let setting = width
        .strip_suffix("ch")
        .and_then(|cells| cells.parse::<u16>().ok())
        .unwrap_or(0);
    setting.max(startup_cells(width, lettering)).min(pane)
}

/// The startup card's own `max.w`, `surface` cells wide.
pub(super) fn startup_max(surface: u16) -> String {
    format!(r#""max":{{"w":"{surface}ch"}}"#)
}
