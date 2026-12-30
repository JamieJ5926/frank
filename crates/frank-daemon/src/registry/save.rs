use std::future::Future;
use std::rc::Rc;

use frank_session::session::store::transcript_written;

use super::{Registry, SessionEntry};

impl Registry {
    /// Saves the steers and follow-ups the entry's chat holds into its descriptor, so a daemon that
    /// starts next restores what is still queued. Called wherever that queue changes. A save that
    /// fails is logged, and the queue stays live in memory.
    pub fn persist_queue(&self, entry: &Rc<SessionEntry>) {
        let Some(chat) = entry.chat() else {
            return;
        };
        let (steers, follow_ups) = chat.queued_inputs();
        // The mark is read from the same chat borrow as the queues, so the descriptor saves one
        // snapshot: the queues undrained as of this newest user entry. An enqueue's own
        // persist_queue therefore re-closes the mark at the current prompt before the steer can
        // reach a descriptor undrained looking drained.
        let at_last_user = chat.last_user_entry_id();
        entry.record_queued(steers, follow_ups, at_last_user);
        self.persist(entry);
    }

    /// [`Self::persist_queue`] for a reply that acknowledges a queued message: the save is queued
    /// now, and the future is true once the queue and the transcript lines queued before it are
    /// written. Awaiting it does not block the loop.
    pub fn persist_queue_acked(&self, entry: &Rc<SessionEntry>) -> impl Future<Output = bool> + use<> {
        let saving = entry.chat().map(|chat| {
            let (steers, follow_ups) = chat.queued_inputs();
            let at_last_user = chat.last_user_entry_id();
            entry.record_queued(steers, follow_ups, at_last_user);
            let descriptor = entry.descriptor();
            let save = descriptor.session_file.is_some().then(|| self.descriptors.save_acked(&descriptor));
            (descriptor.id.clone(), save)
        });
        async move {
            let Some((id, Some(save))) = saving else {
                return true;
            };
            let saved = match save {
                Ok(ack) => ack.await.unwrap_or_else(|| Err(std::io::Error::other("the descriptor writer is gone"))),
                Err(error) => Err(error),
            };
            if let Err(error) = saved {
                eprintln!("frank-daemon: session {id} descriptor: {error}");
                return false;
            }
            // A turn that drained the message meanwhile saved an empty queue: its line must be written too.
            transcript_written().await
        }
    }

    /// Saves the queue after the loop took a steer off it, with no mark. The queue was just drained,
    /// so the chat's newest user entry id would be the pre-drain one; a restore against that mark
    /// would seed the drained steer back. No mark means a restore seeds nothing.
    pub fn persist_queue_after_drain(&self, entry: &Rc<SessionEntry>) {
        let Some(chat) = entry.chat() else {
            return;
        };
        let (steers, follow_ups) = chat.queued_inputs();
        entry.record_queued(steers, follow_ups, None);
        self.persist(entry);
    }
}
