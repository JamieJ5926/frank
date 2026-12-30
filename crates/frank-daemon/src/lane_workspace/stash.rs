use super::{GitError, first_operand};

/// Refuses `git stash` before spawn: the stash reflog is repo-global even from a worktree.
/// Configured aliases that expand to stash are not seen here.
pub(super) fn refuse_if_stash(args: &[&str]) -> Result<(), GitError> {
    if first_operand(args) == Some("stash") {
        return Err(GitError::StashRefused);
    }
    Ok(())
}
