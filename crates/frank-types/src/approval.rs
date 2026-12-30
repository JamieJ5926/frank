//! Tool approval modes and per-tool policies: the names `tools.approvalMode` and `tools.approval` take.

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Every tool that can read or write outside the session asks, reads and web fetches included.
    /// `todo`, `ask` and `yield` touch only the session and run free.
    AlwaysAsk,
    /// Reads and file writes run free, every execution-tier call asks.
    Write,
    /// The shipped default: work inside the project folder runs with no question. Writing outside it,
    /// deleting many files, publishing, sending or using the network asks first. `bash` runs in the OS
    /// box when one is on, and an approved call that leaves the project then runs without it. With the
    /// box off, `bash` and `eval` ask before each run.
    #[default]
    Project,
    Yolo,
}

impl ApprovalMode {
    /// The canonical `--approval-mode` / `tools.approvalMode` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AlwaysAsk => "always-ask",
            Self::Write => "write",
            Self::Project => "project",
            Self::Yolo => "yolo",
        }
    }

    /// The mode a canonical name names, or `None` when the name is none of them. For a stored
    /// row, where an unknown name must not silently widen to the most permissive mode.
    pub fn known(name: &str) -> Option<Self> {
        match name {
            "always-ask" => Some(Self::AlwaysAsk),
            "write" => Some(Self::Write),
            "project" => Some(Self::Project),
            "yolo" => Some(Self::Yolo),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalPolicy {
    Allow,
    Deny,
    Prompt,
}
