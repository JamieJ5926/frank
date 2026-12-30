//! Plain-text table rendering for the reports. The renderer is the CLI's (old `crates/frank-modes/src/table.rs`), injected here through `Table`; no implementation lives in this crate.

/// The alignment of one table column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Renders rows of cells into lines. The CLI implements it.
pub trait Table {
    fn lines(rows: &[Vec<String>], aligns: &[Align]) -> Vec<String>;
}
