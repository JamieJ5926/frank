use serde::{Deserialize, Serialize};

/// `/rewind`: moves the leaf back `turns` user turns.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rewind {
    pub turns: usize,
}
