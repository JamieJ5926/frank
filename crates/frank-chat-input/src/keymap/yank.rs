use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.yank",
    "Paste the last deleted text",
    &["ctrl+y"],
);
