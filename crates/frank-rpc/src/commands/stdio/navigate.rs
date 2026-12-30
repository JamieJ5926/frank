use serde::{Deserialize, Serialize};

/// Moves the leaf to `entry_id`, as pi `navigateTree` does. A user message moves the leaf to its
/// parent and its text comes back for the input box.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Navigate {
    pub entry_id: String,
}
