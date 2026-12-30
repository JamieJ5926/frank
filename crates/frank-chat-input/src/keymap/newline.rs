use frank_tui::keys::KeyId;

use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec {
    id: "app.chat.newline",
    description: "Insert a newline",
    default_keys: &["alt+enter", "shift+enter", "ctrl+j"],
    settle: Some(keep_alt_enter),
};

/// A newline action that has any key keeps `alt+enter` too, so an override that drops it still
/// leaves `alt+enter` as a newline key.
fn keep_alt_enter(keys: &mut Vec<KeyId>) {
    if !keys.is_empty() && !keys.iter().any(|key| key == "alt+enter") {
        keys.push("alt+enter".to_owned());
    }
}
