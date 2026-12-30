//! The driver contract of `frank lane`: the exit code each outcome maps to, and the JSON structs a
//! verb prints with `--json`. Scripts rely on both, so they live in one place.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use frank_types::WorkflowVerdict;
use serde::Serialize;

/// The exit code of a `frank lane` verb. Clap's usage errors also exit 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneExit {
    Ok,
    /// Refused, failed, or ended by a spent budget.
    Failed,
    /// `wait` saw a cancelled lane and none failed.
    Cancelled,
    /// A verb's input is unusable (an unknown state or board action, an unreadable transcript).
    Usage,
    /// The lane the verb names is not one the daemon holds.
    NotFound,
    /// No daemon answers, or the connection dropped under a call.
    Unavailable,
    /// `wait --timeout` ran out before the lanes settled.
    Timeout,
}

impl LaneExit {
    fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Failed => 1,
            Self::Cancelled | Self::Usage => 2,
            Self::NotFound => 3,
            Self::Unavailable => 69,
            Self::Timeout => 124,
        }
    }
}

impl From<LaneExit> for ExitCode {
    fn from(exit: LaneExit) -> Self {
        ExitCode::from(exit.code())
    }
}

/// `frank lane fetch --json`.
#[derive(Serialize)]
pub struct FetchJson<'a> {
    pub lane: &'a str,
    pub reference: &'a str,
    pub head: &'a str,
}

/// `frank lane show --json`.
#[derive(Serialize)]
pub struct ShowJson<'a> {
    pub lane: &'a str,
    pub tier: frank_panel_wire::LaneTier,
    pub state: &'a str,
    pub workflow: Option<&'a WorkflowVerdict>,
    /// The model the lane last ran on, or null before its first model call.
    pub model: Option<String>,
    /// The per-seat model grants set on the lane's tree. Empty is omitted.
    #[serde(rename = "modelGrants", skip_serializing_if = "BTreeMap::is_empty")]
    pub model_grants: BTreeMap<String, String>,
    /// The lane's session file, or null for a lane whose chat was never built: a lane a peer runs.
    pub transcript: Option<&'a Path>,
    /// The text `frank lane show --report` prints: a settled lane's accepted hand-in, else its last reply. Null when it has none.
    pub report: Option<&'a str>,
    /// Why the lane ended without finishing, as the row carries it. Null when it has none, except a
    /// `failed` lane never carries null here: `show_json` substitutes `(empty error)` for a legacy
    /// row whose error is missing or blank.
    pub error: Option<&'a str>,
    /// The object the lane's `yield` submitted, whole. Absent when the lane yielded none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<&'a serde_json::Value>,
}

/// `frank lane show --report --json`.
#[derive(Serialize)]
pub struct ReportJson<'a> {
    pub lane: &'a str,
    /// The text `frank lane show --report` prints, unpaged: a settled lane's accepted hand-in, else its last reply.
    pub report: &'a str,
}

/// `frank lane send --json` and `frank lane cancel --json`: `op` is `sent` or `cancelled`.
#[derive(Serialize)]
pub struct AckJson<'a> {
    pub lane: &'a str,
    pub op: &'a str,
}

/// One lane `frank lane revive --batch` could not continue, with the daemon's reason.
#[derive(Serialize)]
pub struct RefusedJson<'a> {
    pub lane: &'a str,
    pub reason: &'a str,
}

/// `frank lane revive --batch --json`: how many lanes it tried, the ones now running, and the rest.
#[derive(Serialize)]
pub struct BatchJson<'a> {
    pub total: usize,
    pub revived: Vec<&'a str>,
    pub refused: Vec<RefusedJson<'a>>,
}
