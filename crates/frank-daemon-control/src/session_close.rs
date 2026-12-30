//! `frank daemon close`: end one session for good, through the daemon that holds it.

use anyhow::Result;

use crate::daemon_out;
use crate::session_ctl::{daemon, named_row, wrote};

/// `frank daemon close`: end one session for good. The name resolves as `cancel` resolves it, to the
/// one row it picks, else to the daemon, which refuses a name it cannot resolve. The daemon refuses a
/// session with a turn or unsettled children; the session file stays on disk.
pub async fn close(trust_override: Option<bool>, session: &str) -> Result<()> {
    let daemon = daemon(trust_override)?;
    daemon.ensure_installed("close on the daemon")?;
    let mut client = daemon.client().await?;
    let rows = client.sessions().await?;
    let id = named_row(&rows, session).map_or(session, |row| row.id.as_str());
    client.close(id).await?;
    wrote(daemon_out::line(format_args!("closed {session}")))
}
