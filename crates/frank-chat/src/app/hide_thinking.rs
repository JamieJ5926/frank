use crate::remote::RemoteChat as Chat;
use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_settings::Edit;

/// Writes `chat.hideThinkingBlock` to the global settings file, the file `/settings` writes to.
pub(super) fn persist_hide_thinking(chat: &Chat, hidden: bool) -> Result<()> {
    let setup = Setup::load(chat.trust_override())?;
    let mut edit = Edit::new();
    edit.set("chat.hideThinkingBlock", hidden);
    let who = frank_settings::who_user("chat-settings", chat.session_id().as_deref());
    frank_settings::save_scope_by(&setup.global_file, &edit, &who)
}
