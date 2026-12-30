use std::collections::BTreeSet;
use std::path::Path;
use anyhow::{Context, bail};

/// What the review requirement reads: the paths a lane's own commits change, the ids of its direct
/// reviewer children, and the path prefixes whose change the user sees.
pub struct ReviewSubject<'a> {
    pub changed: &'a [String],
    pub reviewers: &'a [String],
    pub ui_paths: &'a [String],
}

/// The outcome of the review requirement. `Missing` is the one gap.
pub enum Review {
    Reviewers(Vec<String>),
    NotNeeded(String),
    Missing {
        touched: Vec<String>,
        reason: String,
    },
}

impl Review {
    /// The `review:` line `frank lane check` prints.
    pub fn line(&self) -> String {
        match self {
            Self::Reviewers(ids) => format!("review: {}", ids.join(", ")),
            Self::NotNeeded(why) => format!("review: none needed ({why})"),
            Self::Missing { touched, .. } => format!("review: MISSING ({})", touched.join(", ")),
        }
    }

    pub fn missing(&self) -> bool {
        matches!(self, Self::Missing { .. })
    }
}

/// The crate a changed path belongs to: the directory under `crates/` when a `/` follows it. A file
/// directly under `crates/` belongs to no crate.
fn crate_of(path: &str) -> Option<&str> {
    path.strip_prefix("crates/")?
        .split_once('/')
        .map(|(name, _)| name)
}

/// A lane with reviewer children is reviewed by them. Otherwise a change that crosses crates or
/// touches a path the user sees needs a reviewer, and any other change needs none.
pub fn review(subject: &ReviewSubject<'_>) -> Review {
    if !subject.reviewers.is_empty() {
        return Review::Reviewers(subject.reviewers.to_vec());
    }
    let crates: BTreeSet<&str> = subject
        .changed
        .iter()
        .filter_map(|path| crate_of(path))
        .collect();
    let ui: Vec<String> = subject
        .changed
        .iter()
        .filter(|path| {
            subject
                .ui_paths
                .iter()
                .any(|prefix| path.starts_with(prefix.as_str()))
        })
        .cloned()
        .collect();
    if crates.len() > 1 || !ui.is_empty() {
        let mut rules = Vec::new();
        if crates.len() > 1 {
            rules.push("two or more crates");
        }
        if !ui.is_empty() {
            rules.push("a change under lanes.reviewPaths");
        }
        // A UI path that belongs to a crate is already named by that crate.
        let mut touched: Vec<String> = crates.into_iter().map(str::to_string).collect();
        touched.extend(ui.into_iter().filter(|path| crate_of(path).is_none()));
        return Review::Missing {
            touched,
            reason: rules.join(" and "),
        };
    }
    Review::NotNeeded(
        if crates.is_empty() {
            "no crate touched"
        } else {
            "one crate, no UI path"
        }
        .to_string(),
    )
}

/// The distinct files the commits in `base..head` change, merges skipped. A merge of the base into
/// the lane adds no files here, so the base's own changes never count against the lane. Renames are
/// not detected: a moved file counts at both its old and its new path, so both crates are seen.
fn changed_paths(cwd: &Path, base: &str, head: &str) -> anyhow::Result<Vec<String>> {
    // A head already in the base has an empty `base..head`, which would read as a change that
    // touches nothing. Its own commits are gone from this range, so say so instead.
    let in_base = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["merge-base", "--is-ancestor", head, base])
        .output()
        .context("running git merge-base")?;
    if in_base.status.success() {
        bail!("{head} is already in {base}: the lane's own commits cannot be listed");
    }
    let range = format!("{base}..{head}");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "log",
            "--no-merges",
            "--no-renames",
            "--name-only",
            "-z",
            "--format=",
            range.as_str(),
        ])
        .output()
        .context("running git log")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    // `-z` keeps a path git would quote (a non-ASCII name) as it is, one NUL-terminated name each.
    let files: BTreeSet<String> = String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    Ok(files.into_iter().collect())
}

/// The requirement of `head`, the files its own commits change from `base`, read in `cwd`; the git
/// read runs only when no reviewer is named.
pub fn review_of_head(
    cwd: &Path,
    base: &str,
    head: &str,
    reviewers: &[String],
    ui_paths: &[String],
) -> anyhow::Result<Review> {
    let changed = if reviewers.is_empty() {
        changed_paths(cwd, base, head)?
    } else {
        Vec::new()
    };
    Ok(review(&ReviewSubject {
        changed: &changed,
        reviewers,
        ui_paths,
    }))
}
