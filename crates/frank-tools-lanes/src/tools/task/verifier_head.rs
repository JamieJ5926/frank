//! The git reads behind a `task` call's verifier items. Each git call blocks, so none may run on the
//! daemon's loop thread.

use std::path::Path;

use frank_archive::session_archive::{full_sha_in, head_sha_of};

use super::brief_check;
use super::params::{TaskItem, head_other_than, non_empty};

/// The commits a verifier item starts from, read with git before its child starts.
#[derive(Default)]
pub(super) struct VerifierHead {
    /// The one head the brief names.
    pub(super) target: Option<String>,
    /// Set when the brief names commits and none was picked: the directory's HEAD, whether none was
    /// left, and the commits named.
    pub(super) unpicked: Option<(Option<String>, bool, Vec<String>)>,
    /// The commit checked out in the directory and the named head, when they differ.
    pub(super) stale: Option<(String, String)>,
}

/// An isolated verifier with no `cwd` always gets a worktree from the daemon, so it is told its commit.
pub(super) fn isolated_here(item: &TaskItem) -> bool {
    item.isolated
        && !item.shared
        && non_empty(item.machine.as_deref()).is_none()
        && non_empty(item.cwd.as_deref()).is_none()
}

/// Reads `item`'s verifier head from `text`, its brief, in `cwd`. Runs git: call off the loop thread.
pub(super) fn verifier_head(item: &TaskItem, cwd: &Path, text: &str) -> VerifierHead {
    // A verifier's brief may name several commits, so `head_sha_of`'s first match is not trusted there:
    // the head is the one named commit left after dropping those another named one or origin's default
    // branch contains. Several left, or none, pick nothing, whatever the directory's HEAD is.
    let mut unpicked = None;
    let named = named_commits(cwd, text);
    let mut target = if named.is_empty() {
        head_sha_of(text).ok().flatten()
    } else {
        let mut newest = newest_commits(cwd, &named);
        if newest.len() == 1 {
            newest.pop()
        } else {
            let none_left = newest.is_empty();
            unpicked = Some((full_sha_in(cwd, "HEAD"), none_left, if none_left { named } else { newest }));
            None
        }
    };
    // The one commit the brief names, dropped only because origin's default branch holds it, is its head.
    if isolated_here(item) && matches!(&unpicked, Some((_, true, named)) if named.len() == 1) {
        target = unpicked.take().and_then(|(_, _, mut named)| named.pop());
    }
    // A verifier with no `cwd` whose brief names another commit than its directory holds gets its own
    // worktree there.
    let stale = target
        .as_deref()
        .filter(|_| non_empty(item.cwd.as_deref()).is_none())
        .and_then(|sha| Some((head_other_than(cwd, sha)?, sha.to_owned())));
    VerifierHead { target, unpicked, stale }
}

/// The full shas of the commits `brief` names that exist in `dir`'s clone, each once, in the order
/// named: every maximal ASCII-alphanumeric run of 7 to 40 characters that is all hex.
pub fn named_commits(dir: &Path, brief: &str) -> Vec<String> {
    let mut tokens: Vec<&str> = Vec::new();
    let mut named: Vec<String> = Vec::new();
    for token in brief.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !(7..=40).contains(&token.len())
            || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
            || tokens.contains(&token)
        {
            continue;
        }
        tokens.push(token);
        if let Some(full) = full_sha_in(dir, token)
            && !named.contains(&full)
        {
            named.push(full);
        }
    }
    named
}

/// The commits of `named` that neither another named one nor `dir`'s `origin/HEAD` contains; all of
/// `named` when git does not answer.
fn newest_commits(dir: &Path, named: &[String]) -> Vec<String> {
    let trunk = full_sha_in(dir, "origin/HEAD");
    let mut args = vec!["merge-base", "--independent"];
    args.extend(named.iter().map(String::as_str));
    args.extend(trunk.as_deref());
    let Some(out) = brief_check::git(dir, &args) else { return named.to_vec() };
    let out = String::from_utf8_lossy(&out);
    named.iter().filter(|sha| Some(*sha) != trunk.as_ref() && out.lines().any(|line| line == sha.as_str())).cloned().collect()
}
