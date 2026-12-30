//! The gate's generated-file handling: resolving a merge that conflicts only in tools/generated-files.tsv rows,
//! and refreshing the `ours` rows on the merged tree before the gate checks run. The table is always read from
//! the trunk commit, never from HEAD, so a gated head cannot list its own conflict as generated.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::bounded;
use crate::refusal::{Refusal, failed};
use crate::settings::{Settings, identity_env};

use super::{create_private_dir, path_arg};

/// The keyed fix-ledger merge (canonical source tools/ledger-merge.py), embedded so the gate never reads a helper from the candidate's own tree.
const LEDGER_MERGE: &str = include_str!("../../../../tools/ledger-merge.py");

/// The message of the commit that refreshes generated files when the head already holds the trunk.
const REFRESH_MESSAGE: &str = "Refresh the generated files";

/// Regenerates every `ours` row of the trunk's tools/generated-files.tsv from the tree `clone` holds, stages those
/// paths and any tracked `ours` path the merged table adds under one of the same commands, and commits
/// the result: amended into the merge commit when `merge_made`, else as a fixed commit on top of HEAD. The fixed
/// message, identity and date keep the head the same on every gate run. No commit is made when the regenerated files
/// already match HEAD.
pub(super) fn refresh(clone: &Path, settings: &Settings, trunk: &str, date: &str, merge_made: bool) -> Result<(), Refusal> {
    let git = &settings.git;
    let rows = read_rows(clone, settings, trunk);
    let ours: Vec<&str> = rows.iter().filter(|row| row.1 == "ours").map(|row| row.0.as_str()).collect();
    if ours.is_empty() {
        return Ok(());
    }
    let mut commands: Vec<&str> = Vec::new();
    for row in rows.iter().filter(|row| row.1 == "ours") {
        if !commands.contains(&row.2.as_str()) {
            commands.push(row.2.as_str());
        }
    }
    for command in commands {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", command]).current_dir(clone);
        let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, &format!("regenerate `{command}`")).map_err(failed)?;
        if !out.status.success() {
            return Err(Refusal::Failed(format!("regenerate `{command}` exited {}", out.status)));
        }
    }
    let mut add = vec!["add", "--"];
    add.extend(ours.iter().copied());
    // The merged table only names more outputs of the trunk's commands: a tracked file, never a new command.
    let merged = parse_rows(&fs::read_to_string(clone.join("tools/generated-files.tsv")).unwrap_or_default());
    for (path, kind, command) in &merged {
        if kind != "ours" || ours.contains(&path.as_str()) || !rows.iter().any(|row| row.1 == "ours" && row.2 == *command) {
            continue;
        }
        // Exact output, so a directory or glob in the path column is not taken for a tracked file.
        let tracked = git.run(clone, &["ls-files", "-z", "--", path]).map_err(failed)?;
        if tracked.stdout.strip_suffix(b"\0") == Some(path.as_bytes()) {
            add.push(path);
        }
    }
    git.run(clone, &add).map_err(failed)?;
    if git.ok(clone, &["diff", "--cached", "--quiet"]).map_err(failed)? {
        return Ok(());
    }
    let mut env: Vec<(&str, &String)> = identity_env(settings.identity.as_ref());
    let date = date.to_string();
    env.push(("GIT_AUTHOR_DATE", &date));
    env.push(("GIT_COMMITTER_DATE", &date));
    let args: Vec<&str> = if merge_made { vec!["commit", "--amend", "--no-edit"] } else { vec!["commit", "-m", REFRESH_MESSAGE] };
    let out = git.run_with_env(clone, &args, &env).map_err(failed)?;
    if !out.status.success() {
        return Err(Refusal::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(())
}

/// The paths of the `ours` rows of `trunk:tools/generated-files.tsv`; empty when the table is unreadable.
pub(crate) fn ours_paths(repo: &Path, settings: &Settings, trunk: &str) -> std::collections::BTreeSet<String> {
    read_rows(repo, settings, trunk).into_iter().filter(|row| row.1 == "ours").map(|row| row.0).collect()
}

/// The rows `(path, kind, command)` of `trunk:tools/generated-files.tsv`, header skipped; empty when unreadable.
fn read_rows(clone: &Path, settings: &Settings, trunk: &str) -> Vec<(String, String, String)> {
    parse_rows(&settings.git.text(clone, &["show", &format!("{trunk}:tools/generated-files.tsv")]).unwrap_or_default())
}

/// The rows `(path, kind, command)` of a generated-files table's text, header skipped.
fn parse_rows(table: &str) -> Vec<(String, String, String)> {
    table
        .lines()
        .skip(1)
        .filter_map(|row| {
            let mut fields = row.splitn(3, '\t');
            Some((fields.next()?.to_string(), fields.next()?.to_string(), fields.next()?.to_string()))
        })
        .collect()
}

/// Resolves a merge whose unmerged paths all have a row in tools/generated-files.tsv, the same way tools/land-batch.sh's
/// resolve_generated does: `ours` keeps HEAD's side and is refreshed by the table's commands, `union` keeps both sides'
/// lines, and `baseline` is merged by tools/baseline-merge.py with the trunk at stage 3, because a merge of the trunk into
/// the head has the head at stage 2. `prose` is a
/// hand-written page merged sentence by sentence by the trunk commit's tools/prose-merge.py.
/// Stages the resolved paths and commits the merge. The table is read from the trunk
/// commit being merged, never from HEAD: the gated head must not be able to list its own conflict as generated. Returns
/// false, leaving the merge unresolved, when an unmerged path has no row, a `prose` path cannot be merged or a path
/// is still unmerged after the resolve; the caller aborts the merge.
pub(super) fn resolve(clone: &Path, settings: &Settings, trunk: &str, unmerged: &[&str], date: &str) -> Result<bool, Refusal> {
    let git = &settings.git;
    let rows = read_rows(clone, settings, trunk);
    let kind_of = |path: &str| rows.iter().find(|row| row.0 == path).map(|row| row.1.as_str());
    if unmerged.is_empty() || unmerged.iter().any(|path| !matches!(kind_of(path), Some("ours" | "union" | "baseline" | "prose"))) {
        return Ok(false);
    }
    let ours_unmerged: Vec<&str> = unmerged.iter().copied().filter(|path| kind_of(path) == Some("ours")).collect();
    let mut baselines: Vec<&str> = Vec::new();
    for &path in unmerged {
        match kind_of(path) {
            Some("union") => union_merge(clone, settings, path)?,
            Some("baseline") => baselines.push(path),
            Some("prose") if !prose_merge(clone, settings, trunk, path)? => return Ok(false),
            _ => {}
        }
    }
    if !ours_unmerged.is_empty() {
        let mut checkout = vec!["checkout", "--ours", "--"];
        checkout.extend(ours_unmerged.iter().copied());
        git.run(clone, &checkout).map_err(failed)?;
        let mut add = vec!["add", "--"];
        add.extend(ours_unmerged.iter().copied());
        git.run(clone, &add).map_err(failed)?;
    }
    if !baselines.is_empty() {
        let command = rows.iter().find(|row| row.1 == "baseline").map_or("", |row| row.2.as_str());
        // The trunk is stage 3 in a gate merge, so the script is told to read its trunk side there.
        let script = format!("{command} --trunk-stage 3 \"$@\"");
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(&script).arg("bash").args(&baselines).current_dir(clone);
        let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, &format!("baseline `{command}`")).map_err(failed)?;
        if !out.status.success() {
            return Err(Refusal::Failed(format!("`{command}` refused the baseline tables {}: exited {}", baselines.join(" "), out.status)));
        }
        let mut add = vec!["add", "--"];
        add.extend(baselines.iter().copied());
        git.run(clone, &add).map_err(failed)?;
    }
    let still = git.text(clone, &["diff", "--name-only", "--diff-filter=U"]).map_err(failed)?;
    if !still.is_empty() {
        return Ok(false);
    }
    let mut env: Vec<(&str, &String)> = identity_env(settings.identity.as_ref());
    let date = date.to_string();
    env.push(("GIT_AUTHOR_DATE", &date));
    env.push(("GIT_COMMITTER_DATE", &date));
    let out = git.run_with_env(clone, &["commit", "--no-edit"], &env).map_err(failed)?;
    // A commit hook that rejects the merge leaves it uncommitted, so the merge is not reported as made.
    if !out.status.success() {
        return Err(Refusal::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(true)
}

/// Stages the conflicted `path`. The fix ledger is merged by tools/ledger-merge.py, which keys its rows and refuses a conflict
/// it cannot settle. Every other path keeps both sides' lines with `git merge-file --union`, as tools/land-batch.sh does.
fn union_merge(clone: &Path, settings: &Settings, path: &str) -> Result<(), Refusal> {
    // The stages go to a fresh directory outside the clone, so no stage file can collide with a tracked path. The
    // directory is removed whether the merge succeeds or not.
    let dir = create_private_dir(&std::env::temp_dir())?;
    let result = union_merge_stages(clone, settings, path, &dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

/// The body of `union_merge`: writes the three stages into `dir`, merges them there, and writes the result into the clone.
fn union_merge_stages(clone: &Path, settings: &Settings, path: &str, dir: &Path) -> Result<(), Refusal> {
    let git = &settings.git;
    let (ours, base, theirs) = (dir.join("ours"), dir.join("base"), dir.join("theirs"));
    if let Some(stage) = write_stages(clone, settings, path, [&ours, &base, &theirs])? {
        return Err(Refusal::Failed(format!("git show :{stage}:{path} failed")));
    }
    if path == "tools/fix-ledger.tsv" {
        let script = dir.join("ledger-merge.py");
        fs::write(&script, LEDGER_MERGE).map_err(|e| Refusal::Failed(format!("{path}: {e}")))?;
        let mut cmd = Command::new("python3");
        cmd.arg(&script).arg(&ours).arg(&base).arg(&theirs).arg(clone.join(path)).arg("gate");
        // Run from the private stage directory, never the candidate checkout: the script reads its inputs by absolute path.
        cmd.env_clear().current_dir(dir);
        let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, "ledger-merge.py").map_err(failed)?;
        if !out.status.success() {
            return Err(Refusal::Failed(format!("{path}: ledger merge exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())));
        }
    } else {
        let merged = git.run(clone, &["merge-file", "--union", path_arg(&ours)?, path_arg(&base)?, path_arg(&theirs)?]).map_err(failed)?;
        if !merged.status.success() {
            return Err(Refusal::Failed(format!("merge-file --union {path} exited {}", merged.status)));
        }
        let text = fs::read_to_string(&ours).map_err(|e| Refusal::Failed(format!("{path}: {e}")))?;
        fs::write(clone.join(path), text).map_err(|e| Refusal::Failed(format!("{path}: {e}")))?;
    }
    git.run(clone, &["add", "--", path]).map_err(failed)?;
    Ok(())
}

/// Writes the conflicted `path`'s ours, base and theirs stages to those files; returns the first stage the index lacks.
fn write_stages(clone: &Path, settings: &Settings, path: &str, files: [&Path; 3]) -> Result<Option<u8>, Refusal> {
    // Stage 2 is HEAD's side, 1 the base and 3 the trunk.
    for (stage, file) in [2, 1, 3].into_iter().zip(files) {
        let out = settings.git.run(clone, &["show", &format!(":{stage}:{path}")]).map_err(failed)?;
        if !out.status.success() {
            return Ok(Some(stage));
        }
        fs::write(file, &out.stdout).map_err(|e| Refusal::Failed(format!("{path}: {e}")))?;
    }
    Ok(None)
}

/// Merges the conflicted prose page `path` with `trunk:tools/prose-merge.py`, so the gated head cannot rewrite the
/// resolver of its own conflict, and stages it. Returns false, leaving the path unmerged, when the trunk has no
/// script, a stage is missing or the script exits non-zero.
fn prose_merge(clone: &Path, settings: &Settings, trunk: &str, path: &str) -> Result<bool, Refusal> {
    let dir = create_private_dir(&std::env::temp_dir())?;
    let result = prose_merge_stages(clone, settings, trunk, path, &dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

/// The body of `prose_merge`.
fn prose_merge_stages(clone: &Path, settings: &Settings, trunk: &str, path: &str, dir: &Path) -> Result<bool, Refusal> {
    let source = settings.git.run(clone, &["show", &format!("{trunk}:tools/prose-merge.py")]).map_err(failed)?;
    if !source.status.success() {
        return Ok(false);
    }
    let script = dir.join("prose-merge.py");
    fs::write(&script, &source.stdout).map_err(|e| Refusal::Failed(format!("{path}: {e}")))?;
    let (ours, base, theirs) = (dir.join("ours"), dir.join("base"), dir.join("theirs"));
    if write_stages(clone, settings, path, [&ours, &base, &theirs])?.is_some() {
        return Ok(false);
    }
    let mut cmd = Command::new("python3");
    // The environment is kept: the script runs `git merge-file`.
    cmd.arg(&script).arg(&ours).arg(&base).arg(&theirs).arg(clone.join(path)).args(["--page", path]).current_dir(dir);
    let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, "prose-merge.py").map_err(failed)?;
    if !out.status.success() {
        return Ok(false);
    }
    settings.git.run(clone, &["add", "--", path]).map_err(failed)?;
    Ok(true)
}
