use serde::{Deserialize, Serialize};

/// `/btw`: a side question answered from a snapshot of the live context. On the daemon it
/// starts beside a running turn and answers with `ServerMsg::Btw`, so the reply to this
/// command says only that the question started.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Btw {
    pub question: String,
}
