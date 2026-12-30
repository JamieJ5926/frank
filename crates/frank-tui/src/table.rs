//! The column-aligned text tables the CLI listings print.

use crate::utils::visible_width;

#[derive(Clone, Copy)]
pub enum Align {
    Left,
    Right,
}

/// One line per row, two spaces between columns. A cell pads to its column's widest cell in
/// visible width, so an escape code does not widen a column. A left-aligned last cell is never
/// padded, so no line ends in spaces.
pub fn lines(rows: &[Vec<String>], aligns: &[Align]) -> Vec<String> {
    let widths: Vec<usize> = (0..aligns.len())
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| visible_width(cell))
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let last = row.len().saturating_sub(1);
            row.iter()
                .zip(aligns)
                .zip(&widths)
                .enumerate()
                .map(|(column, ((cell, align), &width))| {
                    let pad = " ".repeat(width.saturating_sub(visible_width(cell)));
                    match align {
                        Align::Left if column == last => cell.clone(),
                        Align::Left => format!("{cell}{pad}"),
                        Align::Right => format!("{pad}{cell}"),
                    }
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect()
}
