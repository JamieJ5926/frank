//! Colour of the Inbox tab's time cell: hot for urgent rows and deadlines under ten minutes.

use ratatui::style::{Modifier, Style};

use super::{DIM_TEXT, HOT};

pub fn time_style(row: &super::InboxRow) -> Style {
    if row.urgent || row.time_hot {
        Style::default().fg(HOT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(DIM_TEXT)
    }
}
