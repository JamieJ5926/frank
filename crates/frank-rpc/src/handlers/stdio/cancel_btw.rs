use anyhow::{Result, anyhow, bail};
use serde_json::Value;

/// An idle chat has no side question to cancel.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} has no side question to cancel")
}

/// A side question runs beside the turn on the daemon, which owns the session entry that holds it.
pub(crate) fn busy(kind: &str) -> Result<Option<Value>> {
    Err(anyhow!(
        "{kind} runs beside a turn on the daemon; this stdio mode answers it when the session is idle"
    ))
}
