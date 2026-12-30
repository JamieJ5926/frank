//! The gate: checks the exact tree that will land, then publishes its green record and, from a checked-out branch, its merged
//! head. It never writes the operator's checkout and never moves its branch.
//!
//! Steps: resolve the repository path; fetch the remote's trunk; load every `profiles/*.toml` from its committed tree and take
//! the git the first profile names; refuse a dirty tracked file and a held head; refuse a head commit not stamped with
//! `gate.identity` when the trunk sets one; clone the head (`Scratch`), merge the trunk in and run each profile's commands
//! when a build input changed, refusing a command that changed its clone (`refuse_changed`); the rust check and the
//! macOS side (`darwin_check`) run side by side, the macOS side only when the change touches it; fetch again always. Unmoved
//! trunk (tip == pass-1 base): single-pass — reuse `checked`/`checked_tree` and the first clone, no second
//! clone/merge-again/recheck. Moved trunk: `reset --hard` the first clone to the initial head, `merge_trunk` again in it,
//! then profiles-reload/recheck/held-final as before (recheck unless trunk sha, merged tree and profiles unchanged). Write and
//! publish the record (`publish`). The fixed merge commit (`merge_trunk`) makes a rerun give the same head and record.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder};
use std::hash::{BuildHasher, Hasher};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::bounded;
use crate::change::Change;
use crate::git::ref_component;
use crate::profile::{LoadedProfile, Profile};
use crate::record::{self, GreenRecord};
use crate::refusal::{Refusal, failed, failed_step};
use crate::settings::{Settings, identity_env};
use crate::ledger::{StepRow, check_times_path, flush_steps, row, scoped_step, take_check_times, this_machine, timed_step};

mod generated;
mod pass_target;
mod verify_remote;

pub(crate) use generated::ours_paths;

/// The message of the merge commit the gate makes. A fixed message keeps the merged head's sha the same on every run.
const MERGE_MESSAGE: &str = "Merge the trunk into the gated head";

/// Attempts a publish makes before it reports a swap that keeps failing.
const PUBLISH_ATTEMPTS: usize = 3;

/// The script that owns the macOS compile check (`check_darwin`), run from the gated tree; a tree without it has no such step.
const DARWIN_CHECK: &str = "tools/land-branch.sh";

/// The exit status of `DARWIN_CHECK --check-darwin` for a head whose macOS side does not compile. Any other status is no verdict on the head.
const DARWIN_RED: i32 = 20;

/// The lane tip and the record of the gated head that one publish attempt read. `None` is an absent ref.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tips {
    lane: Option<String>,
    record: Option<String>,
}

/// What one publish attempt does with the values it read.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// The head and its record are already published.
    Done,
    /// The refs move, each expected at the value read.
    Swap,
}

/// The gate's own lane ref for `branch` (read in the no-remote path; with no remote the publish refuses before moving any ref).
fn lane_ref(branch: &str) -> String { format!("refs/frank/lanes/{}", ref_component(branch)) }
/// The mirror ref that holds the remote branch's tip (with a remote), so its objects are local.
fn pushed_ref(branch: &str) -> String { format!("refs/frank/pushed/{}", ref_component(branch)) }

/// The branch checked out in `repo`, or `None` for a detached HEAD.
fn checked_out_branch(repo: &Path, settings: &Settings) -> Result<Option<String>, Refusal> {
    // The full ref, not `--short`: a tag named like the branch makes the short spelling ambiguous (`heads/<name>`).
    let out = settings.git.run(repo, &["symbolic-ref", "--quiet", "HEAD"]).map_err(failed)?;
    // With `--quiet`, git documents exit status 1 as "HEAD is not a symbolic ref": it is detached.
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    if let Some(why) = stderr_if_failed(&out) {
        return Err(Refusal::Failed(format!("git symbolic-ref --quiet HEAD failed: {why}")));
    }
    let full = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let branch = full.strip_prefix("refs/heads/").ok_or_else(|| Refusal::Failed(format!("HEAD names {full}, not a branch")))?;
    Ok(Some(branch.to_string()))
}

