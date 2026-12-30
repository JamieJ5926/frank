use ratatui::buffer::{Buffer, Cell};

/// Returns `None` outside the buffer instead of panicking on an out-of-range index.
pub fn cell_at_mut(buf: &mut Buffer, x: u16, y: u16) -> Option<&mut Cell> {
    buf.cell_mut((x, y))
}
