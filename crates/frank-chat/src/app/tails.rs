use super::trace::start_trace;

impl super::Ui<'_> {
    /// Reads what the running `task` children's transcripts gained and returns whether a card changed.
    /// The trace names the step when `FRANK_START_TRACE` is set. It runs at most once per chat.taskTailPollMs.
    pub(in crate::app) fn poll_task_tails(&mut self) -> bool {
        // Both callers, the turn loop's frame tick and the idle loop's TailPoll, come every frame; the
        // stored deadline keeps the reads at chat.taskTailPollMs.
        let now = tokio::time::Instant::now();
        if now < self.tail_at {
            return false;
        }
        self.tail_at = now + self.task_tail_poll;
        let at = std::time::Instant::now();
        let changed = self.state.poll_task_tails(self.task_tail_bytes);
        start_trace("task tail poll", at);
        changed
    }
}
