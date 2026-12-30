pub mod host;
pub mod protocol;
pub mod tool;

pub use host::{ComputerHost, ComputerOutput};
pub use protocol::{
    CLICK_TOOL, ComputerAction, ComputerError, KEY_TOOL, RUN_TOOL, SCREENSHOT_TOOL, SCROLL_TOOL,
    SET_VALUE_TOOL, SNAPSHOT_TOOL, TYPE_TOOL, WINDOWS_TOOL,
};
pub use tool::{
    click_tool, key_tool, run_tool, screenshot_tool, scroll_tool, set_value_tool,
    snapshot_tool, type_tool, windows_tool,
};