/// Gates the checked-out branch or detached HEAD of `repo`, loading all profiles from the trunk's committed tree.
/// Returns its green record, or the reason it was refused.
pub fn run(repo: &Path, settings: &Settings, started: std::time::Instant) -> Result<GreenRecord, Refusal> {
    // Declared before the clone so it drops after it: the clone is removed before the process dies by the signal.
    let _stop = bounded::StopOnSignal::install();
    // Applied here, not only where the factory builds settings: a caller's git is bounded by the setting too.
    let settings = &settings.clone().with_git_timeout(settings.git_timeout_secs);
    // Absolute, so no git call reads it relative to a clone's directory, and a name that starts with a dash stays a path.
    let repo = fs::canonicalize(repo).map_err(|e| Refusal::Failed(format!("repository {}: {e}", repo.display())))?;
    let repo = repo.as_path();
    let branch = checked_out_branch(repo, settings)?;
    // The step rows' branch column; `tools/build-slot.sh` writes `-` there for a detached HEAD too.
    let label = branch.as_deref().unwrap_or("-");
    // A trunk equal to the head's own branch makes the change set empty, so every profile is skipped and the record
    // is green with the head as its own trunk. This covers the remote case too: the trunk ref is then the head's ref.
    if branch.as_deref() == Some(settings.trunk.as_str()) {
        return Err(Refusal::Failed(format!(
            "the trunk {} is the branch checked out in this worktree; the gate needs a different trunk",
            settings.trunk
        )));
    }
    // READY needs the green ref on origin, the remote the landers read; another remote could only publish locally.
    if settings.remote != "origin" {
        let actual = if settings.remote.is_empty() { "none" } else { settings.remote.as_str() };
        return Err(Refusal::Failed(format!("the gate requires the remote origin, but the resolved remote is {actual} (expected origin); READY requires the green ref refs/gate/green/<head> on origin; add an origin remote or pass --remote origin")));
    }
    // The run id joins this run's rows to `tools/build-slot.sh`'s own rows for the hold it is running inside; a gate run
    // outside the build slot mints its own.
    let run_id = std::env::var("FRANK_GATE_RUN_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| format!("{}-{}", chrono::Local::now().format("%Y%m%dT%H%M%S"), std::process::id()));
    let mut step_rows: Vec<StepRow> = Vec::new();
    // The operator's argv, the git resolution and `Settings::resolve` (whose `git ls-remote --symref` is a network round
    // trip) all run before this function, so this row is the only place their seconds can be recorded.
    step_rows.push(row("settings", started.elapsed().as_secs_f64()));
    timed_step(&mut step_rows, "fetch", || fetch(repo, settings))?;
    let profiles = timed_step(&mut step_rows, "profiles", || Profile::load_from_trunk(repo, settings).map_err(failed))?;
    let settings = timed_step(&mut step_rows, "trunk-settings", || {
        settings.for_profiles(&profiles).map_err(failed)?.with_trunk_gate(repo).map_err(failed)
    })?;
    let settings = &settings;
    let initial_head = timed_step(&mut step_rows, "dirty", || {
        refuse_dirty(repo, settings)?;
        head(repo, settings)
    })?;
    // A detached head the trunk already holds makes the change set empty, so every profile is skipped and the record is
    // green.
    if branch.is_none() && settings.git.ok(repo, &["merge-base", "--is-ancestor", &initial_head, &settings.trunk_ref()]).map_err(failed)? {
        return Err(Refusal::Failed(format!(
            "the detached head {initial_head} is already on the trunk {}; there is nothing to gate",
            settings.trunk
        )));
    }
    let settings = &settings.with_gate_holder(&initial_head);
    if timed_step(&mut step_rows, "held", || record::held(repo, settings, &initial_head).map_err(failed))? {
        return Err(Refusal::Held(initial_head));
    }
    crate::identity::timed_refuse_foreign_identity(&mut step_rows, repo, settings, &run_id, label, &initial_head)?;
    let first = timed_step(&mut step_rows, "clone", || Scratch::at_head(repo, settings, &initial_head))?;
    let base = timed_step(&mut step_rows, "merge", || merge_trunk(first.path(), repo, settings))?;
    let mut profiles = timed_step(&mut step_rows, "profiles-merged", || Profile::load_from_trunk(repo, settings).map_err(failed))?;
    let (checked, checked_tree, held_now) = timed_step(&mut step_rows, "held-merged", || {
        let checked = head(first.path(), settings)?;
        let checked_tree = settings.git.text(first.path(), &["rev-parse", &format!("{checked}^{{tree}}")]).map_err(failed)?;
        // A merge that added no commit leaves `checked` equal to `initial_head`, whose hold the `held` step just answered;
        // skip the second remote lookup. `land` re-checks every held head before it moves the trunk.
        let held_now = if checked == initial_head { false } else { record::held(repo, settings, &checked).map_err(failed)? };
        Ok((checked.clone(), checked_tree, held_now))
    })?;
    if held_now {
        return Err(Refusal::Held(checked));
    }
    // A solo rerun may reuse a record that already proves this exact head; a batch gate never reuses (`gate_steps::reused_record`) and gates in full below.
    let reused = timed_step(&mut step_rows, "reuse", || Ok(crate::gate_steps::reused_record(repo, settings, &initial_head, first.path(), &checked, &checked_tree, &base, &profiles)))?;
    if let Some((record, record_blob_sha)) = reused {
        flush_steps(&run_id, label, &checked, &step_rows)?;
        publish(repo, settings, branch.as_deref(), &checked, &record_blob_sha, &run_id)?;
        return Ok(record);
    }
    if let Err(e) = gate_range(&run_id, label, first.path(), settings, &profiles, &base, &checked, &mut step_rows, None) {
        let _ = flush_steps(&run_id, label, &checked, &step_rows);
        return Err(e);
    }
    // The first pass's rows are flushed under `checked`, the head they judged, and then dropped from the buffer: a
    // `check` PASS row is matched to a head by its sha (`tools/land-branch.sh`'s memo, `tools/build-report.py`), so a
    // row judged on a head that is not pushed must never carry the final head's sha.
    flush_steps(&run_id, label, &checked, &step_rows)?;
    step_rows.clear();
    timed_step(&mut step_rows, "fetch-again", || fetch(repo, settings))?;
    // Unmoved trunk: `merge_trunk` is deterministic (fixed message/dates), so a fresh merge remakes exactly `checked`/`checked_tree` — no second clone/merge-again/reload/`gate_range`.
    let moved = settings.git.text(repo, &["rev-parse", "--verify", &format!("{}^{{commit}}", settings.trunk_ref())]).map_err(failed)? != base;
    let (final_trunk, final_head, final_tree, last) = if moved {
        // Reset the first clone to `initial_head`: `checked` holds the first merge, so stacking corrupts `FRANK_GATE_BASE`; `refuse_changed` left no tracked dirt (ignored cache may stay).
        let (final_trunk, final_head, final_tree) = timed_step(&mut step_rows, "merge-again", || {
            settings.git.text(first.path(), &["reset", "--hard", &initial_head]).map_err(failed)?;
            let final_trunk = merge_trunk(first.path(), repo, settings)?;
            let final_head = head(first.path(), settings)?;
            let final_tree = settings.git.text(first.path(), &["rev-parse", &format!("{final_head}^{{tree}}")]).map_err(failed)?;
            Ok((final_trunk, final_head, final_tree))
        })?;
        let next = timed_step(&mut step_rows, "profiles-reload", || Profile::load_from_trunk(repo, settings).map_err(failed))?;
        // Checks read the range itself (`FRANK_GATE_BASE`: trailers, docs drift), so a trunk move re-runs them, except a move to a
        // commit the judged head already contains (the lander's stacked group, whose lower group just landed): the first pass
        // judged a range that holds the whole new one. Skip then only if merged tree and profiles are unchanged too.
        let contained = settings.git.ok(first.path(), &["merge-base", "--is-ancestor", &final_trunk, &initial_head]).map_err(failed)?;
        let recheck = (final_trunk != base && !contained) || final_tree != checked_tree || !crate::land::same_profiles(&profiles, &next);
        if recheck {
            // First-pass rows sit under the judged head, not this one; diff vs `final_trunk`, not `base`, or a trunk `metrics/` move blames a head that changed no metrics path.
            // The measured file holds the phases timed so far (merge-again among them); it is written before the check reads it.
            let numbers = write_measured_numbers(&run_id, &step_rows)?;
            let rechecked = gate_range(&run_id, label, first.path(), settings, &next, &final_trunk, &final_head, &mut step_rows, Some(numbers.as_path()));
            // Only the check reads the file, inside `gate_range`; each run has its own, so it is removed here.
            let _ = fs::remove_file(&numbers);
            if let Err(e) = rechecked {
                let _ = flush_steps(&run_id, label, &final_head, &step_rows);
                return Err(e);
            }
        }
        profiles = next;
        if timed_step(&mut step_rows, "held-final", || record::held(repo, settings, &final_head).map_err(failed))? {
            return Err(Refusal::Held(final_head));
        }
        (final_trunk, final_head, final_tree, &first)
    } else {
        (base.clone(), checked.clone(), checked_tree.clone(), &first)
    };
    // The record's seconds: the tree it names, the objects it needs, and the record commit itself.
    let (green, record_sha) = timed_step(&mut step_rows, "record", || {
        let profile_shas: Vec<(String, String)> = profiles.iter().map(|p| (p.path.clone(), p.blob_sha.clone())).collect();
        let green = GreenRecord::new(final_head.clone(), final_tree, final_trunk, profile_shas, record::solo_from_env(), record::ledger_from_env());
        if final_head != initial_head {
            fetch_objects(repo, last.path(), settings, &final_head)?;
        }
        let record_sha = record::write_record(&settings.git, repo, &green, settings.identity.as_ref()).map_err(failed)?;
        Ok((green, record_sha))
    })?;
    flush_steps(&run_id, label, &final_head, &step_rows)?;
    publish(repo, settings, branch.as_deref(), &final_head, &record_sha, &run_id)?;
    Ok(green)
}

/// A throwaway clone of the operator's checkout, detached at the gated head and without a remote. The gate's merge, checks
/// and tests run in it, so they read and write nothing in the operator's checkout. The clone is removed when it drops.
pub(crate) struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    /// Clones `repo` into a new private directory under the temporary directory (`TMPDIR`), then detaches it at `head`.
    /// When `gate.identity` is set in the trunk's settings, it is written into the clone's config as `user.name` and
    /// `user.email`, so a merge commit made in it - and any commit a profile step makes there - takes that identity.
    /// Without it no identity is written and the commit takes the global git identity.
    pub(crate) fn at_head(repo: &Path, settings: &Settings, head: &str) -> Result<Self, Refusal> {
        let root = std::env::temp_dir();
        // Created before the clone runs, so a clone that fails part way is removed too.
        let scratch = Self { dir: create_private_dir(&root)? };
        let git = &settings.git;
        // The `-c` pairs after `clone` go into the clone's own config: no git command in it starts `git maintenance`. The one
        // before it applies to this call only: the green refs below are written in the files ref format.
        git.text(&root, &[
            "-c", "init.defaultRefFormat=files", "clone", "-q", "--no-checkout", "--shared", "--single-branch",
            "-c", "gc.auto=0", "-c", "maintenance.auto=false", "--", path_arg(repo)?, path_arg(&scratch.dir)?,
        ])
        .map_err(failed)?;
        // The clone's remote is the operator's; the gate reads the trunk from the operator and moves no ref through it.
        // Only the config section goes: `remote remove` also deletes refs, and case-twin refs share one file on APFS.
        git.text(&scratch.dir, &["config", "--remove-section", "remote.origin"]).map_err(failed)?;
        // The clone carries no `refs/gate/*`; the fix-ledger check reads the green refs to skip commits a green gate accepted.
        // The operator's own refs go straight into the clone's `packed-refs`: the clone is `--shared`, so it already reads their
        // objects, and `update-ref --stdin` makes one loose file per ref (measured 2026-12-30 on 9,760 refs: 2.2-2.8 CPU-s,
        // 0.05 this).
        let listed = git.text(repo, &["for-each-ref", "--format=%(objectname) %(refname)", "refs/gate/green/"]).map_err(failed)?;
        if !listed.is_empty() {
            let path = scratch.dir.join(".git/packed-refs");
            let no_refs = |e: std::io::Error| Refusal::Failed(format!("the gate's clone could not take the green refs: {e}"));
            let packed = fs::read_to_string(&path).map_err(no_refs)?;
            // The header line `clone` wrote says `sorted`, and git then binary-searches the file. The green refs come sorted from
            // `for-each-ref`, and every name `clone` packs (`refs/remotes/`, `refs/tags/`) sorts after them, so they go first.
            let (header, cloned) = packed.split_at(packed.find('\n').map_or(0, |end| end + 1));
            fs::write(&path, format!("{header}{listed}\n{cloned}")).map_err(no_refs)?;
        }
        git.text(&scratch.dir, &["checkout", "-q", "--detach", head]).map_err(failed)?;
        if let Some(identity) = &settings.identity {
            git.text(&scratch.dir, &["config", "user.name", &identity.name]).map_err(failed)?;
            git.text(&scratch.dir, &["config", "user.email", &identity.email]).map_err(failed)?;
        }
        Ok(scratch)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A leftover directory costs disk only: the gate's result was decided before this runs.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Creates a directory with a random name under `root`, with mode 0700. The create is atomic: a name that already exists
/// is never reused, the next random name is tried instead.
fn create_private_dir(root: &Path) -> Result<PathBuf, Refusal> {
    for _ in 0..16 {
        let dir = root.join(format!("frank-gate-{:016x}", random_u64()));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(Refusal::Failed(format!("cannot create the gate's directory {}: {e}", dir.display())));
            }
        }
    }
    Err(Refusal::Failed(format!("no free gate directory name under {}", root.display())))
}

