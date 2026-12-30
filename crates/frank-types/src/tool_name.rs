//! The name of a built-in tool. The set of names is closed by the tool registry's lookup in
//! `frank-tools`, not by this type, so a new tool adds no variant here.

/// A tool's wire name. Each tool's file holds its own `NAME` constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolName(&'static str);

impl ToolName {
    pub const fn new(name: &'static str) -> Self {
        // #526: reject empty names at the boundary, matching frank_contracts ("tool name must not be empty").
        assert!(!name.is_empty(), "tool name must not be empty");
        Self(name)
    }

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}
