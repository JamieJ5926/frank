//! The paths one range of commits changes.

use std::path::Path;

use anyhow::Result;

use crate::git::Git;

#[derive(Debug, Clone)]
pub struct Change {
    pub paths: Vec<String>,
}

impl Change {
    /// The paths that differ between `base` and `head`, renames counted on both sides.
    /// Uses `-z` so git never C-quotes non-ASCII or special paths.
    pub fn read(git: &Git, repo: &Path, base: &str, head: &str) -> Result<Self> {
        let out = git.run(repo, &["diff", "-z", "--name-only", "--no-renames", base, head])?;
        if !out.status.success() {
            anyhow::bail!(
                "git diff -z --name-only --no-renames failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let paths = out
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        Ok(Self { paths })
    }
}
