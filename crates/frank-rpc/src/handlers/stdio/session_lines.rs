use anyhow::{Context, Result, ensure};
use serde_json::{Value, to_value};

use crate::commands::stdio::session_lines::{ChatState, SavedLines, SessionLines};
use crate::port::RpcChat;

/// The session file's lines as they are on disk, and the chat's state beside them. The chat holds the
/// file's write lease, so the file is plain and nothing else writes it during the read.
pub(crate) async fn idle(chat: &impl RpcChat, _: SessionLines) -> Result<Option<Value>> {
    ensure!(
        chat.running_work() == 0 && chat.running_jobs() == 0,
        "agents, background jobs or services of this chat still run and report here; wait for them or stop them first"
    );
    // The count reads through a session reader, which first waits until every queued line is in the file.
    chat.message_count().await?;
    let file = chat
        .session_file()
        .context("this chat saves no session, so there is nothing to carry")?;
    let state = ChatState {
        leaf: chat.leaf_id(),
        plan: chat.plan_on(),
        vibe: chat.vibe_on(),
        fast: chat.fast_on(),
    };
    let saved = tokio::task::spawn_blocking(move || {
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("reading session file {}", file.display()))?;
        let lines = text.split_terminator('\n').map(str::to_owned).collect();
        to_value(SavedLines { file, lines, state }).context("encoding the session lines")
    })
    .await
    .context("the session read thread failed")??;
    Ok(Some(saved))
}
