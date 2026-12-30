//! The `frank_diagnostics` table trait, rendered by `frank_tui::table`.

use frank_tui::table::{self, Align};

/// The plain-text table renderer the reports print through.
pub struct CliTable;

impl frank_diagnostics::table::Table for CliTable {
    fn lines(rows: &[Vec<String>], aligns: &[frank_diagnostics::table::Align]) -> Vec<String> {
        let aligns: Vec<Align> = aligns
            .iter()
            .map(|align| match align {
                frank_diagnostics::table::Align::Left => Align::Left,
                frank_diagnostics::table::Align::Right => Align::Right,
            })
            .collect();
        table::lines(rows, &aligns)
    }
}
