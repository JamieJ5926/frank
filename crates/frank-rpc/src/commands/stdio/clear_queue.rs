use crate::protocol::*;
use serde::{Deserialize, Serialize};

/// Empties the queues. Frank's extension to pi's command: `only` names the texts to drop, so a
/// client that shares the session leaves the messages other clients queued where they are.
/// Without it every queued message goes, as pi's does.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearQueue {
    #[serde(default)]
    pub only: Option<QueuedTexts>,
}
