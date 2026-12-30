//! The alias names hook authors write for Frank's tools. A hook file matches a tool by the alias
//! its author wrote, so the bus reads each Frank tool name through `alias` before it matches.
//!
//! Only names come across. Old Frank also mapped argument names (`argv` to `command`), but v2's
//! bash tool already takes `command`, so there is nothing to map and a hook sees the arguments as
//! Frank built them.
//!
//! v2 names these tools `bash` and `task` already, so this table exists for hooks written against
//! the names an earlier hook runner used.

/// The alias a hook author writes, for a Frank tool name. `None` keeps the name.
pub fn alias(name: &str) -> Option<&'static str> {
    match name {
        "run" | "shell_run" => Some("bash"),
        "run_subagents" => Some("task"),
        _ => None,
    }
}
