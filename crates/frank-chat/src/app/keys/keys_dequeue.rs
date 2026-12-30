use crate::remote::RemoteChat as Chat;
use crate::state::ChatState;

/// What the dequeue key did: the queue came back, or the daemon refused the clear, whose
/// failure row is up and queue untouched. The restored count feeds the notice when one is asked.
pub(in crate::app) enum Dequeued {
    Restored,
    Failed,
}

/// The dequeue step on the chat's state alone, for the paths that wait a clear inline
/// (`dequeue` when no key-started clear is in flight).
pub(super) async fn dequeue_queued(state: &mut ChatState, chat: &Chat) -> Dequeued {
    let queued = state.own_queued();
    if queued.is_empty() {
        return Dequeued::Restored;
    }
    match chat.clear_queued(queued).await {
        Ok(dropped) => {
            state.edit_draft(|state| {
                let messages = state.take_dropped_queued(&dropped);
                state.put_back(messages, "\n\n");
            });
            Dequeued::Restored
        }
        Err(error) => {
            state.push_error(format!("{error:#}"));
            Dequeued::Failed
        }
    }
}
