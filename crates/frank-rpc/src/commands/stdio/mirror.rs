use crate::protocol::*;
use serde::{Deserialize, Serialize};

/// The whole read view a client mirrors: session identity, model, thinking level, the messages,
/// the leaf, the jobs, the templates, the extension commands and the model catalog. One round
/// trip, so a client refresh is one request. `builtin` is the client's slash-command names,
/// which an extension command may not shadow. `parts` names the transcript views beyond the
/// base ones ([`MirrorParts`]): a client that draws none of them does not pay for them.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mirror {
    #[serde(default)]
    pub builtin: Vec<String>,
    /// Absent means every part, so a client that asks for nothing in particular gets the whole
    /// view it has always got.
    #[serde(default)]
    pub parts: MirrorParts,
    /// The byte budget for the base `messages` window. Absent means the daemon's
    /// `rpc.mirrorMaxBytes`; the daemon never raises it above that cap (see window.rs `page`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}
