use std::path::Path;

use crate::ledger::{StepRow, flush_steps, timed_step};
use crate::refusal::{Refusal, failed};
use crate::settings::Settings;

/// Refuses a head whose commits were not stamped with `gate.identity`: enumerates `trunk..HEAD` and refuses the first
/// commit whose author or committer name or email differs from the identity, naming its sha, its actual identity and the
/// expected one. Fields are separated by the unit separator `%x1f` (a NUL in argv is rejected by `Command`). No identity
/// in the trunk's settings skips the check, inheriting the global git identity as before.
pub(crate) fn refuse_foreign_identity(repo: &Path, settings: &Settings) -> Result<(), Refusal> {
    let Some(identity) = &settings.identity else { return Ok(()) };
    let range = format!("{}..HEAD", settings.trunk_ref());
    let log = settings.git.text(repo, &["log", "--format=%H%x1f%an%x1f%ae%x1f%cn%x1f%ce", &range]).map_err(failed)?;
    let expected = format!("{} <{}>", identity.name, identity.email);
    for line in log.lines() {
        let mut fields = line.split('\x1f');
        let (Some(sha), Some(author_name), Some(author_email), Some(committer_name), Some(committer_email)) =
            (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(Refusal::Failed(format!("git log identity line is malformed: {line}")));
        };
        // Exactly five fields: a sixth field (a crafted name or email carrying the separator)
        // makes the line malformed, refused on the same path rather than judged field by field.
        if fields.next().is_some() {
            return Err(Refusal::Failed(format!("git log identity line is malformed: {line}")));
        }
        let author = format!("{author_name} <{author_email}>");
        if author != expected {
            return Err(Refusal::Identity(format!("commit {sha} author is {author}, expected {expected}")));
        }
        let committer = format!("{committer_name} <{committer_email}>");
        if committer != expected {
            return Err(Refusal::Identity(format!("commit {sha} committer is {committer}, expected {expected}")));
        }
    }
    Ok(())
}

/// Times `refuse_foreign_identity` as the `identity` step and, on refusal, flushes the step rows so the FAIL row
/// reaches `data/gate-steps.tsv` before the refusal propagates. A flush failure is surfaced on stderr, never
/// replaces the refusal.
pub(crate) fn timed_refuse_foreign_identity(
    rows: &mut Vec<StepRow>,
    repo: &Path,
    settings: &Settings,
    run_id: &str,
    branch: &str,
    head: &str,
) -> Result<(), Refusal> {
    if let Err(e) = timed_step(rows, "identity", || refuse_foreign_identity(repo, settings)) {
        if let Err(flush_err) = flush_steps(run_id, branch, head, rows) {
            eprintln!("gate: flushing the identity refusal's step rows failed: {flush_err}");
        }
        return Err(e);
    }
    Ok(())
}
