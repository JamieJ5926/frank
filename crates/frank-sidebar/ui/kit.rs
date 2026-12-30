//! Shared drawing primitives for the visual-rebuild info column.
//!
//! Pure layout and colour helpers live here so tabs can share identical
//! clipping, graph and framing behaviour without depending on runtime data.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::ui::safe_paint::cell_at_mut;

mod text_fit;
pub use text_fit::{cell_width, clip, clip_line, cut, fit_line, prefix, wrap, wrap_parts};

pub const HEAT: [[u8; 3]; 5] = [
    [120, 200, 130],
    [170, 215, 110],
    [215, 205, 100],
    [230, 150, 80],
    [225, 85, 80],
];
pub const COOL: [[u8; 3]; 3] = [[110, 170, 230], [150, 130, 230], [225, 85, 80]];
pub const INFO: Color = Color::Rgb(95, 175, 255);
pub const DIM: Color = Color::Rgb(128, 128, 128);
pub const MUTE: Color = Color::Rgb(138, 138, 138);
pub const LINE: Color = Color::Rgb(95, 95, 95);
pub const HEADER: Color = Color::Rgb(95, 215, 255);
pub const ALERT: Color = Color::Rgb(255, 95, 95);
pub const REMAINDER: Color = Color::Rgb(60, 60, 64);
pub const SPARK_GLYPHS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// Interpolate adjacent RGB stops, clamping `position` into 0..=1.
pub fn lerp(stops: &[[u8; 3]], position: f64) -> [u8; 3] {
    if stops.is_empty() {
        return [200, 200, 200];
    }
    if stops.len() == 1 {
        return stops[0];
    }
    let scaled = position.clamp(0.0, 1.0) * (stops.len() - 1) as f64;
    let index = (scaled.floor() as usize).min(stops.len() - 2);
    let fraction = scaled - index as f64;
    let a = stops[index];
    let b = stops[index + 1];
    std::array::from_fn(|channel| {
        (f64::from(a[channel]) + (f64::from(b[channel]) - f64::from(a[channel])) * fraction)
            .round() as u8
    })
}

pub fn heat_color(fraction: f64) -> Color {
    rgb_color(lerp(&HEAT, fraction))
}

pub fn rgb_color(rgb: [u8; 3]) -> Color {
    Color::Rgb(rgb[0], rgb[1], rgb[2])
}

/// Build a btop-style bar with one independently shaded full-block per cell.
pub fn bar(fraction: f64, width: usize, stops: &[[u8; 3]]) -> Line<'static> {
    let filled = (fraction.clamp(0.0, 1.0) * width as f64).round() as usize;
    let mut spans = Vec::with_capacity(width);
    for cell in 0..filled {
        let t = cell as f64 / width.saturating_sub(1).max(1) as f64;
        spans.push(Span::styled("■".to_owned(), Style::default().fg(rgb_color(lerp(stops, t)))));
    }
    for _ in filled..width {
        spans.push(Span::styled("■".to_owned(), Style::default().fg(REMAINDER)));
    }
    Line::from(spans)
}

/// Heat colour for a percentage or other value displayed beside a bar.
pub fn heat(fraction: f64) -> Style {
    Style::default().fg(heat_color(fraction))
}

pub fn provider_color(provider: &str) -> Color {
    match provider {
        "codex" => Color::Rgb(95, 215, 175),
        "claude" => Color::Rgb(215, 135, 95),
        "openrouter" => Color::Rgb(175, 135, 255),
        "deepseek" => Color::Rgb(95, 175, 255),
        _ => Color::Rgb(200, 200, 200),
    }
}

/// Device colour from a stable hash of the name, so no machine name is matched in code.
pub fn device_color(device: &str) -> Color {
    const PALETTE: [(u8, u8, u8); 6] = [(95, 215, 255), (95, 215, 175), (175, 135, 255), (215, 135, 95), (95, 175, 255), (255, 215, 0)];
    let hash = device.bytes().fold(0usize, |hash, byte| hash.wrapping_mul(31).wrapping_add(usize::from(byte)));
    let (r, g, b) = PALETTE[hash % PALETTE.len()];
    Color::Rgb(r, g, b)
}

