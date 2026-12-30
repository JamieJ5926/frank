use std::path::Path;

use frank_types::hook::{HookEvent, HookInput};

/// A tool-name pattern a hook file asks for. A trailing `*` is a prefix wildcard, and any other
/// pattern matches its name exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matcher {
    pattern: String,
}

impl Matcher {
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
        }
    }

    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// `*` matches any name, a trailing `*` is a prefix wildcard, otherwise exact.
    pub fn matches_tool(&self, name: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => self.pattern == name,
        }
    }

    /// The matcher a hook file's basename asks for: `bash.ts` -> `bash`, `*.ts` -> `*`,
    /// `bash.opencode.ts` -> `bash`.
    pub fn from_file_name(name: &str) -> Self {
        if let Some(stem) = name.strip_suffix(".opencode.ts") {
            return Self::new(stem);
        }
        let stem = Path::new(name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(name);
        Self::new(stem)
    }
}

/// The matchers one hook shares for one event. An empty list matches every tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcherGroup {
    pub event: HookEvent,
    pub matchers: Vec<Matcher>,
}

impl MatcherGroup {
    pub fn new(event: HookEvent, matchers: Vec<Matcher>) -> Self {
        Self { event, matchers }
    }

    /// False on a different event. Tool events match on the tool's name; the other events have
    /// no tool to match, so the event alone decides.
    pub fn matches(&self, input: &HookInput) -> bool {
        if input.event() != self.event {
            return false;
        }
        let tool_name = match input {
            HookInput::PreToolUse(pre) => &pre.tool_call.name,
            HookInput::PostToolUse(post) => &post.tool_call.name,
            _ => return true,
        };
        self.matchers.is_empty()
            || self
                .matchers
                .iter()
                .any(|matcher| matcher.matches_tool(tool_name))
    }
}
