//! The stopping refusal of a spawn and the `LandRequest` wrapper the settle calls.

use super::*;

impl LaneRuntime {
    /// The refusal of a spawn that reaches admission while the daemon is stopping.
    pub(super) fn stopping_refusal() -> SpawnFailure {
        SpawnFailure {
            code: Some(ErrorCode::Busy),
            message: "the daemon is stopping; no new lane is admitted".to_owned(),
            refused: true,
        }
    }
}

impl LaneRuntime {
    /// The `LandRequest` for `task`'s landing; its body and the stale-batch coalescer it
    /// wires live in `stale_batch`, this wrapper keeps the settle's call path.
    pub(super) fn land_request<'a>(
        &self,
        task: &str,
        transcript: Option<&'a Path>,
        review: &'a land::ReviewRule,
        scripts: &'a LandingScripts,
        trunk: &'a str,
        write: bool,
    ) -> Result<land::LandRequest<'a>, &'static str> {
        self.land_request_stale(task, transcript, review, scripts, trunk, write)
    }
}
