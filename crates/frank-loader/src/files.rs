//! The five files a role folder holds, read from disk and parsed into [`crate::role::RoleDir`].
//!
//! The readers live here so the folder walk, the merge rules and the seat's frontmatter parser
//! never spell a file name themselves. A missing TOML file is an unset layer. A missing `agent.md`
//! is an unset text too: a variant folder that extends a base seat may hold only TOML files.

use std::io::ErrorKind;
use std::path::Path;

use crate::role::RoleDir;

/// The five files a role folder may hold, in load order.
pub const ROLE_FILES: [&str; 5] = [
    "agent.md",
    "role.toml",
    "tools.toml",
    "skills.toml",
    "extensions.toml",
];

/// The values a `role.toml` `deliverable` key may hold.
pub const DELIVERABLE_NAMES: [&str; 5] = ["code", "vault", "verify", "research", "pr"];

/// Refuses a `deliverable` outside [`DELIVERABLE_NAMES`], naming the `role.toml` under `dir`.
pub(crate) fn check_deliverable(value: Option<&str>, dir: &Path) -> Result<(), String> {
    match value {
        Some(value) if !DELIVERABLE_NAMES.contains(&value) => Err(format!(
            "{}: unknown deliverable {value:?}; valid values: {}",
            dir.join("role.toml").display(),
            DELIVERABLE_NAMES.join(", ")
        )),
        _ => Ok(()),
    }
}

/// One role folder's file texts, as read from disk or from the shipped tree.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RoleTexts {
    pub agent: String,
    pub role: String,
    pub tools: String,
    pub skills: String,
    pub extensions: String,
}

impl RoleTexts {
    /// The four TOML layers, parsed. `label` names the folder in the error text.
    pub fn parse(&self) -> Result<RoleDir, String> {
        RoleDir::from_strs(&self.role, &self.tools, &self.skills, &self.extensions)
            .map_err(|error| format!("parse role folder {error}"))
    }
}

/// Reads the five files under `dir`. Each file may be absent; an absent file reads as empty text.
pub fn read(dir: &Path) -> Result<RoleTexts, String> {
    Ok(RoleTexts {
        agent: read_optional(&dir.join("agent.md"))?,
        role: read_optional(&dir.join("role.toml"))?,
        tools: read_optional(&dir.join("tools.toml"))?,
        skills: read_optional(&dir.join("skills.toml"))?,
        extensions: read_optional(&dir.join("extensions.toml"))?,
    })
}

fn read_optional(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("read {}: {error}", path.display())),
    }
}