/// A 64-bit value from a hash state the standard library seeds from the operating system for each state.
fn random_u64() -> u64 { RandomState::new().build_hasher().finish() }
fn path_arg(path: &Path) -> Result<&str, Refusal> { path.to_str().ok_or_else(|| Refusal::Failed(format!("path {} is not UTF-8", path.display()))) }
pub(crate) fn head(repo: &Path, settings: &Settings) -> Result<String, Refusal> { settings.git.text(repo, &["rev-parse", "HEAD"]).map_err(failed) }

/// Refuses an operator checkout with a tracked file that git reports as changed. Untracked and ignored files are not
/// read: the gate builds the committed head in a clone, so they cannot change what it checks.
fn refuse_dirty(repo: &Path, settings: &Settings) -> Result<(), Refusal> {
    let out = settings.git.run(repo, &["status", "--porcelain", "--untracked-files=no"]).map_err(failed)?;
    if !out.status.success() {
        return Err(Refusal::Failed("git status failed".to_string()));
    }
    let status = String::from_utf8_lossy(&out.stdout);
    // A porcelain line is two status letters, a space, then the path.
    let dirty: Vec<String> = status.lines().map(|line| line.get(3..).unwrap_or(line).to_string()).collect();
    if dirty.is_empty() {
        return Ok(());
    }
    Err(Refusal::Dirty(dirty))
}

