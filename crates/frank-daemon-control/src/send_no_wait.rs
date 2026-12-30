//! `frank daemon send --no-wait`: queue the prompt and return once the daemon has taken it, without
//! reading its turn. A refused prompt is an error. The `--json` report of a send is defined here
//! too, since `session_ctl`'s reply path prints it.

use anyhow::Result;
use frank_rpc::client::UnixClient;
use frank_types::StopReason;
use serde::Serialize;

use crate::session_ctl::{json_line, wrote};

/// The `--json` object of `frank daemon send`. `turn` and `stopReason` are null when the turn
/// never produced a reply; `error` is present only when the turn failed.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendReport<'a> {
    pub(crate) session: &'a str,
    pub(crate) turn: Option<&'a str>,
    pub(crate) reply: &'a str,
    pub(crate) stop_reason: Option<StopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<&'a str>,
}

/// Queue `text` on the bound session and return once the daemon accepts it. A refusal returns the
/// daemon's error text as the `Err`, so the command exits non-zero. `--json` prints the report with
/// no turn in it.
pub(crate) async fn queue(
    client: &mut UnixClient,
    text: &str,
    session: &str,
    json: bool,
) -> Result<()> {
    client.prompt_queued(text).await?;
    if json {
        wrote(json_line(&SendReport {
            session,
            turn: None,
            reply: "",
            stop_reason: None,
            error: None,
        }))?;
    }
    Ok(())
}
