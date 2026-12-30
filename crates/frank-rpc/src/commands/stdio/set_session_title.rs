use serde::{Deserialize, Serialize};

/// `/title` and `/name`: sets the session title, cut to `session.titleMaxChars`, and answers
/// the text it stored.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSessionTitle {
    pub text: String,
}
