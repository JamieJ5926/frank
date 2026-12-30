use serde::{Deserialize, Serialize};

/// One provider login, as its store file's JSON (`frank_ai::oauth::store::encode`), that a machine
/// ships to a peer so the peer's lanes run on the same login. The daemon writes it to its own store
/// and answers `ServerMsg::Ok`. It holds tokens, so `Debug` never prints it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PutLogin {
    pub json: String,
}

impl std::fmt::Debug for PutLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PutLogin { json: <redacted> }")
    }
}
