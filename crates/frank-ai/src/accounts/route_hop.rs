//! The record of one fallback hop a route took, which the chat drains into session entries.

use super::{ModelRow, SkippedAccount};

/// One fallback hop a call took: the row it left, the failure that moved it, the row it reached and
/// the step index it landed on. The chat drains these into session entries.
#[derive(Debug, Clone)]
pub struct RouteHop {
    pub from: ModelRow,
    pub cause: String,
    pub to: ModelRow,
    pub hop: usize,
    pub account: Option<String>,
    pub skipped: Vec<SkippedAccount>,
}