/// Refuses a clone that a command changed: a tracked file that differs from the gated head, or a file that is new and
/// not ignored. Ignored output (a build directory, for one) is not named, because the clone starts without any ignored
/// file and a build writes one; nothing that lands is in it.
fn refuse_changed(clone: &Path, settings: &Settings) -> Result<(), Refusal> {
    let out = settings.git.run(clone, &["status", "--porcelain", "--untracked-files=all"]).map_err(failed)?;
    if !out.status.success() {
        return Err(Refusal::Failed("git status failed in the gate's clone".to_string()));
    }
    let status = String::from_utf8_lossy(&out.stdout);
    let changed: Vec<String> = status.lines().map(|line| line.get(3..).unwrap_or(line).to_string()).collect();
    if changed.is_empty() {
        return Ok(());
    }
    Err(Refusal::Changed(changed))
}

fn fetch(repo: &Path, settings: &Settings) -> Result<(), Refusal> { settings.fetch_trunk(repo).map_err(failed) }

/// Copies the objects of `head` from the clone into the operator's checkout, so the record and the push can name them.
pub(crate) fn fetch_objects(repo: &Path, clone: &Path, settings: &Settings, head: &str) -> Result<(), Refusal> {
    settings.git.text(repo, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--", path_arg(clone)?, head]).map_err(failed)?;
    Ok(())
}

/// Brings the trunk's ref into the clone from the operator's checkout, merges it into the clone's HEAD unless HEAD already
/// holds it, and returns the trunk's commit. The merge commit's author and committer are `gate.identity` when the
/// trunk sets it, else the global git identity, and its dates are the head's committer date, so the same head and
/// trunk give the same sha.
pub(crate) fn merge_trunk(clone: &Path, repo: &Path, settings: &Settings) -> Result<String, Refusal> {
    if settings.trunk.is_empty() {
        return Err(Refusal::Failed("trunk is not set: the gate needs the branch it lands into".to_string()));
    }
    let git = &settings.git;
    let trunk_ref = settings.trunk_ref();
    git.text(clone, &["fetch", "-q", "--no-tags", "--", path_arg(repo)?, &format!("+{trunk_ref}:{trunk_ref}")])
        .map_err(failed)?;
    let trunk = git.text(clone, &["rev-parse", "--verify", &format!("{trunk_ref}^{{commit}}")]).map_err(failed)?;
    // `--date=raw` prints the committer date as "<unix seconds> <offset>", the form git reads back exactly.
    let date = git.text(clone, &["log", "-1", "--date=raw", "--format=%cd", "HEAD"]).map_err(failed)?;
    if git.ok(clone, &["merge-base", "--is-ancestor", &trunk, "HEAD"]).map_err(failed)? {
        generated::refresh(clone, settings, &trunk, &date, false)?;
        return Ok(trunk);
    }
    let mut env: Vec<(&str, &String)> = identity_env(settings.identity.as_ref());
    env.push(("GIT_AUTHOR_DATE", &date));
    env.push(("GIT_COMMITTER_DATE", &date));
    let out = git.run_with_env(clone, &["merge", "--no-edit", "-m", MERGE_MESSAGE, &trunk], &env).map_err(failed)?;
    if !out.status.success() {
        let files = git.text(clone, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
        if files.trim().is_empty() {
            // No unmerged path: git refused before the merge started, so there is nothing to abort.
            return Err(Refusal::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string()));
        }
        let unmerged: Vec<&str> = files.lines().collect();
        if generated::resolve(clone, settings, &trunk, &unmerged, &date)? {
            generated::refresh(clone, settings, &trunk, &date, true)?;
            return Ok(trunk);
        }
        git.run(clone, &["merge", "--abort"]).map_err(failed)?;
        return Err(Refusal::Conflict(files.replace('\n', " ")));
    }
    generated::refresh(clone, settings, &trunk, &date, true)?;
    Ok(trunk)
}


/// Refuses any changed path outside the union of `buildInputs` and `ignore` across all trunk profiles,
/// then runs each profile whose `buildInputs` match at least one changed path, and refuses a `repo` that those commands
/// changed.
fn gate_range(
    run_id: &str,
    label: &str,
    repo: &Path,
    settings: &Settings,
    profiles: &[LoadedProfile],
    from: &str,
    to: &str,
    step_rows: &mut Vec<StepRow>,
    numbers: Option<&Path>,
) -> Result<(), Refusal> {
    // A pass starts with no check timings left by the pass before it.
    take_check_times(run_id)?;
    let change = Change::read(&settings.git, repo, from, to).map_err(failed)?;
    let unclassified: Vec<String> = change
        .paths
        .iter()
        .filter(|path| !profiles.iter().any(|lp| lp.profile.is_build_input(path) || lp.profile.is_ignored(path)))
        .cloned()
        .collect();
    if !unclassified.is_empty() {
        return Err(Refusal::Unclassified(unclassified));
    }

    for lp in profiles {
        let inputs: Vec<&str> =
            change.paths.iter().map(String::as_str).filter(|path| lp.profile.is_build_input(path)).collect();
        if inputs.is_empty() {
            continue;
        }
        let changed = inputs.join("\n"); let chk_name = if lp.profile.name == "rust" { "check".into() } else { format!("{}-check", lp.profile.name) };
        let check_times = check_times_path(run_id);
        // The scope command runs only when check expands `{scope}`: a check that names no scope (e.g. `check = ["true"]`) pays nothing.
        let uses_scope = lp.profile.check.iter().any(|arg| arg == "{scope}");
        let runner = settings.cargo_runner.as_deref().unwrap_or_default();
        let affected = if !uses_scope { String::new() } else { scoped_step(step_rows, &format!("{}-affected", lp.profile.name), lp.profile.name.clone(), step_route(&lp.profile.affected, runner, &settings.direct_runner), || {
            step(repo, &lp.profile, &lp.profile.affected, "", runner, &settings.direct_runner, from, Some(&changed), None, numbers, |out| {
                Refusal::Failed(format!("affected command ({}): {out}", lp.profile.name))
            })
        })? };
        // The check's scope: its profile when the check names no `{scope}`; `<profile>:<words>` when it does, the words the
        // affected command printed.
        let check_scope = if !uses_scope { lp.profile.name.clone() } else { format!("{}:{}", lp.profile.name, affected.split_whitespace().collect::<Vec<_>>().join(" ")) };
        let route = step_route(&lp.profile.check, runner, &settings.direct_runner);
        let native = || {
            step(repo, &lp.profile, &lp.profile.check, affected.trim(), runner, &settings.direct_runner, from, None, Some(check_times.as_path()), numbers, Refusal::CheckFailed)
        };
        if lp.profile.name != "rust" {
            scoped_step(step_rows, &chk_name, check_scope, route, native)?;
        } else {
            // The rust check and the macOS compile run side by side: each has its own target folder and build holder, so neither
            // waits on the other's build lock. The native row goes to its own list and joins `step_rows` after both finish, so the
            // rows keep their order. Both are joined before anything returns; the native refusal wins when both fail, so the verdict
            // is the same on every run.
            let mut native_rows = Vec::new();
            let (native_result, darwin_result) = std::thread::scope(|scope| {
                let native_check = scope.spawn(|| scoped_step(&mut native_rows, &chk_name, check_scope, route, native));
                let darwin = darwin_check(run_id, label, repo, &lp.profile, from);
                (native_check.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)), darwin)
            });
            step_rows.append(&mut native_rows);
            native_result?;
            darwin_result?;
        }
    }
    refuse_changed(repo, settings)
}

