//! Session id validation: the one owner of the rule a session id must satisfy.
//!
//! Source: earlier Frank `crates/frank-coding/src/runtime/setup.rs` at cd5a1377ec8, lines 1627-1646,
//! copied as it is; only the `use` line was changed.

use anyhow::{Result, bail, ensure};

/// pi `assertValidSessionId` (main.ts:330, core/session-manager.ts:268): non-empty, only ASCII
/// letters, digits, `-`, `_` and `.`, starting and ending with a letter or digit.
pub fn assert_valid_session_id(id: &str) -> Result<()> {
    // The id names the session's descriptor file, and a descriptor file name over 64 bytes is refused.
    ensure!(
        id.len() <= 64,
        "Session id must be at most 64 bytes, so its descriptor file name fits: {id}"
    );
    let is_edge = |byte: &u8| byte.is_ascii_alphanumeric();
    let bytes = id.as_bytes();
    let body_ok = bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if body_ok && bytes.first().is_some_and(is_edge) && bytes.last().is_some_and(is_edge) {
        return Ok(());
    }
    bail!(
        "Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"
    )
}
