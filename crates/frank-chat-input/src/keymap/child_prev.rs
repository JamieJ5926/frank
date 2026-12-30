use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.childPrev",
    "Open the previous child session",
    &["alt+p"],
);