/// Compiles the macOS side of `base`..HEAD when the change touches code behind a target cfg: `DARWIN_CHECK` decides that, runs the check
/// through the build slot and writes the `check-darwin` row (PASS, FAIL, or UNRUN with its reason) under this run's id. Only a compile error,
/// or a stop of the gate, refuses the head. A check that could not run is printed as UNRUN and never blocks the landing.
fn darwin_check(run_id: &str, label: &str, repo: &Path, profile: &Profile, base: &str) -> Result<(), Refusal> {
    let script = repo.join(DARWIN_CHECK);
    if !script.is_file() {
        return Ok(());
    }
    // The script keeps its rows under the agent dir this gate's own ledger is in.
    let steps = crate::settings::default_gate_steps_file().map_err(failed)?;
    let agent = steps.ancestors().nth(2).unwrap_or(Path::new(""));
    let mut cmd = Command::new("bash");
    cmd.arg(&script).args(["--check-darwin", base]).current_dir(repo);
    // Its own target folder inside the clone's gitignored `target/`, so this compile never waits on the rust check's cargo lock.
    let target = pass_target::pass_target_dir(repo).join("darwin");
    cmd.env("GATE_RUN", run_id).env("GATE_BRANCH", label).env("FRANK_CODING_AGENT_DIR", agent).env_remove("LAND_REPO").env("DARWIN_TARGET_DIR", target);
    let why = match bounded::run(&mut cmd, None, profile.timeout_secs, "check-darwin") {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if out.status.code() == Some(DARWIN_RED) {
                return Err(Refusal::CheckFailed(stdout.trim_end().to_string()));
            }
            print!("{stdout}");
            if out.status.success() {
                return Ok(());
            }
            format!("{} ({})", out.status, String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or_default())
        }
        Err(err) => {
            // A stop cancels the gate: it refuses here, so nothing is published after it.
            if bounded::stopped() {
                return Err(Refusal::Failed(format!("check-darwin/stop: {err:#}")));
            }
            format!("{err:#}")
        }
    };
    println!("gate: check-darwin UNRUN (MACOS SIDE NOT COMPILED): {why}");
    Ok(())
}

