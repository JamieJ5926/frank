//! The share pie: one braille cell per block, each cell taking the slice most of its pixels fall
//! in.
//!
//! Source: old Frank `crates/frank_chat/src/ui/tabs/usage_pie.rs` (a pie of token share by model,
//! `PALETTE` of twelve indexed colours, `PIE_ROWS`, a width floor and a split beside or above the
//! rows). Reshaped: the donor draws a `tui_piechart` widget into a `Rect`, and a panel tab here
//! returns rows alone, so the block is drawn as braille cells in row form, coloured from the panel
//! theme instead of the donor's fixed palette, and sized by its caller.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Braille dot bits, by sub-row then sub-column.
const BRAILLE: [[u32; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];

pub fn share_pie(
    providers: &[(&str, f64)],
    cols: usize,
    rows: usize,
    colours: &[u8],
) -> Vec<Line<'static>> {
    let total: f64 = providers.iter().map(|(_, value)| value).sum();
    if providers.is_empty() || total <= 0.0 || colours.is_empty() || cols == 0 || rows == 0 {
        return Vec::new();
    }
    let mut bounds = Vec::with_capacity(providers.len());
    let mut cumulative = 0.0;
    for (_, value) in providers {
        cumulative += value / total;
        bounds.push(cumulative);
    }
    let pixel_width = cols * 2;
    let pixel_height = rows * 4;
    let center_x = (pixel_width as f64 - 1.0) / 2.0;
    let center_y = (pixel_height as f64 - 1.0) / 2.0;
    let radius = pixel_width.min(pixel_height) as f64 / 2.0 - 0.5;
    (0..rows)
        .map(|row| {
            let mut spans = Vec::with_capacity(cols);
            for col in 0..cols {
                let mut bits = 0u32;
                let mut votes = vec![0u8; bounds.len()];
                for (dy, dots) in BRAILLE.iter().enumerate() {
                    for (dx, dot) in dots.iter().enumerate() {
                        let x = (col * 2 + dx) as f64;
                        let y = (row * 4 + dy) as f64;
                        let offset_x = x - center_x;
                        let offset_y = y - center_y;
                        if offset_x * offset_x + offset_y * offset_y > radius * radius {
                            continue;
                        }
                        let angle = (offset_x.atan2(-offset_y) / (2.0 * std::f64::consts::PI))
                            .rem_euclid(1.0);
                        let slice = bounds
                            .iter()
                            .position(|end| angle <= end + 1e-9)
                            .unwrap_or(bounds.len() - 1);
                        bits |= dot;
                        votes[slice] += 1;
                    }
                }
                if bits == 0 {
                    spans.push(Span::raw(" "));
                    continue;
                }
                let slice = votes
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, vote)| **vote)
                    .map(|(index, _)| index)
                    .unwrap_or(0);
                let colour = colours[slice % colours.len()];
                spans.push(Span::styled(
                    char::from_u32(0x2800 + bits).unwrap_or(' ').to_string(),
                    Style::default().fg(Color::Indexed(colour)),
                ));
            }
            Line::from(spans)
        })
        .collect()
}
