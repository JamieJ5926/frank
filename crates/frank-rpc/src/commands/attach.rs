use serde::{Deserialize, Serialize};

/// Binds this connection to one session the daemon already holds, by descriptor id. Answered by
/// `ServerMsg::Attached`, as `Open` is, so a client binds once and then follows its events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attach {
    pub session: String,
    /// The client's build sha, so the daemon can tell which build each attached chat runs. Absent
    /// from a client that does not report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The byte budget of the transcript window the attach reply carries. Absent from a client that
    /// does not send it, and the daemon then uses its own cap as today. The wire key is `maxBytes`,
    /// as `open` and `mirror` spell it; `max_bytes` is still read.
    #[serde(
        default,
        rename = "maxBytes",
        alias = "max_bytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_bytes: Option<usize>,
    /// The chat screen attached. A held session recorded under `printProfile` moves to `activeProfile`
    /// for an interactive attach, as an interactive open does (docs/rpc.md, minor 49).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// A print run attached: the chat the daemon builds for a not-yet-built session runs with print
    /// isolation (no root mount, no todo reminders, no workspace todo), as the run that opened the
    /// session in process would. Only the headless print run sends it (minor 57).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub print: bool,
}