/// Writes the run's measured file, `gate-numbers-measured-<run_id>.tsv` beside `gate-steps.tsv`, for the numbers ratchet in `tests/gate/shell_checks.sh`: one `<metric>\t<seconds>` row per phase timed so far, from `step_rows`.
/// Only `merge-again-s` is written; `gate-check-s` is not, because the check's own seconds exist only after the check has run.
/// A phase with no row in `step_rows` gets no row. The run id in the name keeps concurrent gates apart, and the path is returned.
fn write_measured_numbers(run_id: &str, step_rows: &[StepRow]) -> Result<PathBuf, Refusal> {
    let path = crate::settings::default_gate_steps_file().map_err(failed)?.with_file_name(format!("gate-numbers-measured-{run_id}.tsv"));
    let mut text = String::new();
    if let Some(row) = step_rows.iter().find(|row| row.name == "merge-again") {
        text.push_str(&format!("merge-again-s\t{}\n", row.secs));
    }
    let io_err = |e: std::io::Error| Refusal::Failed(format!("writing {}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io_err)?;
    }
    fs::write(&path, text).map_err(io_err)?;
    Ok(path)
}

/// Runs one profile argv in `repo` with a cleared environment plus only the `passEnv` variables, `FRANK_GATE_BASE` (the trunk commit
/// the head is gated on), `FRANK_GATE_HEADS`/`FRANK_GATE_HEADS_FROM` for a batch gate, `FRANK_GATE_CHANGED` on `affected`, and
/// `FRANK_GATE_NUMBERS_MEASURED` when the run wrote its measured file.
/// A direct cargo step runs as `<direct_runner> gate-<pid> cargo ...`; an empty `direct_runner` runs cargo itself.
/// A failed command is refused with `fail` on its output tail; a command past `timeoutSecs` is refused `TimedOut`.
/// The first line starting `error: ` or `error[`, and its `-->` line when it directly follows, go above the tail when the tail does not hold them.
// The step's inputs; a struct for them would only move the list.
#[allow(clippy::too_many_arguments)]
fn step(
    repo: &Path,
    profile: &Profile,
    argv: &[String],
    scope: &str,
    runner: &str,
    direct_runner: &str,
    base: &str,
    changed: Option<&str>,
    slot_times: Option<&Path>,
    numbers: Option<&Path>,
    fail: impl Fn(String) -> Refusal,
) -> Result<String, Refusal> {
    let expanded: Vec<String> = argv.iter().flat_map(|arg| match arg.as_str() {
        "{runner}" => runner.split_whitespace().map(str::to_string).collect::<Vec<_>>(),
        "{scope}" => scope.split_whitespace().map(str::to_string).collect(),
        _ => vec![arg.clone()],
    }).collect();
    if argv.iter().any(|arg| arg == "{runner}") { println!("gate: cargo step runs on {}", if runner.trim().is_empty() { "local" } else { runner }); }
    let Some((program, args)) = expanded.split_first() else {
        return Err(fail("profile command is empty".to_string()));
    };
    let program_path = resolve_program(repo, program, profile).map_err(&fail)?;
    let wrapper = wraps_cargo(argv, runner, direct_runner).then(|| resolve_program(repo, direct_runner, profile)).transpose().map_err(&fail)?;
    let wrapped = wrapper.is_some();
    let mut cmd = Command::new(wrapper.unwrap_or(program_path));
    cmd.env_clear();
    pass_target::apply(&mut cmd, repo, &profile.pass_env);
    cmd.env("FRANK_GATE_BASE", base);
    for name in ["FRANK_GATE_HEADS", "FRANK_GATE_HEADS_FROM"] { if let Some(value) = std::env::var_os(name) { cmd.env(name, value); } }
    // The steps run with a cleared environment: hand them the agent dir this gate resolved, so a
    // gate started from a lane's shell (which carries no FRANK_CODING_AGENT_DIR, an earlier issue) still gives
    // its steps one.
    if let Some(dir) = crate::settings::resolved_agent_dir() { cmd.env("FRANK_CODING_AGENT_DIR", dir); }
    cmd.env_remove("FRANK_GATE_BIN"); // a gate run never accepts a caller-supplied frank; slot 28 builds the head's own
    if slot_times.is_some() && !runner.trim().is_empty() { cmd.env("FRANK_GATE_CARGO_RUNNER", runner); }
    if let Some(changed) = changed { cmd.env("FRANK_GATE_CHANGED", changed); }
    if let Some(slot_times) = slot_times { cmd.env("FRANK_GATE_SLOT_TIMES", slot_times); }
    if let Some(numbers) = numbers { cmd.env("FRANK_GATE_NUMBERS_MEASURED", numbers); }
    if wrapped { cmd.arg(format!("gate-{}", std::process::id())).arg(program); }
    cmd.args(args);
    cmd.current_dir(repo);
    let what = expanded.join(" ");
    let out = match bounded::run(&mut cmd, None, profile.timeout_secs, &what) {
        Ok(out) => out,
        Err(err) => return Err(failed_step(&err, &fail, program)),
    };
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return Ok(stdout);
    }
    let text = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    let lines: Vec<&str> = text.lines().collect();
    // The first compiler error and its `-->` line, when they fall above the tail.
    let above = &lines[..lines.len().saturating_sub(profile.failure_tail_lines)];
    let mut first_error = String::new();
    if let Some(at) = above.iter().position(|line| line.starts_with("error: ") || line.starts_with("error[")) {
        first_error = format!("{}\n", above[at]);
        if let Some(location) = above.get(at + 1).filter(|line| line.trim_start().starts_with("-->")) {
            first_error.push_str(location);
            first_error.push('\n');
        }
    }
    Err(fail(format!("{what}\n{first_error}{}", lines[lines.len().saturating_sub(profile.failure_tail_lines)..].join("\n"))))
}

