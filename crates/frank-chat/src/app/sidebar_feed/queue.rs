//! v2's waiting items as old Frank's held messages, so the Queue tab lists what waits for the turn.
//! Old Frank's own replace-recording path: `clear_queued`, then one `push_queued` per text
//! (earlier Frank `crates/frank_chat/src/host.rs:2544-2548`, the binary-reload restore).

use frank_sidebar::{Pending, clear_queued, push_queued};
use frank_panel_wire::QueueKind;

use super::super::Ui;

/// The chat's own steering and follow-ups first, then the daemon's turns, lanes and build waits
/// the feed carried. The daemon's steering and follow-ups are not pushed: they are the chat's own.
pub(super) fn publish(ui: &Ui<'_>) {
    let (steering, follow_up) = ui.state.panel_queue();
    clear_queued();
    for text in steering {
        push_queued(format!("chat · steering · {text}"), Pending::default());
    }
    for text in follow_up {
        push_queued(format!("chat · follow-up · {text}"), Pending::default());
    }
    for item in &ui.daemon_queue {
        match item.kind {
            QueueKind::DaemonTurn | QueueKind::Lane | QueueKind::BuildSlot => {
                push_queued(item.text.clone(), Pending::default());
            }
            QueueKind::Steering | QueueKind::FollowUp => {}
        }
    }
}
