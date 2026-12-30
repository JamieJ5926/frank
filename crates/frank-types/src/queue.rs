/// How one drain of a queue takes messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMode {
    /// Drain every queued message at once.
    All,
    /// Drain the next queued message only: the head of the queue, which is a forced steer if one
    /// waits, and otherwise the oldest plain message.
    OneAtATime,
}

impl QueueMode {
    /// The name the settings and the RPC use for this mode.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::OneAtATime => "one-at-a-time",
        }
    }
}
