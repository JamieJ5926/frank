//! The questions the `ask` tool puts to the user and the answers they give. The daemon carries these
//! on its `ask` and `answer` ops, so the RPC crate names them here. The request that holds the
//! reply channel stays in frank-tools-lanes::tools::ask.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub id: String,
    pub question: String,
    pub options: Vec<AskOption>,
    #[serde(default)]
    pub multi: bool,
    #[serde(default)]
    pub recommended: Option<usize>,
    /// One or two plain sentences on why the question is asked and what it decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// One picture to help answer it; its path is absolute once the ask is raised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<AskPicture>,
    /// One file to read with the question; its path is absolute once the ask is raised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<AskRead>,
}

/// A picture shown with an ask question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskPicture {
    pub path: String,
    /// A short caption shown under the picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// A file to read shown with an ask question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRead {
    pub path: String,
    /// A short caption shown with the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

impl Question {
    /// `recommended` when it names an existing option; an out-of-range index is ignored.
    pub fn recommended_index(&self) -> Option<usize> {
        self.recommended.filter(|&index| index < self.options.len())
    }

    /// The question without the optional `detail`, `picture` and `read` added at protocol minors 77 and 78, for a
    /// client whose hello names a lower minor: that client's `Question` refuses them as unknown fields.
    pub fn without_extras(mut self) -> Self {
        self.detail = None;
        self.picture = None;
        self.read = None;
        self
    }

    /// The question without the optional `read` added at protocol minor 78, for a client whose hello names a
    /// lower minor: that client's `Question` refuses it as an unknown field.
    pub fn without_read(mut self) -> Self {
        self.read = None;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub selected: Vec<String>,
    pub custom: Option<String>,
}
