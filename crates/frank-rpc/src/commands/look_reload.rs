use serde::{Deserialize, Serialize};

/// Tells the attached interactive chats of every held session to re-read their look now. The studio
/// sends it after a theme or fx write; the chat's `chat.lookPollMs` poll stays the backstop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LookReload;
