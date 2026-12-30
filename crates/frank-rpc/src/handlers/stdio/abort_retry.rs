use anyhow::{Result, bail};
use serde_json::Value;

/// Refused: retry is settings-driven.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} is not supported by frank yet: retry is settings-driven")
}