/// Whether the argv's `{runner}` expands to words, so the command goes to the cargo runner.
fn runner_expands(argv: &[String], runner: &str) -> bool {
    !runner.trim().is_empty() && argv.iter().any(|arg| arg == "{runner}")
}

/// Whether a profile argv runs under `direct_runner`: that runner is set, no `{runner}` expands to words, and the program (the
/// first word that is not an empty `{runner}`) is cargo.
fn wraps_cargo(argv: &[String], runner: &str, direct_runner: &str) -> bool {
    !direct_runner.is_empty()
        && !runner_expands(argv, runner)
        && argv.iter().find(|arg| arg.as_str() != "{runner}").is_some_and(|program| Path::new(program).file_name().and_then(|n| n.to_str()) == Some("cargo"))
}

/// The route of a profile step's row: this machine, or empty when a runner may send the command elsewhere.
fn step_route(argv: &[String], runner: &str, direct_runner: &str) -> String {
    if runner_expands(argv, runner) || wraps_cargo(argv, runner, direct_runner) { String::new() } else { this_machine() }
}

/// A slash makes a program relative to `repo`; a bare name is searched on the gate's PATH, which passEnv must pass.
pub(crate) fn resolve_program(repo: &Path, program: &str, profile: &Profile) -> Result<PathBuf, String> {
    let p = Path::new(program);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    if program.contains('/') {
        return Ok(repo.join(p));
    }
    if !profile.pass_env.iter().any(|name| name == "PATH") {
        return Err(format!("{program}: relative program requires PATH in the profile's passEnv"));
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!("{program}: not found on PATH ({})", path_var.to_string_lossy()))
}

/// Publishes the gated head and its record. Without a remote publish refuses (a local-only record would print READY for a head no landing can find);
/// with one, an atomic leased push sends head and record (the record alone when `branch` is `None`, a detached HEAD), an `ls-remote` readback proves the
/// remote record, and the local record is written after the push.
fn publish(repo: &Path, settings: &Settings, branch: Option<&str>, head: &str, blob_sha: &str, run_id: &str) -> Result<(), Refusal> {
    // Guard at publish entry, not in swap: Step::Done short-circuits there, and a local-only Done would still return green.
    if settings.remote.is_empty() {
        return Err(Refusal::Failed("no remote is configured: the green record cannot be written on the origin, so READY must not print".to_string()));
    }
    let started = std::time::Instant::now();
    let remote = !settings.remote.is_empty();
    let mut failed_swap: Option<(Tips, String)> = None;
    for _ in 0..PUBLISH_ATTEMPTS {
        let Some(tips) = read_tips(repo, settings, branch, head)? else {
            // The remote's tip moved between its listing and its fetch: the next attempt reads again.
            continue;
        };
        if let Some((seen, why)) = &failed_swap
            && *seen == tips
        {
            return Err(Refusal::Failed(why.clone()));
        }
        let published = match decide(branch, head, blob_sha, &tips) {
            Step::Done => true,
            Step::Swap => match swap(repo, settings, branch, head, blob_sha, &tips)? {
                None => {
                    verify_remote::verify_remote_record(repo, settings, head, blob_sha)?;
                    true
                }
                Some(why) => {
                    failed_swap = Some((tips, why));
                    false
                }
            },
        };
        if published {
            if remote {
                mirror_record(repo, settings, head, blob_sha)?;
            }
            return flush_steps(run_id, branch.unwrap_or("-"), head, &[row("push", started.elapsed().as_secs_f64())]);
        }
    }
    let why = failed_swap
        .map(|(_, why)| why)
        .unwrap_or_else(|| "the remote branch or its record kept moving between the reads".to_string());
    Err(Refusal::Failed(format!("publishing {head} failed {PUBLISH_ATTEMPTS} times: {why}")))
}

