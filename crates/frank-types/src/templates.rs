use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTemplate {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    /// The body after the frontmatter, trimmed when the file has a frontmatter block. Without one,
    /// the whole file text with line endings normalized to LF and any byte-order mark removed.
    pub content: String,
    /// As discovered, not canonicalized.
    pub file_path: PathBuf,
}
