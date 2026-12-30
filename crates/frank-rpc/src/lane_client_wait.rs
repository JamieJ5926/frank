use std::time::Duration;

/// How long one call's reads may wait. `Each` gives the hello and the answer their own bound; `Until`
/// gives both reads one shared deadline, so a probe of several calls is bounded by one budget.
#[derive(Clone, Copy)]
pub(super) enum Wait {
    Each(Duration),
    Until {
        deadline: std::time::Instant,
        limit: Duration,
    },
}

impl Wait {
    /// The time this read may still take.
    pub(super) fn left(self) -> Duration {
        match self {
            Self::Each(duration) => duration,
            Self::Until { deadline, .. } => {
                deadline.saturating_duration_since(std::time::Instant::now())
            }
        }
    }

    /// The configured setting this read is bounded by, as named in a refusal.
    pub(super) fn limit(self) -> Duration {
        match self {
            Self::Each(duration) => duration,
            Self::Until { limit, .. } => limit,
        }
    }
}
