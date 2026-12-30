//! The reattach helper the lane verbs share: the one retry loop. The rest of the old held turn is the chat's and is not lifted.

use std::future::Future;
use std::time::Duration;

use anyhow::{Result, bail};
use frank_rpc::client::ClientError;

/// How often a reattach redials a daemon that does not answer yet, and the pause before each redial.
pub const REATTACH_POLL: Duration = Duration::from_millis(100);

/// The one retry loop. An attempt whose error `retry` accepts is tried again after a poll, until
/// `wait` runs out; any other answer, refusal or success, comes back unmapped as the inner result.
/// The whole retry is bounded by `wait` so a hung Attach cannot hold the run; the outer error is
/// only that timeout.
pub(crate) async fn retry_while_down<T, Fut>(
    wait: Duration,
    retry: impl Fn(&ClientError) -> bool,
    mut attempt: impl FnMut() -> Fut,
) -> Result<Result<T, ClientError>>
where
    Fut: Future<Output = Result<T, ClientError>>,
{
    let mut last = String::from("no attempt finished");
    let outcome = tokio::time::timeout(wait, async {
        loop {
            match attempt().await {
                Err(error) if retry(&error) => {
                    last = error.to_string();
                    tokio::time::sleep(REATTACH_POLL).await;
                }
                answer => return answer,
            }
        }
    })
    .await;
    match outcome {
        Ok(answer) => Ok(answer),
        Err(_) => bail!(
            "the daemon did not answer the reattach within {} ms: {last}",
            wait.as_millis()
        ),
    }
}
