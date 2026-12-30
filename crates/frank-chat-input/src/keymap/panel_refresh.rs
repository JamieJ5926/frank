pub const REFRESH_ACTION: &str = "app.chat.panelRefresh";

use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(REFRESH_ACTION, "Refresh the side panel", &["alt+r"]);
