use std::path::Path;

/// The archive blocker on any of `heads` (the actual tip and the walked-back reviewed head), as the
/// refusal line `review_hold` returns for the first head with a blocker: `Ok(Some(_))` is a blocking
/// archive review (`refused_review` shape), `Ok(None)` when no archive row blocks — or no archive exists
/// to hold one, which is no evidence against the head. `Err` refuses fail-closed when the archive path
/// could not be resolved, exists but cannot be stated, opened or read, naming `sha8` as
/// `tools/review-gate.sh` exit 2 does. The archive path comes from the caller-resolved settings path on
/// `rule` (`with_archive_result`): the caller's agent dir and `sessionSearch.archivePath`, resolved the
/// settle way.
pub(super) fn archive_blocker(
    rule: &super::ReviewRule,
    heads: &[&str],
    sha8: &str,
    cwd: &Path,
    tip: &str,
    trunk: &str,
) -> Result<Option<String>, String> {
    let refuses = |cause: String| {
        format!("cannot read the archive review rows on {sha8}, so its review is unknown: {cause}")
    };
    if let Some(error) = &rule.archive_error {
        return Err(refuses(error.clone()));
    }
    let Some(path) = &rule.archive else {
        return Ok(None);
    };
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(refuses(error.to_string())),
    }
    let conn = frank_archive::session_archive::open_read_only_at(&path, 0)
        .map_err(|error| refuses(error.to_string()))?;
    // Donor veto first (#499, as in `tools/review-gate.sh` `trunk_merge_donor_veto`): a tip that
    // adds only clean trunk merges above its donor code commit inherits the donor's hold, so a
    // PASS on the tip must not silence a donor FAIL/FINDINGS. A real code commit at the tip is
    // its own donor, and this check passes it through to the head-own rule below unchanged.
    match trunk_merge_donor(cwd, tip, trunk) {
        TrunkMergeDonor::Donor(donor) => {
            let blocker = frank_archive::session_archive::head_review_blocker_donor(&conn, &donor)
                .map_err(|error| refuses(error.to_string()))?;
            if let Some(blocker) = blocker {
                return Ok(Some(super::refused_review(
                    &blocker.lane,
                    &blocker.model,
                    &blocker.word,
                    sha8,
                    &blocker.findings,
                )));
            }
        }
        TrunkMergeDonor::Unreached => {
            return Err(refuses(format!(
                "{tip} is a trunk-merge-only tip, but the donor walk did not reach a donor code commit"
            )));
        }
        TrunkMergeDonor::None => {}
    }
    // Head-own verdicts next: the first head in `heads` (the landing tip) with any decided review
    // row of its own decides alone, ancestor rows consulted only when it has none. An ancestor's
    // PASS therefore clears a row-less tip, and a tip row silences every ancestor, PASS or FAIL
    // alike — except the donor above, whose hold a pure trunk-merge tip inherits.
    // Exact-head blockers outrank ambiguous holds; an ambiguous hold is formatted unlike a reviewer
    // refusal so `held_review_verdict_of` never spends the rework round on it.
    let mut ambiguous_hold: Option<String> = None;
    for (index, head) in heads.iter().enumerate() {
        let has_row = frank_archive::session_archive::head_has_review_row(&conn, head)
            .map_err(|error| refuses(error.to_string()))?;
        if !has_row {
            continue;
        }
        let blocker = if index == 0 {
            frank_archive::session_archive::head_review_blocker(&conn, head)
        } else {
            frank_archive::session_archive::head_review_blocker_fallback(&conn, head)
        }
        .map_err(|error| refuses(error.to_string()))?;
        if let Some(blocker) = blocker {
            return Ok(Some(super::refused_review(
                &blocker.lane,
                &blocker.model,
                &blocker.word,
                sha8,
                &blocker.findings,
            )));
        }
        // Main's ambiguous-hold result stays as an extra hold when the restored call finds no
        // blocker, so main's behaviour survives without overriding an exact-head blocker.
        let outcome = frank_archive::session_archive::head_review_outcome(&conn, head)
            .map_err(|error| refuses(error.to_string()))?;
        if outcome.holds() && ambiguous_hold.is_none() {
            let first = &outcome.ambiguous[0];
            let findings = if first.findings.is_empty() {
                format!(
                    "stored short head {} is shared by {} full identities ({})",
                    first.stored_head,
                    first.identities.len(),
                    first.identities.join(", ")
                )
            } else {
                first.findings.clone()
            };
            if first.word.is_empty() {
                return Err(refuses(format!("ambiguous review head {head}: {findings}")));
            }
            ambiguous_hold = Some(format!(
                "ambiguous review on {sha8}: reviewer {} ({}) recorded VERDICT: {} under stored short head; the short head is shared by more than one full identity so the verdict cannot be attributed to this head and the landing is held: {findings}",
                first.lane, first.model, first.word
            ));
        }
        // The first head with its own review row decides alone; ancestor rows are not consulted.
        break;
    }
    ambiguous_hold.map_or(Ok(None), |hold| Ok(Some(hold)))
}

