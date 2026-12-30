//! The gate's green record: `refs/gate/green/<head>`, the proof that a head passed the gate. Both gates
//! push it (`frank-factory gate` and `tools/land-branch.sh`); `frank-factory gate` also mirrors it locally.

use crate::claim_check::{ClaimVerdict, RefuseReason, git_at};
use std::collections::HashSet;
use std::path::Path;

/// Whether `head`, a full sha, has its green record in `repo` or on its origin. `Err` names why it
/// does not: the local ref is absent, and origin either has no such ref (exit 2) or failed, with the
/// exit code and the first line git wrote to stderr (or the spawn error when git did not run).
pub fn held(repo: &Path, head: &str) -> Result<(), String> {
    let record = format!("refs/gate/green/{head}");
    let local = match git_at(repo, &["rev-parse", "--verify", "--quiet", &record]) {
        Ok(out) if out.status.success() => return Ok(()),
        Ok(_) => "local ref absent".to_owned(),
        Err(error) => format!("local check did not run: {error}"),
    };
    match git_at(repo, &["ls-remote", "--exit-code", "origin", &record]) {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let code = out
                .status
                .code()
                .map_or_else(|| "killed by signal".to_owned(), |c| format!("exit {c}"));
            let first = String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned();
            let why = if first.is_empty() { code } else { format!("{code}: {first}") };
            Err(format!("{local}; origin ls-remote {why}"))
        }
        Err(error) => Err(format!("{local}; origin ls-remote did not run: {error}")),
    }
}

/// `NoGateRun` refusals a child takes back before the next one ends it.
pub const NO_GATE_RUN_RETRIES: u32 = 2;

/// The tool error for a `NoGateRun` refusal of `sha`: it names the green shas in `repo` that are ancestors of
/// `head`, newest first, so the child can claim one. `None` for every other verdict.
pub fn no_gate_run_text(repo: &Path, head: &str, sha: &str, verdict: &ClaimVerdict) -> Option<String> {
    if !matches!(verdict, ClaimVerdict::Refuse { reason: RefuseReason::NoGateRun(_), .. }) {
        return None;
    }
    let green = match green_ancestors(repo, head) {
        Ok(shas) if shas.is_empty() => "none".to_owned(),
        Ok(shas) => shas.join(", "),
        Err(error) => format!("unknown ({error})"),
    };
    Some(format!(
        "yield rejected the result: {verdict} The refused sha is {sha}. Green shas on this branch, newest first: \
         {green}. claim the sha the gate printed, or run the gate again. The turn continues: call yield again \
         with a real READY <sha>."
    ))
}

/// The shas with a green record in `repo` that are ancestors of `head`, newest record first.
fn green_ancestors(repo: &Path, head: &str) -> std::io::Result<Vec<String>> {
    let out = git_at(
        repo,
        &["for-each-ref", "--sort=-committerdate", "--format=%(refname)", "refs/gate/green/"],
    )?;
    if !out.status.success() {
        return Err(std::io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    let greens = green_shas(&String::from_utf8_lossy(&out.stdout));
    // Record commits are parentless, so the ref target cannot answer ancestry; the ref name holds the gated sha.
    let history = git_at(repo, &["rev-list", head])?;
    if history.status.success() {
        let ancestors: HashSet<String> =
            String::from_utf8_lossy(&history.stdout).lines().map(str::to_owned).collect();
        return Ok(greens.into_iter().filter(|sha| ancestors.contains(sha)).collect());
    }
    // git cannot list the history of a head it cannot resolve. The per-ref check below then skips every
    // record and answers "none", which is what the gate has always said for such a head.
    let mut shas = Vec::new();
    for sha in greens {
        if git_at(repo, &["merge-base", "--is-ancestor", &sha, head])?.status.success() {
            shas.push(sha);
        }
    }
    Ok(shas)
}

/// The shas named by `for-each-ref` output lines; any line without the green prefix is not a record.
fn green_shas(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|record| record.strip_prefix("refs/gate/green/"))
        .map(str::to_owned)
        .collect()
}
