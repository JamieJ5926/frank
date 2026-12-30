//! The frame copy the chat keeps between frames. A `Buffer` copy is reused when the area is unchanged.

use ratatui::buffer::Buffer;

/// Copies the widget frame into `kept`, reusing its cells when the area is unchanged.
pub(super) fn keep_frame(kept: &mut Option<Buffer>, frame: &Buffer) {
    match kept {
        Some(copy) if copy.area == frame.area => copy.content.clone_from_slice(&frame.content),
        _ => *kept = Some(frame.clone()),
    }
}
