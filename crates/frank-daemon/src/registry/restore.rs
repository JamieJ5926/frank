use frank_runtime::runtime::Chat;
use frank_types::{ImageContent, Message, ThinkingLevel, UserMessageContent};

use super::SessionEntry;

impl SessionEntry {
    /// Queues on `chat` the steers and follow-ups the descriptor kept, with their images, when a daemon
    /// loads the session that held them. A text the chat already queues is not queued a second time.
    pub fn restore_queued(&self, chat: &Chat) {
        let (steers, follow_ups, at_last_user) = {
            let descriptor = self.descriptor();
            (
                joined_inputs(
                    descriptor.queued_steers.clone(),
                    descriptor.queued_steer_images.clone(),
                ),
                joined_inputs(
                    descriptor.queued_follow_ups.clone(),
                    descriptor.queued_follow_up_images.clone(),
                ),
                descriptor.queued_steers_at_last_user.clone(),
            )
        };
        let (mut held_steers, held_follow_ups) = chat.queued_texts();
        // A saved mark means the queue was saved before any drain, so a changed last-user id
        // seeds one copy of the last user text, which unheld spends on the drained steer. No mark
        // (a post-drain save) seeds nothing.
        let seed_drained = matches!(
            &at_last_user,
            Some(mark) if chat.last_user_entry_id().as_deref() != Some(mark.as_str())
        );
        if seed_drained
            && let Ok(history) = chat.history_once()
            && let Some(user) = history.iter().rev().find_map(|message| match message {
                Message::User(user) => Some(user),
                _ => None,
            })
            && let UserMessageContent::Text(text) = &user.content
        {
            held_steers.push(text.clone());
        }
        for (text, images) in unheld(steers, held_steers) {
            if let Err(refused) = chat.steer_images(&text, images, false) {
                eprintln!("frank-daemon: session {} steer not restored: {refused}", self.id());
            }
        }
        for (text, images) in unheld(follow_ups, held_follow_ups) {
            if let Err(refused) = chat.follow_up_images(&text, images) {
                eprintln!(
                    "frank-daemon: session {} follow-up not restored: {refused}",
                    self.id()
                );
            }
        }
    }
}

/// The queued inputs a descriptor saved: each text with its images, where a descriptor that saved no
/// images gives every text none.
fn joined_inputs(texts: Vec<String>, images: Vec<Vec<ImageContent>>) -> Vec<(String, Vec<ImageContent>)> {
    let mut images = images.into_iter();
    texts
        .into_iter()
        .map(|text| (text, images.next().unwrap_or_default()))
        .collect()
}

/// The queued inputs in `wanted` the chat does not already hold in `held`, by text. Each held text covers
/// one wanted text, in order, so a text queued twice needs two held copies.
fn unheld(
    wanted: Vec<(String, Vec<ImageContent>)>,
    mut held: Vec<String>,
) -> Vec<(String, Vec<ImageContent>)> {
    wanted
        .into_iter()
        .filter(|(text, _)| match held.iter().position(|queued| queued == text) {
            Some(at) => {
                held.remove(at);
                false
            }
            None => true,
        })
        .collect()
}

/// Applies a launch `--thinking` to the chat an open resolved, over the level the session saved.
/// `set_thinking_level` writes a `thinking_level_change` only when the level changes, so a chat
/// the daemon just built at this level is left alone, and one it already held is moved. A session
/// whose turn runs keeps its level: a `/restart`'s replacement passes the level the chat already
/// runs, and no open may move a level under a running turn.
pub(super) fn apply_thinking(entry: &SessionEntry, thinking: Option<ThinkingLevel>) -> anyhow::Result<()> {
    let Some(level) = thinking else {
        return Ok(());
    };
    if entry.turn_active() {
        return Ok(());
    }
    let Some(chat) = entry.chat() else {
        return Ok(());
    };
    chat.set_thinking_level(level)?;
    Ok(())
}
