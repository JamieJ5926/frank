//! Mermaid `pie` charts as text rows. A terminal cannot draw a circle, so each
//! slice is one row: its label, a share bar scaled to the total, the percent
//! of the total to one decimal, and the raw value.
//!
//! `showData` adds one column-header line above the rows. The value column is
//! printed whether or not `showData` is set.

pub mod parser;

use parser::parse_pie;

use super::text::display_width;

/// Cells in a full share bar (the whole total).
const BAR_WIDTH: usize = 40;

/// A parsed `pie` chart.
#[derive(Clone, Debug, PartialEq)]
pub struct PieChart {
    /// Text after `title`, on the header line or on its own, when given.
    pub title: Option<String>,
    /// Whether `showData` was given.
    pub show_data: bool,
    /// Slices in source order.
    pub slices: Vec<PieSlice>,
    /// Whether a line that stands where a slice does could not be read.
    pub unread: bool,
}

/// One `"label" : value` line.
#[derive(Clone, Debug, PartialEq)]
pub struct PieSlice {
    pub label: String,
    pub value: f64,
}

/// Render Mermaid `pie` source as one text row per slice. The result is empty,
/// so the source is shown instead, when no slice was read or when a slice line
/// was not: every share would be of the wrong total. `fallback_title` is drawn when the chart has
/// no `title` of its own.
pub fn render(text: &str, fallback_title: Option<&str>) -> String {
    let chart = parse_pie(text);
    if chart.slices.is_empty() || chart.unread {
        return String::new();
    }
    let total: f64 = chart.slices.iter().map(|slice| slice.value).sum();
    let widest = chart
        .slices
        .iter()
        .map(|slice| display_width(&slice.label))
        .max()
        .unwrap_or(0);

    let mut lines = Vec::with_capacity(chart.slices.len() + 2);
    if let Some(title) = chart.title.as_deref().or(fallback_title) {
        lines.push(title.to_owned());
    }
    if chart.show_data {
        lines.push(format!(
            "{}  {:<BAR_WIDTH$}  {:>7}  Value",
            pad_label("Label", widest),
            "Share",
            "Percent"
        ));
    }
    for slice in &chart.slices {
        let share = if total > 0.0 { slice.value / total } else { 0.0 };
        let cells = (share * BAR_WIDTH as f64).round() as usize;
        let bar = format!("{}{}", "█".repeat(cells), " ".repeat(BAR_WIDTH - cells));
        lines.push(format!(
            "{}  {}  {:>7}  {}",
            pad_label(&slice.label, widest),
            bar,
            format!("{:.1}%", share * 100.0),
            slice.value
        ));
    }
    lines.join("\n")
}

/// Pad `label` with spaces to `widest` display columns.
fn pad_label(label: &str, widest: usize) -> String {
    format!(
        "{label}{}",
        " ".repeat(widest - display_width(label).min(widest))
    )
}