/// Reads the lane tip and the record of `head`: the remote's two refs with a remote, else the gate's two local refs. With a
/// remote, the tip is fetched into `refs/frank/pushed/<encoded branch>` so its objects are local, and `None` is returned
/// when the branch is gone between the listing and the fetch; the caller reads again. With no branch (a detached HEAD) only
/// the record is read and the lane tip is `None`.
fn read_tips(repo: &Path, settings: &Settings, branch: Option<&str>, head: &str) -> Result<Option<Tips>, Refusal> {
    let green = format!("refs/gate/green/{head}");
    if settings.remote.is_empty() {
        let lane = match branch {
            Some(branch) => read_ref(repo, settings, &lane_ref(branch))?,
            None => None,
        };
        let record = read_ref(repo, settings, &green)?;
        return Ok(Some(Tips { lane, record }));
    }
    let refname = branch.map(|branch| format!("refs/heads/{branch}"));
    let mut args = vec!["ls-remote", settings.remote.as_str()];
    args.extend(refname.as_deref());
    args.push(&green);
    let listed = settings.git.text(repo, &args).map_err(failed)?;
    // `ls-remote` matches a pattern against the tail of each ref, so the exact names are picked out of the listing.
    let find = |name: &str| {
        listed.lines().find_map(|line| {
            let (sha, listed_name) = line.split_once('\t')?;
            (listed_name == name).then(|| sha.to_string())
        })
    };
    let lane = refname.as_deref().and_then(find);
    let record = find(&green);
    if let (Some(branch), Some(refname), Some(tip)) = (branch, &refname, &lane)
        && tip != head
    {
        let mirror = pushed_ref(branch);
        // `--refmap=` as in land.rs: the remote-tracking ref of this name must not refuse the fetch.
        let out = settings
            .git
            .run(repo, &["fetch", "-q", "--no-tags", "--refmap=", &settings.remote, &format!("+{refname}:{mirror}")])
            .map_err(failed)?;
        if !out.status.success() {
            // A branch deleted after the listing makes the fetch fail: that is the read-again case, not a refusal.
            let still_listed = settings.git.text(repo, &["ls-remote", &settings.remote, refname]).map_err(failed)?;
            if still_listed.is_empty() {
                return Ok(None);
            }
            return Err(Refusal::Failed(format!(
                "fetch of {refname} from {} failed: {}",
                settings.remote,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let present = settings.git.ok(repo, &["cat-file", "-e", &format!("{tip}^{{commit}}")]).map_err(failed)?;
        if !present {
            return Ok(None);
        }
    }
    Ok(Some(Tips { lane, record }))
}

/// Decides one attempt on the values it read. `Done` when the head and its record are already published. `Swap` otherwise:
/// a lane tip the head lacks (a branch the lane rebased) is overwritten by the forced push. With no branch (a detached HEAD)
/// the record alone decides.
fn decide(branch: Option<&str>, head: &str, blob: &str, tips: &Tips) -> Step {
    if (branch.is_none() || tips.lane.as_deref() == Some(head)) && tips.record.as_deref() == Some(blob) {
        return Step::Done;
    }
    Step::Swap
}

/// Swaps the refs of one decision in one git call, each expected at the value read (`verify` where it already holds the
/// value written). The lane branch push is forced: a rebased branch holds commits the gated head does not descend from,
/// and that branch is the gate's to publish. The lease still pins the tip read, so a concurrent push fails the swap and
/// the caller reads again. `None` when the swap landed; git's stderr when it did not, which the caller reads again from.
/// With no branch (a detached HEAD) only the record is pushed, with no lease.
fn swap(repo: &Path, settings: &Settings, branch: Option<&str>, head: &str, blob: &str, tips: &Tips) -> Result<Option<String>, Refusal> {
    let green = format!("refs/gate/green/{head}");
    if settings.remote.is_empty() {
        // No remote: publishing locally would leave no green record on the origin. publish() refuses first; this is the same guard for any other caller.
        return Err(Refusal::Failed("no remote is configured: the green record cannot be written on the origin, so READY must not print".to_string()));
    }
    let record = format!("+{blob}:{green}");
    let out = match branch {
        Some(branch) => {
            let refname = format!("refs/heads/{branch}");
            let lease = format!("--force-with-lease={refname}:{}", tips.lane.as_deref().unwrap_or(""));
            settings.git.run(repo, &["push", "-q", "--atomic", &lease, &settings.remote, &format!("+{head}:{refname}"), &record])
        }
        None => settings.git.run(repo, &["push", "-q", &settings.remote, &record]),
    }
    .map_err(failed)?;
    Ok(stderr_if_failed(&out))
}

fn stderr_if_failed(out: &std::process::Output) -> Option<String> { (!out.status.success()).then(|| String::from_utf8_lossy(&out.stderr).trim().to_string()) }

/// Writes the local record of a head the remote already holds. The local ref is a mirror, so a value another gate wrote is
/// replaced. A write that fails is re-read; a record that is still not `blob` is FAILED, naming the remote publish.
fn mirror_record(repo: &Path, settings: &Settings, head: &str, blob: &str) -> Result<(), Refusal> {
    let green = format!("refs/gate/green/{head}");
    let local = read_ref(repo, settings, &green)?;
    if local.as_deref() == Some(blob) { return Ok(()); }
    let old = local.unwrap_or_else(|| "0".repeat(blob.len()));
    let out = settings.git.run(repo, &["update-ref", &green, blob, &old]).map_err(failed)?;
    if out.status.success() || read_ref(repo, settings, &green)?.as_deref() == Some(blob) { return Ok(()); }
    let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(Refusal::Failed(format!("published to the remote, but the local record {green} could not be written: {why}")))
}

/// The object `refname` names, or `None` when the ref does not exist.
fn read_ref(repo: &Path, settings: &Settings, refname: &str) -> Result<Option<String>, Refusal> {
    let out = settings.git.run(repo, &["rev-parse", "--verify", "--quiet", refname]).map_err(failed)?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

