use anyhow::{Result, bail};
use serde_json::Value;

/// Refused: there is no stats API.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} is not supported by frank yet: there is no stats API")
}
