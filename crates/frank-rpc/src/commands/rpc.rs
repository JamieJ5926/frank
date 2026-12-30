use serde::{Deserialize, Serialize};

/// One stdio `RpcCommand` line, run against the bound session. Answered by `ServerMsg::Rpc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rpc {
    pub command: String,
}
