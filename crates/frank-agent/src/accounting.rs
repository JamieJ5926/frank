//! Tool-call accounting: what one call does to the world.
//! The loop records the class on every tool result (`callClass` in its details), so a transcript
//! says whether a run wrote anything without re-reading the tools.

use frank_types::JsonObject;

/// How one tool call changes the world, as the transcript records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallClass {
    Mutating,
    ReadOnly,
    Unknown,
}

impl CallClass {
    /// The spelling the transcript's `callClass` field carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mutating => "mutating",
            Self::ReadOnly => "read-only",
            Self::Unknown => "unknown",
        }
    }
}

/// Classifies one call by its tool name. An `mcp__` tool is Unknown, since a server's tool says
/// nothing here about what it does; so is a name this table does not know. `args` is accepted for
/// argument-sensitive rules and is not read today.
pub fn classify(name: &str, _args: &JsonObject) -> CallClass {
    match name {
        "write" | "edit" => CallClass::Mutating,
        "read" | "grep" | "find" | "ls" | "webfetch" => CallClass::ReadOnly,
        // `eval` lands here on purpose: a cell runs arbitrary code that may or may not call write
        // tools, so neither ReadOnly nor Mutating is true of every call.
        _ => CallClass::Unknown,
    }
}
