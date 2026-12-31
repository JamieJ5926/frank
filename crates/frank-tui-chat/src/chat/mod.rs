//! The chat screen: view model, look, and painter. Layer U, over frank-tui alone.
//! frank-chat-state builds the model from agent events and frank-chat draws it once per frame.

pub mod ask_picker;
pub mod footer;
mod fold_row;
mod footer_text;
mod hyperlink;
pub mod input_box;
pub mod look;
mod markdown;
mod media;
pub mod model;
pub mod note;
pub mod palette;
pub mod panel;
pub mod pending;
mod rules_draw;
mod rules_native;
mod startup_card;
mod status_line;
pub mod screen;
pub mod select_list;
pub mod selection;
pub mod sidebar;
mod table;
mod tool_diff;
pub mod tool_card;
mod tool_card_status;
pub mod topbar;
pub mod transcript;
pub mod tsp_parts;
mod turn_row;
pub mod vim;

pub use footer::{
    ActivityKind, ContextCounts, FooterActivity, FooterData, GitStatus, Segment, SessionTokens,
    UsageReading,
};
pub use look::{FooterLook, Look, PanelLook, RowPiece, TopbarLook, TopbarStyle, parse_row_format};
pub use model::{
    AgentMessage, AskView, Badge, Busy, BusyPhase, CardBody, ChatScreen, Entry, LaneRow,
    LaneStatus, PastedImage, PendingRows, StartupBlock, TodoRow, TodoStatus, ToolCard, ToolStatus,
    TurnFold, TurnLine,
};
pub use panel::{HudPlace, IssueShape, PanelMode, PanelView};
pub use screen::{ChatPlace, MAIN_VIEW, draw, draw_chat};
pub use select_list::{SelectItem, SelectList};
pub use selection::{Point, Selection, Viewport};
pub use vim::{VimBuffer, VimCommand, VimKey, VimMode, VimPosition, VimState, VimView};