/// What the first-parent trunk-merge walk from a tip reached, mirroring `trunk_merge_donor_veto`
/// in `tools/review-gate.sh`: the donor code commit below a chain of clean trunk merges,
/// `None` when the tip carries code of its own (or no trunk resolves), and `Unreached` when the
/// bound or a git probe failed before any donor was reached — callers fail closed on it, never
/// reading an intermediate merge as the donor.
enum TrunkMergeDonor {
    Donor(String),
    None,
    Unreached,
}

/// The donor below `tip`: walk first parents while each step is a two-parent merge whose tree
/// `git merge-tree` of its parents reproduces exactly and whose second parent is already on
/// `trunk`. The first commit that is not such a merge is the donor; a tip that is its own donor
/// carries code and has none. Capped at 1000 steps, as the shell walk is.
fn trunk_merge_donor(cwd: &Path, tip: &str, trunk: &str) -> TrunkMergeDonor {
    let trunk_probe = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--verify", "-q", trunk])
        .output();
    if !matches!(trunk_probe, Ok(out) if out.status.success()) {
        return TrunkMergeDonor::None;
    }
    let mut current = tip.to_owned();
    let mut donor_reached = false;
    for _ in 0..1000 {
        match clean_trunk_merge_parent(cwd, &current, trunk) {
            Ok(Some(first)) => current = first,
            Ok(None) => {
                donor_reached = true;
                break;
            }
            Err(()) => return TrunkMergeDonor::Unreached,
        }
    }
    // Bound spent with every step a clean trunk merge (`review-gate.sh:222-232`): the donor was
    // never reached, so fail closed as unread — never name the intermediate merge `current` as the
    // donor, and never return `None` (its verdicts must not pass as the tip's own).
    if !donor_reached {
        return TrunkMergeDonor::Unreached;
    }
    if current == tip {
        TrunkMergeDonor::None
    } else {
        TrunkMergeDonor::Donor(current)
    }
}

/// The first parent of `commit` when it is a clean trunk merge (the step the donor walk continues
/// past), `None` when it is not, and `Err` when a git probe failed rather than answering no — the
/// shell walk's exit-2 case, which callers fail closed on instead of naming an intermediate merge.
fn clean_trunk_merge_parent(cwd: &Path, commit: &str, trunk: &str) -> Result<Option<String>, ()> {
    let Some(line) = super::super::brief_check::git(cwd, &["rev-list", "--parents", "-n1", commit])
    else {
        return Err(());
    };
    let binding = String::from_utf8_lossy(&line);
    let mut parents = binding.split_whitespace();
    let (Some(_), Some(first), Some(second)) = (parents.next(), parents.next(), parents.next())
    else {
        return Ok(None);
    };
    if parents.next().is_some() {
        return Ok(None);
    }
    let ancestor = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["merge-base", "--is-ancestor", second, trunk])
        .output()
        .map_err(|_| ())?;
    match ancestor.status.code() {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => return Err(()),
    }
    // Only a merge-tree rc 0 (reproduced tree) or rc 1 (conflict: a genuine non-clean merge,
    // this merge is the donor) answers the probe; any other rc (128 included) — and a failed
    // tree read — is a git error the walk must fail closed on (`review-gate.sh:207,229-232`),
    // never an `Ok(None)` that names this merge the donor sight unseen.
    let Some(tree) = commit_tree(cwd, commit) else {
        return Err(());
    };
    match git_tree_of_parents(cwd, first, second) {
        Ok(Some(merged)) => Ok((merged == tree).then(|| first.to_owned())),
        Ok(None) => Ok(None),
        Err(()) => Err(()),
    }
}

/// The tree `git merge-tree --write-tree` of two parents prints on its first line: `Ok(Some(_))`
/// on rc 0, `Ok(None)` on rc 1 (a conflict: a genuine non-clean merge, reported as no tree),
/// and `Err` on any other outcome — a spawn failure, a signal death, rc 128 included — so the
/// caller fails closed (`review-gate.sh:207`).
fn git_tree_of_parents(cwd: &Path, first: &str, second: &str) -> Result<Option<String>, ()> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["merge-tree", "--write-tree", first, second])
        .output()
        .map_err(|_| ())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .map(str::to_owned))
    } else if output.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(())
    }
}

/// The tree of `commit` (`<commit>^{tree}`), or `None` when git cannot name it.
fn commit_tree(cwd: &Path, commit: &str) -> Option<String> {
    super::super::brief_check::git(
        cwd,
        &["rev-parse", "-q", "--verify", &format!("{commit}^{{tree}}")],
    )
    .map(|out| String::from_utf8_lossy(&out).trim().to_owned())
}
