use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.yankPop",
    "Replace the last paste with an earlier deleted text",
    &["alt+y"],
);
