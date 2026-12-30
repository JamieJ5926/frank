//! The install gate `frank update` runs before building: the ledger it reads, the newest
//! verdict row for a build, and the rows a refusal or a successful install append.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::update::{self, Update};

/// The install-verify ledger the install gate reads, or None when the gate is off. `tools/install-verify.sh` sets
/// FRANK_INSTALL_VERIFY_RUN on its own `frank update`, so the verifier is never gated by itself. Otherwise a non-empty
/// INSTALL_VERIFY_LEDGER names the ledger; unset or empty falls back to the default ledger in the update repo.
/// A path that is not an existing file leaves the gate off (the null device is not a file).
pub(crate) fn install_gate_ledger(target: &Update) -> Option<PathBuf> {
    if std::env::var_os("FRANK_INSTALL_VERIFY_RUN").is_some_and(|run| !run.is_empty()) {
        return None;
    }
    let ledger = match std::env::var_os("INSTALL_VERIFY_LEDGER").filter(|ledger| !ledger.is_empty()) {
        Some(ledger) => PathBuf::from(ledger),
        None => default_install_ledger(&target.repo),
    };
    ledger.is_file().then_some(ledger)
}

/// The default install-verify ledger for `repo`: `notes/Plan/last-install.txt` under the parent of the repo's git
/// common dir, the path `tools/install-verify.sh` resolves by default, so every worktree of the repo reads the one
/// ledger. A repo whose common dir cannot be read falls back to `repo` itself.
pub(crate) fn default_install_ledger(repo: &Path) -> PathBuf {
    let root = update::git_text(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .ok()
        .and_then(|text| PathBuf::from(text.trim()).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| repo.to_path_buf());
    root.join("vault").join("Plan").join("last-install.txt")
}

/// The newest ledger row that judges `built`: the last line, in file order, whose column 3 is the build's sha
/// prefix and whose column 4 is PASS, FAIL or STALE. AFTER/SKIP/MANUAL and other rows are ignored, so an older
/// PASS only wins when it is still the newest verdict. Rows are `ts old new KIND ...`.
pub(crate) fn newest_verdict_row(ledger: &Path, built: &str) -> Result<Option<String>> {
    let text = fs::read_to_string(ledger).with_context(|| format!("read {}", ledger.display()))?;
    Ok(text
        .lines()
        .filter(|line| {
            let mut columns = line.split_whitespace();
            let new = columns.nth(2);
            let verdict = columns.next();
            new.is_some_and(|new| built.starts_with(new)) && matches!(verdict, Some("PASS" | "FAIL" | "STALE"))
        })
        .next_back()
        .map(str::to_owned))
}

/// Refuses a pinned `--sha` install of `built` whose newest verdict is not PASS (or absent): prints the exact
/// ledger line read (or that there is none), appends one FAIL row naming the refused sha and the verdict read,
/// and returns 1 with the installed build untouched. The refusal row's free text carries no ` PASS `, so
/// `installed_skip_newest` in tools/install-verify.sh, which greps ` PASS `, cannot read a refusal as a pass.
///
/// A branch-head run with no PASS row is not refused here: `frank update` hands it to tools/install-verify.sh.
pub(crate) fn refuse_install(ledger: &Path, installed: Option<&str>, built: &str, row: Option<&str>) -> u8 {
    let (verdict, read) = match row {
        Some(row) => {
            let verdict = row.split_whitespace().nth(3).unwrap_or("unknown");
            (verdict, format!("newest verdict row for {} in {}: {row}", short_sha(built), ledger.display()))
        }
        None => ("none", format!("no verdict row for {} in {}", short_sha(built), ledger.display())),
    };
    eprintln!("frank: install refused: {read}; nothing installed");
    let line = format!(
        "{} {} {} FAIL install-verify: frank update refused this build: the newest verdict for it is {verdict}, not a verified install; nothing installed",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        installed.map_or("unknown", short_sha),
        short_sha(built),
    );
    if let Err(error) = OpenOptions::new().create(true).append(true).open(ledger).and_then(|mut file| writeln!(file, "{line}")) {
        eprintln!("frank: cannot append to {}: {error:#}", ledger.display());
    }
    1
}

/// Appends the row a successful normal-path install leaves in the ledger the gate read: INSTALLED, never a verdict
/// word, so it cannot satisfy the gate or read as a verified install.
pub(crate) fn append_installed_row(ledger: &Path, installed: Option<&str>, built: &str) {
    let line = format!(
        "{} {} {} INSTALLED install-verify: frank update installed ver={}",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        installed.map_or("unknown", short_sha),
        short_sha(built),
        short_sha(built),
    );
    if let Err(error) = OpenOptions::new().create(true).append(true).open(ledger).and_then(|mut file| writeln!(file, "{line}")) {
        eprintln!("frank: cannot append to {}: {error:#}", ledger.display());
    }
}

/// The 8-char prefix a ledger row names a sha by.
fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}
