use serde::{Deserialize, Serialize};

/// The text of the placing machine's knowledge base map, sent by the placing daemon to a machine it
/// places a lane on. The receiver writes `<agent_dir>/kb-received/MAP.md`, which its `kb` tool reads when
/// its own `kb.dir` is empty, and answers `ServerMsg::Ok`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutKbMap {
    pub text: String,
}
