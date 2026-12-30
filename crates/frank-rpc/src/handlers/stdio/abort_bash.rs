use anyhow::{Result, bail};
use serde_json::Value;

/// Refused: bash runs only as a model tool.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} is not supported by frank yet: bash runs only as a model tool")
}
