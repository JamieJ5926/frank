use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.sidechatLog",
    "Log the sidechat draft and clear it",
    &["alt+l"],
);
