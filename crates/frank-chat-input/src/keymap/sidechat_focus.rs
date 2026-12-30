use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.sidechatFocus",
    "Focus the sidechat drawer",
    &["alt+i"],
);