pub fn state_dot(state: &str) -> Span<'static> {
    let (glyph, color) = match state {
        "run" => ("●", Color::Rgb(255, 215, 0)),
        "wait" => ("◔", Color::Rgb(95, 175, 255)),
        "queue" => ("○", Color::Rgb(128, 128, 128)),
        "done" => ("✓", Color::Rgb(95, 215, 95)),
        "fail" => ("✗", Color::Rgb(255, 95, 95)),
        "stall" => ("◐", Color::Rgb(255, 135, 0)),
        "gate" => ("◉", Color::Rgb(215, 135, 255)),
        _ => ("?", Color::Rgb(200, 200, 200)),
    };
    Span::styled(glyph.to_owned(), Style::default().fg(color))
}

/// The fields joined by `sep`, whole. A row wider than `width` drops its trailing fields until the rest fits with
/// an ellipsis, so no field is cut mid-word. A first field wider than the row is clipped.
pub fn fit_fields(fields: &[String], sep: &str, width: usize) -> String {
    let whole = fields.join(sep);
    if cell_width(&whole) <= width {
        return whole;
    }
    for kept in (1..fields.len()).rev() {
        let text = format!("{}…", fields[..kept].join(sep));
        if cell_width(&text) <= width {
            return text;
        }
    }
    clip(&fields[0], width)
}

/// Left/right aligned row. The left side yields space first when constrained.
pub fn row(left: &str, right: &str, width: usize) -> String {
    let right_width = cell_width(right);
    let left = if cell_width(left) + right_width + 1 > width {
        clip(left, width.saturating_sub(right_width + 1).max(6)).trim_end().to_owned()
    } else {
        left.to_owned()
    };
    format!("{left}{}{right}", " ".repeat(width.saturating_sub(cell_width(&left) + right_width).max(1)))
}

/// `one` when `count` is 1, `many` otherwise.
pub fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

pub fn section_header(title: &str, width: usize, right: &str) -> Line<'static> {
    let title_span = Span::styled(format!("{title} "), Style::default().fg(HEADER).add_modifier(Modifier::BOLD));
    let right_text = if right.is_empty() { String::new() } else { format!(" {right}") };
    let used = cell_width(title) + 1 + cell_width(&right_text);
    let rule = "─".repeat(width.saturating_sub(used).max(1));
    let mut spans = vec![title_span, Span::styled(rule, Style::default().fg(LINE))];
    if !right_text.is_empty() {
        spans.push(Span::styled(right_text, Style::default().fg(DIM)));
    }
    Line::from(spans)
}

pub fn tree_prefix(prefix: &str, last: bool, depth: usize) -> (Span<'static>, String) {
    let connector = if depth == 0 { "" } else if last { "└─ " } else { "├─ " };
    let child = format!("{prefix}{}", if depth == 0 { "" } else if last { "   " } else { "│  " });
    (Span::styled(format!("{prefix}{connector}"), Style::default().fg(LINE)), child)
}

use crate::panel_scroll::PanelScroll;

/// Return a 1-based inclusive viewport indicator when content overflows.
pub fn scroll_indicator(offset: usize, viewport: usize, total: usize) -> Option<String> {
    if viewport == 0 || total <= viewport {
        return None;
    }
    let first = offset.min(total.saturating_sub(1)) + 1;
    let last = offset.saturating_add(viewport).min(total);
    Some(format!("{first}-{last}/{total}"))
}

pub fn scrollbar_position(offset: usize, viewport: usize, total: usize) -> Option<usize> {
    if viewport == 0 || total <= viewport {
        return None;
    }
    let max_offset = total - viewport;
    let max_thumb = viewport.saturating_sub(1);
    Some(offset.min(max_offset) * max_thumb / max_offset)
}

type ScratchTerminal = ratatui::Terminal<ratatui::backend::TestBackend>;

const START_SCRATCH_ROWS: u16 = 400;

