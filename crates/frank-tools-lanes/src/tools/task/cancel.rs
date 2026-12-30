use std::time::Duration;

use tokio_util::sync::CancellationToken;

use frank_lanes::children::{LaneReport, LaneSpawner};

/// The progress read interval from `task.progressTickMs`: a value of 0 counts as 1.
pub(super) fn progress_tick(ms: u32) -> Duration {
    Duration::from_millis(u64::from(ms.max(1)))
}

/// How following a daemon lane ended for its `task` call.
pub(super) enum Followed {
    Report(Box<Result<LaneReport, String>>),
    /// The call was cancelled first: the lane was asked to stop, and its report is not awaited.
    /// Carries the error the cancel request returned, if any.
    Cancelled(Option<String>),
}

/// Follows `lane` to its report. A cancelled call cancels the lane instead of waiting on it.
/// The outcome is returned once the lane's rows are stored; a failed row write is told with it.
pub(super) async fn follow(
    spawner: &dyn LaneSpawner,
    lane: &str,
    session: Option<&str>,
    cancel: &CancellationToken,
) -> Followed {
    let mark = spawner.write_mark();
    let mut followed = tokio::select! {
        report = spawner.follow(lane) => Followed::Report(Box::new(report)),
        () = cancel.cancelled() => Followed::Cancelled(spawner.cancel(lane, session).err()),
    };
    if let Err(message) = spawner.persisted(mark, &[lane.to_owned()]).await {
        let joined = |text: &str| format!("{text}\n\n{message}");
        match &mut followed {
            Followed::Report(report) => match report.as_mut() {
                Ok(report) => report.output = Some(report.output.as_deref().map_or_else(|| message.clone(), joined)),
                Err(error) => *error = joined(error),
            },
            Followed::Cancelled(error) => *error = Some(error.as_deref().map_or_else(|| message.clone(), joined)),
        }
    }
    followed
}
