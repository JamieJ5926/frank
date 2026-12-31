use serde::{Deserialize, Serialize};

/// `/undo`: puts back the files the last turn changed. `redo` puts the turn's versions back instead.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Undo {
    #[serde(default)]
    pub redo: bool,
}