thread_local! {
    /// The last scratch terminal of `START_SCRATCH_ROWS` rows, kept so that a redraw allocates no cells.
    static SCRATCH: std::cell::Cell<Option<ScratchTerminal>> = const { std::cell::Cell::new(None) };
    /// Set by `paint_stacked` when the lower pane got under half the area: it may have been cut short without
    /// reaching the last row, so the scratch grows.
    static SCRATCH_SHORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Paint into `terminal`, made `width` columns wide and blank; return the painted row count.
fn measure_scratch(
    terminal: &mut ScratchTerminal,
    width: u16,
    paint: &mut dyn FnMut(&mut ratatui::Frame<'_>, ratatui::layout::Rect),
) -> usize {
    const MAX_SCRATCH_ROWS: u16 = 4000;
    // Content past 4000 rows remains capped.
    let mut rows = START_SCRATCH_ROWS;
    loop {
        terminal.backend_mut().resize(width, rows);
        // Blanks the screen and the buffer the next draw is compared with, as a new terminal has them.
        let Ok(()) = terminal.clear();
        SCRATCH_SHORT.set(false);
        terminal.draw(|scratch_frame| paint(scratch_frame, scratch_frame.area())).expect("paint scratch panel");
        let buffer = terminal.backend().buffer();
        let measured = (0..rows)
            .rev()
            .find(|&y| (0..width).any(|x| !buffer[(x, y)].symbol().trim().is_empty()))
            .map_or(0, |y| y as usize + 1);
        if (measured < rows as usize && !SCRATCH_SHORT.get()) || rows == MAX_SCRATCH_ROWS {
            return measured;
        }
        rows = (rows * 4).min(MAX_SCRATCH_ROWS);
    }
}

/// Paint into a tall scratch terminal, then copy only the current viewport.
pub fn render_scratch_scrolled(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    state: &mut PanelScroll,
    selected_row: Option<usize>,
    paint: &mut dyn FnMut(&mut ratatui::Frame<'_>, ratatui::layout::Rect),
) -> (usize, u16) {
    // Measure at full width; re-paint at width - 2 only when the content overflows.
    let mut terminal = SCRATCH.take().unwrap_or_else(|| {
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, START_SCRATCH_ROWS))
            .expect("scratch terminal")
    });
    let mut total = measure_scratch(&mut terminal, area.width, paint);
    let height = area.height as usize;
    let mut content_width = area.width;
    if total > height {
        content_width = area.width.saturating_sub(2);
        total = measure_scratch(&mut terminal, content_width, paint);
    }
    let buffer = terminal.backend().buffer();
    let viewport = if total > height {
        height.saturating_sub(1).max(1).min(height)
    } else {
        height
    };
    if let Some(selected) = selected_row {
        state.keep_visible(selected, total, viewport);
    } else {
        state.clamp(total, viewport);
    }
    for row in 0..(viewport as u16).min(buffer.area().height) {
        for col in 0..content_width {
            let cell = &buffer[(col, state.offset as u16 + row)];
            if let Some(target) = cell_at_mut(frame.buffer_mut(), area.x + col, area.y + row) {
                target.set_symbol(cell.symbol()).set_style(cell.style());
            }
        }
    }
    if let Some(thumb) = scrollbar_position(state.offset, viewport, total) {
        let x = area.x + area.width.saturating_sub(1);
        for row in 0..(viewport as u16).min(area.height) {
            if let Some(cell) = cell_at_mut(frame.buffer_mut(), x, area.y + row) {
                cell.set_symbol(if row as usize == thumb { "█" } else { "│" })
                    .set_style(Style::default().fg(DIM));
            }
        }
    }
    if let Some(indicator) = scroll_indicator(state.offset, viewport, total)
        && viewport > 0 && (viewport as u16) < area.height {
            let width = indicator.chars().count().min(content_width as usize) as u16;
            let x = area.x + content_width.saturating_sub(width);
            frame.render_widget(
                ratatui::widgets::Paragraph::new(ratatui::text::Line::from(ratatui::text::Span::styled(
                    indicator,
                    Style::default().fg(DIM),
                ))),
                ratatui::layout::Rect::new(x, area.y + viewport as u16, width, 1),
            );
        }
    // A terminal grown for tall content is dropped rather than held.
    if buffer.area().height == START_SCRATCH_ROWS {
        SCRATCH.set(Some(terminal));
    }
    (total, viewport as u16)
}

/// Paints `upper` into `area`, then `lower` in the rows under the last row `upper` drew, with one blank row between. The
/// area is cleared first, so only what `upper` draws counts; `upper` may draw any height, so nothing here needs it fixed.
pub fn paint_stacked(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    upper: impl FnOnce(&mut ratatui::Frame<'_>, ratatui::layout::Rect),
    lower: impl FnOnce(&mut ratatui::Frame<'_>, ratatui::layout::Rect),
) {
    frame.render_widget(ratatui::widgets::Clear, area);
    upper(frame, area);
    let buffer = frame.buffer_mut();
    let drawn = (area.y..area.bottom())
        .rev()
        .find(|&y| (area.x..area.right()).any(|x| !buffer[(x, y)].symbol().trim().is_empty()))
        .map_or(0, |y| y - area.y + 1);
    let top = area.y.saturating_add(drawn).saturating_add(1).min(area.bottom());
    let room = area.bottom() - top;
    if room < area.height / 2 {
        SCRATCH_SHORT.set(true);
    }
    lower(frame, ratatui::layout::Rect::new(area.x, top, area.width, room));
}

