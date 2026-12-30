//! The run guard: owns a run's `Context` and run token, and frees the run slot on every
//! exit path.

use frank_types::{Context, Message};
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;

/// Owns a run's `Context` and frees the run slot on every exit path. The normal end restores the
/// transcript from the context and returns the messages the run added. A run future dropped before
/// it ends cancels the run token first, then restores the transcript in the same way, so the next
/// prompt sees the whole history and not a slot left taken, and any tool child still running under
/// the run's token sees the cancellation while the slots are still owned.
pub(super) struct RunGuard<'a> {
    pub(super) agent: &'a Agent,
    /// `Some` until the transcript is restored.
    pub(super) context: Option<Context>,
    /// Where the run's own messages start in the context.
    pub(super) run_start: usize,
    /// The run's frozen child token: cancelling it reaches the loop and the tool children it
    /// handed the token to. Held (not fired) on the normal path, where `restore` has already
    /// taken the context, so spawned async jobs and tools that outlive the run keep running.
    pub(super) cancel: CancellationToken,
}

impl RunGuard<'_> {
    pub(super) fn context(&mut self) -> &mut Context {
        self.context
            .as_mut()
            .expect("the context is taken once, after the loop")
    }

    /// Hands the context's messages back to the transcript as they are, and returns the messages
    /// the run added.
    pub(super) fn restore(&mut self) -> Vec<Message> {
        let mut context = self.context.take().expect("the context is restored once");
        let added = context.messages[self.run_start..].to_vec();
        {
            let mut transcript = self.agent.transcript.borrow_mut();
            let tail = std::mem::take(&mut transcript.run_tail);
            for (index, (at, message)) in tail.into_iter().enumerate() {
                let position = (self.run_start + at + index).min(context.messages.len());
                context.messages.insert(position, message);
            }
            transcript.messages = context.messages;
            transcript.held_by_run = false;
            transcript.run_finished_bytes = 0;
            transcript.run_in_context = 0;
        }
        added
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if self.context.is_some() {
            self.cancel.cancel();
            self.restore();
        }
        self.agent.end_run();
    }
}
