//! Lands a gated head: moves the trunk to it. It builds nothing and runs no profile command; after the merge it runs
//! the live command the caller passes, and undoes the merge when that command fails.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::bounded;
use crate::change::Change;
use crate::gate::{Scratch, fetch_objects, head as git_head, merge_trunk, ours_paths};
use crate::git::{Git, ref_component};
use crate::profile::{LoadedProfile, Profile};
use crate::record::{self, GreenRecord};
use crate::refusal::{Refusal, failed, failed_step};
use crate::settings::Settings;

/// Starts the message of the `Failed` refusal for a push that exited 0 and whose read-back could not be read: the
/// commit may be on the trunk, so it is not pushed again.
pub const UNCONFIRMED: &str = "UNCONFIRMED ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    /// The trunk branch that now points at the gated head.
    pub target: String,
    pub head: String,
    /// The head that was gated, which `head` differs from when a moved trunk was merged into it.
    pub gated_head: String,
    /// The full sha the trunk held before this landing.
    pub base: String,
}

/// Moves the trunk to the gated head. A landing needs the green record, which only `gate::run` or `record::read` makes.
/// After the merge, a non-empty `live` argv
/// runs in `repo`, bounded by `live_timeout_secs`. When it fails, the merge is undone unless the trunk no longer holds
/// the merged head. A remote landing succeeds only when the trunk read back after the push holds the landed commit.
///
/// ```compile_fail
/// let _ = frank_build::land::land("lift", std::path::Path::new("."), &frank_build::settings::Settings::resolve(std::path::Path::new("."), None, None, &[]).unwrap(), &[], 1);
/// ```
pub fn land(
    green: GreenRecord,
    repo: &Path,
    settings: &Settings,
    live: &[String],
    live_timeout_secs: u64,
) -> Result<Landed, Refusal> {
    // A swap that loses the race (a trunk that moved, or another push holding the ref's lock) is recomputed once
    // against the trunk's tip; a second loss is refused.
    let mut lost_at = None;
    match land_once(&green, repo, settings, live, live_timeout_secs, &mut lost_at) {
        Err(Refusal::Moved(_)) if lost_at.is_some() => land_once(&green, repo, settings, live, live_timeout_secs, &mut lost_at),
        done => done,
    }
}

/// One computation of the landing from a fresh trunk read to the swap. `lost_at` is set to the trunk tip the swap was
/// made against when the swap itself lost the race, the one refusal `land` repeats.
fn land_once(
    green: &GreenRecord,
    repo: &Path,
    settings: &Settings,
    live: &[String],
    live_timeout_secs: u64,
    lost_at: &mut Option<String>,
) -> Result<Landed, Refusal> {
    if settings.trunk.is_empty() {
        return Err(Refusal::Failed(
            "trunk is not set: nothing to land into".to_string(),
        ));
    }
    let head = green.head().to_string();
    // The trunk's current tip, fetched explicitly, is what the head must descend from and what the record is checked against.
    settings.fetch_trunk(repo).map_err(failed)?;
    let profiles = Profile::load_from_trunk(repo, settings).map_err(failed)?;
    let settings = &settings.for_profiles(&profiles).map_err(failed)?.with_trunk_gate(repo).map_err(failed)?;
    let git = &settings.git;
    // The trunk's tip is read once: the record is verified against it and it is the swap's expected old value, so the
    // check and the swap cannot land on different tips.
    let old = git
        .text(repo, &["rev-parse", "--verify", &format!("{}^{{commit}}", settings.trunk_ref())])
        .map_err(failed)?;
    green.verify(repo, settings, &old).map_err(failed)?;

    let batch = !settings.remote.is_empty() && live.is_empty() && matches!(std::env::var("FRANK_LAND_BATCH").as_deref(), Ok("batch"));
    let mut land_head = head.clone();
    let moved_but_disjoint = !git.ok(repo, &["merge-base", "--is-ancestor", &old, &head]).map_err(failed)?;
    if moved_but_disjoint {
        let head_paths = Change::read(git, repo, green.trunk(), &head).map_err(failed)?.paths;
        let trunk_paths = Change::read(git, repo, green.trunk(), &old).map_err(failed)?.paths;
        let regenerated = ours_paths(repo, settings, &old);
        // Do not merge a delivered batch back into a newer trunk, even if its paths now look disjoint.
        if head_paths.is_empty() || (batch && git.ok(repo, &["merge-base", "--is-ancestor", &head, &old]).map_err(failed)?) {
            let trunk_name = if settings.remote.is_empty() { settings.trunk.clone() } else { settings.trunk_ref() };
            return Err(Refusal::Moved(format!(
                "{trunk_name} is at {old}, not behind the gated head {head}"
            )));
        }
        let scratch = Scratch::at_head(repo, settings, &head)?;
        let merged_trunk = merge_trunk(scratch.path(), repo, settings)?;
        if merged_trunk != old || !disjoint_paths_safe(scratch.path(), &head_paths, &trunk_paths, &regenerated).map_err(failed)? {
            let trunk_name = if settings.remote.is_empty() { settings.trunk.clone() } else { settings.trunk_ref() };
            return Err(Refusal::Moved(format!(
                "{trunk_name} is at {old}, not behind the gated head {head}"
            )));
        }
        if record::held(repo, settings, &head).map_err(failed)? {
            return Err(Refusal::Held(head));
        }
        let merged = git_head(scratch.path(), settings)?;
        if merged != head {
            fetch_objects(repo, scratch.path(), settings, &merged)?;
        }
        land_head = merged;
    }

    if settings.remote.is_empty() {
        let target = format!("refs/heads/{}", settings.trunk);
        if let Some(dir) = checked_out_at(git, repo, &target).map_err(failed)? {
            return Err(Refusal::Failed(format!(
                "{} is checked out in {dir}; land moves the ref only and that checkout would go stale",
                settings.trunk
            )));
        }
        // The hold check is a condition of the update: one update-ref run asserts that the hold ref does not exist
        // (a zero old value) and moves the trunk from `old` to `land_head`. Git locks both refs for that run, so a hold
        // written before the run is refused and one written during it waits.
        let zero = "0".repeat(land_head.len());
        let mut script = format!("verify refs/gate/hold/{head} {zero}\n");
        if land_head != head {
            script.push_str(&format!("verify refs/gate/hold/{land_head} {zero}\n"));
        }
        script.push_str(&format!("update {target} {land_head} {old}\n"));
        let out = git
            .run_with_stdin(repo, &["update-ref", "--stdin"], script.as_bytes())
            .map_err(failed)?;
        if !out.status.success() {
            if record::held(repo, settings, &head).map_err(failed)? {
                return Err(Refusal::Held(head));
            }
            if land_head != head && record::held(repo, settings, &land_head).map_err(failed)? {
                return Err(Refusal::Held(land_head));
            }
            *lost_at = Some(old.clone());
            return Err(Refusal::Moved(format!(
                "{} moved while landing: {}",
                settings.trunk,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    } else {
        // A remote has no transaction that covers a hold ref and a branch, so the hold is checked immediately before
        // the push and the lease pins the trunk. A hold written between this check and the remote's update is not seen.
        if record::held(repo, settings, &head).map_err(failed)? {
            return Err(Refusal::Held(head));
        }
        if land_head != head && record::held(repo, settings, &land_head).map_err(failed)? {
            return Err(Refusal::Held(land_head));
        }
        let target = format!("refs/heads/{}", settings.trunk);
        let lease = format!("--force-with-lease={target}:{old}");
        let trunk_spec = format!("{land_head}:{target}");
        // Push the commit itself as a lightweight tag, without creating a local tag or forcing the remote one.
        let tag_spec = (batch && old != land_head).then(|| format!("{land_head}:refs/tags/land/batch/{land_head}"));
        let mut args = vec!["push", "-q", "--porcelain", &lease];
        if batch {
            args.push("--no-follow-tags");
        }
        if tag_spec.is_some() {
            args.push("--atomic");
        }
        args.extend([settings.remote.as_str(), &trunk_spec]);
        if let Some(spec) = tag_spec.as_deref() {
            args.push(spec);
        }
        let out = git.run(repo, &args).map_err(failed)?;
        if !out.status.success() {
            // A held ref lock is another push in progress, so it is tried again. A lock that still refuses the second
            // try with the trunk at the same tip was left behind or is stuck: nothing moved, and the landing failed.
            if !(lost_race(&out) || (lock_held(&out) && lost_at.as_ref() != Some(&old))) {
                return Err(Refusal::Failed(format!("the push of {} failed: {}", settings.trunk, push_error(&out))));
            }
            *lost_at = Some(old.clone());
            return Err(Refusal::Moved(format!(
                "the push of {} was refused: {}",
                settings.trunk,
                push_error(&out)
            )));
        }
        confirm_pushed(repo, settings, &land_head)?;
    }
    if let Err(why) = run_live(repo, live, live_timeout_secs) {
        return Err(undo_merge(git, repo, settings, &old, &land_head, &why));
    }
    Ok(Landed {
        target: settings.trunk.clone(),
        head: land_head,
        gated_head: head,
        base: old,
    })
}

/// A push's exit status is the remote's word that it took the ref, not that it kept it, so the trunk is read back.
/// The landed commit may already be behind the tip: another landing can follow at once. Every error here is `Failed`,
/// never `Moved`, so `land` does not push again.
fn confirm_pushed(repo: &Path, settings: &Settings, head: &str) -> Result<(), Refusal> {
    let git = &settings.git;
    let name = format!("{} refs/heads/{}", settings.remote, settings.trunk);
    let unread = |err: anyhow::Error| {
        Refusal::Failed(format!(
            "{UNCONFIRMED}the push of {head} to {name} went through but could not be confirmed, so do not push it again: {err:#}"
        ))
    };
    settings.fetch_trunk(repo).map_err(unread)?;
    let now = git
        .text(repo, &["rev-parse", "--verify", &format!("{}^{{commit}}", settings.trunk_ref())])
        .map_err(unread)?;
    if !git.ok(repo, &["merge-base", "--is-ancestor", head, &now]).map_err(unread)? {
        return Err(Refusal::Failed(format!("{name} is at {now}, which does not hold the landed commit {head}")));
    }
    Ok(())
}

/// Whether a failed `git push --porcelain` lost the race for the ref: it found another value than the one it named. git 2.55.0 says so in
/// one of three ways: the client's lease check ends the stdout `!` line with `(stale info)`, a server that rejects a
/// concurrent update ends it with `(incorrect old value provided)`, and the server's compare-and-swap reports
/// `cannot lock ref ...: is at X but expected Y`.
fn lost_race(out: &Output) -> bool {
    String::from_utf8_lossy(&out.stdout).lines().any(|line| {
        line.starts_with('!') && (line.ends_with("(stale info)") || line.ends_with("(incorrect old value provided)"))
    }) || cannot_lock_ref(out, "but expected")
}

/// Whether another writer's lock file refused the update. The `!` line's own reason does not say so (git 2.55.0 prints
/// `reference already exists`), and a lock that could not be made for lack of permission is not a held one.
fn lock_held(out: &Output) -> bool {
    cannot_lock_ref(out, ".lock': File exists")
}

/// Whether a `cannot lock ref` line on either stream of a push goes on to say `why`.
fn cannot_lock_ref(out: &Output, why: &str) -> bool {
    [&out.stdout, &out.stderr].iter().any(|said| {
        String::from_utf8_lossy(said).lines().any(|line| line.contains("cannot lock ref") && line.contains(why))
    })
}

/// What a failed `git push --porcelain` said: its stderr, then the `!` status lines from stdout, which alone carry the
/// reason a hook or a permission check gave.
fn push_error(out: &Output) -> String {
    let mut said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    for line in String::from_utf8_lossy(&out.stdout).lines().filter(|line| line.starts_with('!')) {
        said.push('\n');
        said.push_str(line);
    }
    said.trim().to_string()
}

/// Runs the live argv in `repo`, which is the target checkout. An empty argv is no step. A nonzero exit is an error
/// that carries the command's stderr; a command past `secs` is killed and reported as expired.
fn run_live(repo: &Path, live: &[String], secs: u64) -> Result<(), String> {
    let Some((program, args)) = live.split_first() else {
        return Ok(());
    };
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(repo);
    let what = live.join(" ");
    let out = bounded::run(&mut cmd, None, secs, &what).map_err(|err| format!("{err:#}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "{what} exited {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// Puts the trunk back to `old` after the live step failed. The swap is conditional on the trunk still being `head`:
/// a trunk that moved after this merge keeps its newer ref, and the refusal says so.
fn undo_merge(git: &Git, repo: &Path, settings: &Settings, old: &str, head: &str, why: &str) -> Refusal {
    let target = format!("refs/heads/{}", settings.trunk);
    let undone = if settings.remote.is_empty() {
        git.run_with_stdin(repo, &["update-ref", "--stdin"], format!("update {target} {old} {head}\n").as_bytes())
    } else {
        git.run(
            repo,
            &[
                "push",
                "-q",
                "--porcelain",
                &format!("--force-with-lease={target}:{head}"),
                &settings.remote,
                &format!("{old}:{target}"),
            ],
        )
    };
    let out = match undone {
        Ok(out) => out,
        Err(err) => return failed(err.context(format!("{why}; undoing the merge also failed"))),
    };
    if out.status.success() {
        return Refusal::Failed(format!("{why}; the merge is undone and {} is back at {old}", settings.trunk));
    }
    if !settings.remote.is_empty() && !lost_race(&out) {
        return Refusal::Failed(format!(
            "{why}; undoing the merge also failed, {} may still be at the merged commit: {}",
            settings.trunk,
            push_error(&out)
        ));
    }
    Refusal::Moved(format!(
        "{why}; {} moved after this merge, so the newer ref stays: {}",
        settings.trunk,
        push_error(&out)
    ))
}

/// The head `land <lane>` lands. With a remote, the lane's branch is fetched into a dedicated ref and that ref is
/// resolved: a stale local branch of the same name never decides which gated head lands. With no remote, the ref the gate
/// wrote, `refs/frank/lanes/<encoded lane>`, is resolved: the gate publishes its merged head there and never moves the lane's
/// checked-out branch, so that branch can be behind the gated head.
pub fn lane_head(repo: &Path, settings: &Settings, lane: &str) -> Result<String, Refusal> {
    let git = &settings.git;
    let dedicated = format!("refs/frank/lanes/{}", ref_component(lane));
    if settings.remote.is_empty() {
        return git
            .text(repo, &["rev-parse", "--verify", &format!("{dedicated}^{{commit}}")])
            .map_err(failed);
    }
    // `--refmap=` stops git's own update of the remote-tracking refs: a stale `refs/remotes/<remote>/<lane>` that is a
    // prefix of this lane's name would refuse the fetch, and the lane's ref is the only one this fetch must move.
    git.text(
        repo,
        &[
            "fetch",
            "-q",
            "--no-tags",
            "--refmap=",
            &settings.remote,
            &format!("+refs/heads/{lane}:{dedicated}"),
        ],
    )
    .map_err(failed)?;
    git.text(repo, &["rev-parse", "--verify", &format!("{dedicated}^{{commit}}")])
        .map_err(failed)
}

/// The kind cell (field 5) of an ordinary landing's row. The ledger has always carried this token, and every positional
/// reader depends on it, so it does not change.
pub const KIND_LANDED: &str = "unknown";

/// The kind cell (field 5) of a revert's row. `tools/land-branch.sh`'s `record_revert` writes the same token.
pub const KIND_REVERT: &str = "revert";

/// The unit-name prefix `tools/land-branch.sh --revert` gives a revert's unit. A row whose unit carries it is a revert.
pub const REVERT_UNIT_PREFIX: &str = "revert-";

/// The fields of one landing's row in `landings.tsv`, which `record_landing` writes.
pub struct LandingRow<'a> {
    /// The unit: the branch with its `origin/` and `fix/` prefixes dropped.
    pub unit: &'a str,
    /// The landed head.
    pub head: &'a str,
    /// The pot head a root landing names; `None` writes the landed head's eight characters.
    pub gated: Option<&'a str>,
    /// Cell 18: a lane id, or `-` when no lane is known. `landed_lanes` gives it.
    pub lane: &'a str,
    /// Whole seconds the landing took, measured before `landed_lanes` runs.
    pub secs: u64,
    /// The review tier the landing's review hold applied (`LAND_REVIEW_TIER`).
    pub tier: Option<&'a str>,
    /// The review the landing measured (`LAND_REVIEW`).
    pub review: Option<&'a str>,
}

/// Appends the landing's row to `landings.tsv`, in the 18-cell format `tools/land-branch.sh`'s `record_landing` writes.
/// Cells 16 (after) and 17 (verdict) are `-` here, and cell 18 is the lane, `row.lane`.
/// The cells this lander cannot measure are `-`. Kind is `KIND_REVERT` when the unit carries `REVERT_UNIT_PREFIX`, and
/// `KIND_LANDED` otherwise, as the script writes it for a landing with no `fixes #N` issue; issues, rss, hold and install
/// stay empty or `-`. The review cell (field 7) is `tier <tier>; <review>`, the one format both writers of this file
/// write: the tier is `LAND_REVIEW_TIER` as tools/land-branch.sh's `landing_tier` reads it, and the review is
/// `LAND_REVIEW` as its `landing_review` maps it. The gated cell (field 11) is `row.gated` when given, the pot head a root
/// landing names, and otherwise the landed head's eight characters.
///
/// The append holds `landings.lock`, the mkdir lock `tools/land-branch.sh` takes for its own appends and rewrites, so
/// no row is lost to a rewrite that runs at the same time.
pub fn record_landing(path: &Path, row: &LandingRow<'_>) -> anyhow::Result<()> {
    let short = &row.head[..row.head.len().min(8)];
    let gated = row.gated.unwrap_or(short);
    let time = chrono::Local::now().format("%FT%T");
    let kind = if row.unit.starts_with(REVERT_UNIT_PREFIX) { KIND_REVERT } else { KIND_LANDED };
    let line = format!(
        "{time}\t{}\t{short}\t{}s\t{kind}\t\t{}\t-\t-\t-\t{gated}\t-\t-\t-\t-\t-\t-\t{}\n",
        row.unit,
        row.secs,
        review_cell(row.tier, row.review),
        row.lane
    );
    // A bare file name has an empty parent, which is the current directory and needs no creating.
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)?;
    }
    let _lock = LandingsLock::take(path)?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// The file that records every refused or failed `land` attempt, beside the landings file `landings`: its name is the
/// landings file's name with `-refusals` before its extension: `landings.tsv` gives `landings-refusals.tsv`. The name
/// always grows, so no refusal row can land in the file a successful land appends its row to. `landings.tsv` holds
/// only landed rows: its readers count each row as a landed unit, so a refusal never enters it.
pub fn refusals_path(landings: &Path) -> PathBuf {
    let mut name = landings.file_stem().unwrap_or_default().to_os_string();
    name.push("-refusals");
    if let Some(extension) = landings.extension() {
        name.push(".");
        name.push(extension);
    }
    landings.with_file_name(name)
}

/// The cells of one refused or failed `land` attempt's row in the refusals file, which `record_refusal` writes.
pub struct RefusalRow<'a> {
    /// The branch the attempt named, as given on the command line.
    pub unit: &'a str,
    /// The eight characters `refusal_head` gives, or `-`.
    pub head: &'a str,
    /// `FRANK_LANE_OWNER`, else `USER`, else `-`.
    pub actor: &'a str,
    /// The refusal's Display text.
    pub reason: &'a str,
}

/// The head a refusal row names for `lane`: the ref `lane_head` resolves, read here without its fetch. `-` when the ref
/// does not resolve or git fails, so a refusal row never fails for it.
pub fn refusal_head(git: &Git, dir: &Path, lane: &str) -> String {
    let dedicated = format!("refs/frank/lanes/{}^{{commit}}", ref_component(lane));
    match git.text(dir, &["rev-parse", "--verify", &dedicated]) {
        Ok(sha) => sha[..sha.len().min(8)].to_string(),
        Err(_) => "-".to_string(),
    }
}

/// Appends one refusal row to the file `refusals_path` names for `landings`, the landings ledger `record_landing`
/// appends to. Five cells, no header: time (`%FT%T`, as the landing row's), unit, head, actor, reason. Tabs and line breaks
/// in the text cells become spaces, so one attempt is one line. Nothing rewrites this file, so it takes no lock.
pub fn record_refusal(landings: &Path, row: &RefusalRow<'_>) -> anyhow::Result<()> {
    let flat = |text: &str| text.replace(['\t', '\n', '\r'], " ");
    let time = chrono::Local::now().format("%FT%T");
    let line = format!("{time}\t{}\t{}\t{}\t{}\n", flat(row.unit), row.head, flat(row.actor), flat(row.reason));
    let path = refusals_path(landings);
    // A bare file name has an empty parent, which is the current directory and needs no creating.
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// The seconds the one lane lookup process may run, as the ready-triage call in this file's `review_level` is bounded.
const LANE_LOOKUP_SECS: u64 = 30;

/// The text of cell 18 for a landing: the lane that reported the landed head, as `lane_of_sha` in `tools/lane-notice.sh`
/// maps a READY sha to its lane. With `gated` given, only that sha is looked up. Without it, the gated head is looked up
/// first, then the merged heads of a batch (`merged_heads`). The first sha's lane wins when it is known; otherwise the
/// merged heads' answers are joined with `,`, each distinct entry once. `-` when `tools/lane-notice.sh` is not a file, when
/// nothing is known, or when the lookup fails, which is reported on stderr. It never fails the landing.
pub fn landed_lanes(repo: &Path, settings: &Settings, landed: &Landed, gated: Option<&str>) -> String {
    let notice = repo.join("tools").join("lane-notice.sh");
    if !notice.is_file() {
        return "-".to_string();
    }
    let shas = match gated {
        Some(sha) => vec![sha.to_string()],
        None => {
            let mut shas = vec![landed.gated_head.clone()];
            match merged_heads(repo, settings, landed) {
                Ok(heads) => shas.extend(heads),
                Err(err) => eprintln!("land: the merged heads of {} could not be read ({err:#}); no batch lanes", landed.head),
            }
            shas
        }
    };
    let Some(lanes) = lane_lookup(repo, &notice, &shas) else {
        return "-".to_string();
    };
    let mut answers = lanes.into_iter();
    let first = answers.next().unwrap_or_default();
    if first != "-" {
        return first;
    }
    let mut distinct: Vec<String> = Vec::new();
    for lane in answers {
        if !distinct.contains(&lane) {
            distinct.push(lane);
        }
    }
    if distinct.is_empty() { "-".to_string() } else { distinct.join(",") }
}

/// One `bash` process runs `lane_of_sha` for every sha, so the spawn budget `lane_of_sha` keeps is shared. It prints one
/// lane per sha, `-` for an unknown one. `None` when the process fails, expires or prints the wrong number of lines.
fn lane_lookup(repo: &Path, notice: &Path, shas: &[String]) -> Option<Vec<String>> {
    const SCRIPT: &str = r#". "$lane_notice" || exit 1; for sha; do lane=$(lane_of_sha "$sha") || { echo "land: the lane lookup for $sha failed" >&2; lane=; }; printf '%s\n' "${lane:--}"; done"#;
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(SCRIPT).arg("lane-lookup").args(shas).current_dir(repo).env("repo", repo).env("lane_notice", notice);
    let out = match bounded::run(&mut cmd, None, LANE_LOOKUP_SECS, "the lane lookup") {
        Ok(out) => out,
        Err(err) => {
            eprintln!("land: the lane lookup failed ({err:#}); no lanes recorded");
            return None;
        }
    };
    if !out.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    }
    if !out.status.success() {
        eprintln!("land: the lane lookup exited {}; no lanes recorded", out.status);
        return None;
    }
    let lanes: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
    if lanes.len() != shas.len() {
        eprintln!("land: the lane lookup printed {} lines for {} heads; no lanes recorded", lanes.len(), shas.len());
        return None;
    }
    Some(lanes)
}

/// The heads a batch landing merged onto the trunk: every parent after the first of each merge in `base..head`, except a
/// parent already in the trunk (which includes the trunk merged in). `tools/land-batch.sh` merges every head with --no-ff,
/// so a batch's oldest commit is a merge; a lane's own branch starts with its own commit, which has one parent, so the
/// range has no merged heads. Each line of the rev-list is `<commit> <first parent> [<further parents>]`.
fn merged_heads(repo: &Path, settings: &Settings, landed: &Landed) -> anyhow::Result<Vec<String>> {
    let git = &settings.git;
    let range = format!("{}..{}", landed.base, landed.head);
    let listed = git.text(repo, &["rev-list", "--first-parent", "--reverse", "--parents", &range])?;
    let commits: Vec<Vec<&str>> = listed.lines().map(|line| line.split_whitespace().collect()).collect();
    let batch = commits.first().is_some_and(|oldest| oldest.len() > 2);
    let mut heads = Vec::new();
    if !batch {
        return Ok(heads);
    }
    for commit in &commits {
        for parent in commit.iter().skip(2).copied() {
            if !git.ok(repo, &["merge-base", "--is-ancestor", parent, &landed.base])? {
                heads.push(parent.to_string());
            }
        }
    }
    Ok(heads)
}

/// The tier the landing's review hold applied, as `tools/land-branch.sh`'s `landing_tier` prints it: `LAND_REVIEW_TIER`
/// when it is `none`, `one` or `panel`, that default `panel` when it is unset or empty, and `unknown` for any other value.
fn review_tier(tier: Option<&str>) -> &str {
    match tier.unwrap_or("") {
        "" => "panel",
        "none" | "one" | "panel" => tier.unwrap_or(""),
        _ => "unknown",
    }
}

/// The review cell (field 7) both writers of `landings.tsv` write: `tier <tier>; <review>`, the review flattened to one
/// line, `unreported` for text that measures nothing and `none` for a none-like verdict, as `tools/land-branch.sh`'s
/// `landing_review` maps them. One format, so a row read back says the same thing whichever writer wrote it.
fn review_cell(tier: Option<&str>, review: Option<&str>) -> String {
    // A tab or a newline would shift every reader's columns, and repeated spaces are the script's `tr -s ' '`.
    let text = review.unwrap_or("").replace(['\t', '\n', '\r'], " ");
    let text = text.split(' ').filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
    let none_like = matches!(text.get(..4), Some(head) if head.eq_ignore_ascii_case("none"))
        && text
            .get(4..)
            .and_then(|rest| rest.chars().next())
            .map_or(true, |c| !c.is_ascii_alphanumeric());
    let text = if text.is_empty() {
        "unreported".to_string()
    } else if none_like {
        "none".to_string()
    } else {
        text
    };
    format!("tier {}; {text}", review_tier(tier))
}

/// The `landings.lock` directories `tools/land-branch.sh` takes: `data/frank-land` beside the landings file, and, while
/// `LAND_STATE` is unset, the legacy `/tmp/frank-land` the script takes first. Each holds a `pid` file. A lock whose
/// holder is gone is removed; `lock_is_stale` is the rule, the same as the script's.
struct LandingsLock {
    held: Vec<PathBuf>,
}

impl LandingsLock {
    fn take(landings: &Path) -> anyhow::Result<Self> {
        let state = landings.parent().unwrap_or_else(|| Path::new(".")).join("frank-land");
        let mut dirs = Vec::new();
        if std::env::var_os("LAND_STATE").is_none_or(|state| state.is_empty()) {
            dirs.push(PathBuf::from("/tmp/frank-land"));
        }
        dirs.push(state);
        let mut lock = Self { held: Vec::new() };
        for dir in dirs {
            if dir.as_os_str().is_empty() {
                continue;
            }
            std::fs::create_dir_all(&dir)?;
            let lock_dir = dir.join("landings.lock");
            take_dir(&lock_dir)?;
            lock.held.push(lock_dir);
        }
        Ok(lock)
    }
}

impl Drop for LandingsLock {
    fn drop(&mut self) {
        // Remove a lock only while its pid file still names this process: a lock taken over after this one went
        // stale belongs to another lander, as `release_lock` in tools/land-branch.sh checks.
        for dir in self.held.iter().rev() {
            if read_pid(dir) == std::process::id().to_string() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// Takes one lock directory, waiting up to 120 seconds, as `take_lock` in `tools/land-branch.sh` does.
fn take_dir(dir: &Path) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    loop {
        match std::fs::create_dir(dir) {
            Ok(()) => {
                std::fs::write(dir.join("pid"), std::process::id().to_string())?;
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // A live holder needs no takeover; every other lock is judged again by take_over.
                if lock_is_stale(dir, &read_pid(dir)) && take_over(dir)? {
                    continue;
                }
                if started.elapsed() >= std::time::Duration::from_secs(120) {
                    anyhow::bail!("landings lock {} is held (120s)", dir.display());
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Removes a stale lock and returns whether it did. As `lock_takeover` in tools/lock-lib.sh, the holder is read, judged
/// and read again under an exclusive flock(2) on `<lock>.flock`, so shell and Rust takers never run this at once, and
/// the kernel frees it when its process dies. That file stays: removing it would let two takers lock different files.
fn take_over(dir: &Path) -> anyhow::Result<bool> {
    let mut path = dir.as_os_str().to_owned();
    path.push(".flock");
    let guard = OpenOptions::new().create(true).append(true).open(path)?;
    guard.lock()?;
    let pid = read_pid(dir);
    Ok(lock_is_stale(dir, &pid) && read_pid(dir) == pid && std::fs::remove_dir_all(dir).is_ok())
}

fn read_pid(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("pid")).map(|pid| pid.trim().to_owned()).unwrap_or_default()
}

/// A lock whose owner is gone is stale. A lock with no pid yet is stale once its directory is `LAND_LOCK_EMPTY_SECS`
/// (default 15) seconds old.
fn lock_is_stale(dir: &Path, pid: &str) -> bool {
    if pid.is_empty() {
        let secs = std::env::var("LAND_LOCK_EMPTY_SECS").ok().and_then(|secs| secs.parse().ok()).unwrap_or(15);
        return std::fs::metadata(dir)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= std::time::Duration::from_secs(secs));
    }
    !std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The worktree that has `target` checked out, when one does.
pub(crate) fn checked_out_at(git: &Git, repo: &Path, target: &str) -> anyhow::Result<Option<String>> {
    let list = git.text(repo, &["worktree", "list", "--porcelain"])?;
    let mut path = None;
    for line in list.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if line == format!("branch {target}") {
            return Ok(path);
        }
    }
    Ok(None)
}

/// Lands a lane's gated head: resolves the lane to its head, reads that head's green record, checks
/// its review, then moves the trunk. `frank-factory land` and `frank land` both call this, so the landing
/// has one owner. The caller passes the live command and its timeout: `frank land` reads them from the
/// `land` settings.
///
/// Review enforcement (incident 11383e9b: a green-recorded head landed while REVIEW-PENDING PASS=0
/// RUNNING=2): before `land()` moves the trunk, `review_checked` requires the head's review, reusing the
/// one verdict rule the shell landers use — trunk's `tools/review-gate.sh`, which exits 0 only with at
/// least one newest-per-model PASS and no newest-per-model FAIL or FINDINGS (1 fail, 2 unreadable or no
/// PASS, 3 a reviewer still running). No tally is re-implemented here. The helper is trunk's, extracted under
/// the git common dir, so a candidate's own tree never supplies the rule, as in `gate::run`.
/// The one exemption from the review is an explicit tier-none (the script still runs, with `LAND_REVIEW=0`, so its
/// verifier veto and car check hold the head), computed the `tools/land-batch.sh` `review_level` way from
/// trunk's `tools/ready-triage.py` (`tier_of` over the fetched trunk ref and the lane's playbook via
/// `lane_playbooks()`); an unreadable tier record is `panel`, never exempt. Any gate exit other than 0
/// refuses `Failed` naming the lane, the exact head and the gate's own first line verbatim, and because
/// the check precedes `land()` the trunk's CAS is untouched.
///
/// A head `tools/root-land.sh` lands is a local squash, not the reviewed pot head: when
/// `FRANK_LAND_GATED_SHA` names the pot head this checks that sha instead, after verifying it resolves
/// to itself as one commit. The landed head in the landings row is unchanged either way.
///
/// The same heads then pass the report check the trunk's `gate.reportCheck` names (`reports_checked`).
pub fn land_lane(
    repo: &Path,
    settings: &Settings,
    lane: &str,
    live: &[String],
    live_timeout_secs: u64,
) -> Result<Landed, Refusal> {
    let green = ready_to_land(repo, settings, lane)?;
    land(green, repo, settings, live, live_timeout_secs)
}

/// The checks `land_lane` runs before it moves the trunk: the lane's head has a green record, and its review and report
/// pass. Returns the green record that `land` takes. `frank land --dry-run` runs these and moves nothing.
pub fn ready_to_land(repo: &Path, settings: &Settings, lane: &str) -> Result<GreenRecord, Refusal> {
    let head = lane_head(repo, settings, lane)?;
    let green = record::read(repo, settings, &head)
        .map_err(failed)?
        .ok_or_else(|| Refusal::Failed(format!("{lane} ({head}) has no green record: gate it first")))?;
    review_checked(repo, settings, lane, green.head())?;
    Ok(green)
}

/// Gate `head` on its review from the trunk's own tools; see `land_lane`. Runs before any trunk move, so
/// every refusal leaves the trunk's CAS untouched. The extraction dir is removed on every path.
fn review_checked(repo: &Path, settings: &Settings, lane: &str, head: &str) -> Result<(), Refusal> {
    let dir = TrunkTools::extract(repo, settings)?;
    let outcome = review_enforced(repo, settings, &dir, lane, head)
        .and_then(|()| reports_checked(repo, settings, &dir, lane, head));
    let _ = fs::remove_dir_all(&dir);
    outcome
}

/// The heads this landing runs `review-gate.sh` on, each with whether it needs a review: the gated `head`, or the shas
/// the shell lander ahead of it already reviewed. `tools/land-batch.sh` lands a merged head no review row names, so it lists the batch's heads
/// in `LAND_REVIEW` as `;`-separated clauses: `PASS <n> head(s):<shas>`, whose shas are re-gated here, and
/// `playbook level none <n> head(s):<shas>`, review-exempt and re-gated for the verifier veto only (a list with no
/// `PASS` clause also reviews the gated head, as below). Every listed sha must stand in the
/// gated head's own history, so a forged or moved list cannot pass the check; any other clause is refused.
/// `tools/root-land.sh` lands a local squash of the reviewed pot head and names that head in `FRANK_LAND_GATED_SHA`; when it resolves
/// to itself as one commit (`tools/review-ready.py`'s `resolves_to`) that sha is checked instead of the squash.
/// `LAND_REVIEW` naming neither batch clause (the daemons's land-branch row text) passes no heads here, so
/// those landings gate the gated head itself. A listed sha that does not resolve, or is not an ancestor of the
/// gated head, refuses the landing outright: the check never falls back to gating the merged head alone, which
/// no review row names, so a forged list cannot pass it.
fn heads_to_review(repo: &Path, settings: &Settings, lane: &str, head: &str) -> Result<Vec<(String, bool)>, Refusal> {
    let mut out = Vec::new();
    if let Ok(listed) = std::env::var("LAND_REVIEW") {
        let names_heads = |label: &str| listed.split_once(label).is_some_and(|(_, rest)| rest.contains("head(s):"));
        if names_heads("PASS") || names_heads("playbook level none ") {
            let refused = |token: &str| {
                Refusal::Failed(format!(
                    "{lane} ({head}) lists {token} in LAND_REVIEW, which is not an ancestor of the gated head: has not passed its review"
                ))
            };
            for clause in listed.split(';').map(str::trim).filter(|c| !c.is_empty()) {
                let exempt = clause
                    .strip_prefix("batch review-gate:")
                    .unwrap_or(clause)
                    .trim()
                    .strip_prefix("playbook level none ")
                    .and_then(|rest| rest.split_once(" head(s):"))
                    .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
                let (shas, reviewed) = match exempt {
                    Some((_, shas)) => (shas, false),
                    None => match clause.split_once("head(s):") {
                        Some((label, shas)) if label.contains("PASS") => (shas, true),
                        _ => return Err(refused(clause.split_whitespace().next().unwrap_or(clause))),
                    },
                };
                for token in shas.split(|c: char| c.is_whitespace() || c == ':').filter(|t| !t.is_empty()) {
                    match resolve_sha(repo, settings, token) {
                        Some(sha) if is_ancestor(repo, settings, &sha, head) => out.push((sha, reviewed)),
                        _ => return Err(refused(token)),
                    }
                }
            }
            if out.iter().any(|(_, reviewed)| *reviewed) {
                return Ok(out);
            }
        }
    }
    if let Ok(named) = std::env::var("FRANK_LAND_GATED_SHA") {
        if !named.trim().is_empty() {
            if let Some(sha) = resolve_sha(repo, settings, named.trim()) {
                out.push((sha, true));
                return Ok(out);
            }
        }
    }
    out.push((head.to_string(), true));
    Ok(out)
}

fn resolve_sha(repo: &Path, settings: &Settings, name: &str) -> Option<String> {
    let resolved = settings
        .git
        .text(repo, &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])
        .ok()?;
    if !resolved.is_empty() && resolved.starts_with(name) {
        Some(resolved)
    } else {
        None
    }
}

fn is_ancestor(repo: &Path, settings: &Settings, ancestor: &str, descendant: &str) -> bool {
    settings
        .git
        .ok(repo, &["merge-base", "--is-ancestor", ancestor, descendant])
        .unwrap_or(false)
}

fn review_enforced(repo: &Path, settings: &Settings, tools_dir: &Path, lane: &str, head: &str) -> Result<(), Refusal> {
    // The one exemption is a tier-none, computed as `review_level` does: it tiers the fetched trunk ref the
    // extraction came from, so a local-only trunk (`refs/heads/<trunk>`) tiers the same diff theirs does.
    let exempt = review_level(tools_dir, settings, lane, head) == "none";
    let gate = tools_dir.join("tools").join("review-gate.sh");
    for (checked, reviewed) in heads_to_review(repo, settings, lane, head)? {
        let mut cmd = Command::new("bash");
        cmd.arg(&gate).arg(&checked).current_dir(tools_dir).env("REVIEW_GATE_REPO", repo);
        // The gate inherits our environment, unlike git's `passEnv`; `REVIEW_GATE_REPO` names this repo for its git reads.
        if exempt || !reviewed {
            // The script's verifier veto and car check run before this switch; then it exits 0.
            cmd.env("LAND_REVIEW", "0");
        }
        let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, "review-gate.sh")
            .map_err(|err| failed_step(&err, &Refusal::Failed, "review-gate.sh"))?;
        if out.status.success() {
            continue;
        }
        let first = String::from_utf8_lossy(&out.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&out.stderr).lines())
            .next()
            .unwrap_or("review-gate.sh printed nothing")
            .to_string();
        return Err(Refusal::Failed(format!(
            "{lane} ({checked}) has not passed its review: {first}"
        )));
    }
    Ok(())
}

/// Runs the trunk's `gate.reportCheck` script on every head this landing carries, as `<script> <sha> [<branch>]`: exit 0
/// lands, 4 is a head no lane reported (its review, checked before this, is the evidence), and any other exit refuses
/// with the script's output. The branch is given only for the gated head itself: `lane` does not name the other heads.
/// An empty setting checks nothing. `tools/root-land.sh --waive` names its reason in `FRANK_LAND_REPORT_WAIVED`, which
/// counts only beside the pot head it squashed (`FRANK_LAND_GATED_SHA`).
fn reports_checked(repo: &Path, settings: &Settings, tools_dir: &Path, lane: &str, head: &str) -> Result<(), Refusal> {
    let script = settings.with_trunk_gate(repo).map_err(failed)?.report_check;
    if script.is_empty() {
        return Ok(());
    }
    let named = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    if let (Some(_), Some(why)) = (named("FRANK_LAND_GATED_SHA"), named("FRANK_LAND_REPORT_WAIVED")) {
        eprintln!("land: the report check is waived for {lane}: {why}");
        return Ok(());
    }
    for (checked, _) in heads_to_review(repo, settings, lane, head)? {
        let mut cmd = Command::new("bash");
        cmd.arg(tools_dir.join(&script)).arg(&checked).current_dir(tools_dir).env("FRANK_REPO", repo);
        if checked == head {
            cmd.arg(lane);
        }
        let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, &script)
            .map_err(|err| failed_step(&err, &Refusal::Failed, &script))?;
        if matches!(out.status.code(), Some(0 | 4)) {
            continue;
        }
        // The script's last line is its reason; the lines before it quote the report.
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines: Vec<&str> = text.lines().rev().collect();
        if lines.is_empty() {
            return Err(Refusal::Failed(format!(
                "{lane} ({checked}): {script} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        lines[1..].reverse();
        return Err(Refusal::Report(format!("{lane} ({checked}): {}", lines.join("\n"))));
    }
    Ok(())
}

/// The level `tools/land-batch.sh`'s `review_level` computes from trunk's `tools/ready-triage.py` (`tier_of`
/// over the fetched trunk ref and `lane_playbooks()`); any failure, or a level outside the four, is `panel`,
/// never exempt. The run is rooted at the repo the extraction sits in.
fn review_level(tools_dir: &Path, settings: &Settings, lane: &str, head: &str) -> String {
    let script = tools_dir.join("tools").join("ready-triage.py");
    // `cwd = tools_dir`, the repo root: `lane_playbooks()` runs trunk's copy, never the checkout's.
    // `sys.argv` carries the lane, the gated head, and the fetched trunk ref, so no shell quoting decides
    // the input. The fetched trunk ref overrides `ready_triage.TRUNK` (`origin/main`) inside the run, because
    // local-only trunk has no `origin/main`; the diff `tier_of` takes is against that fetched ref.
    let code = "import importlib.util, os, sys\nspec = importlib.util.spec_from_file_location('ready_triage', sys.argv[1])\nrt = importlib.util.module_from_spec(spec)\nspec.loader.exec_module(rt)\nrt.TRUNK = sys.argv[4]\nbooks = rt.lane_playbooks()\nbranch = sys.argv[2]\nif branch.startswith('frank/lane/'):\n    lane = branch.split('/')[-1]\n    if books.get(lane) or books.get(lane.removesuffix('-ready')):\n        print(rt.tier_of(os.getcwd(), sys.argv[3], rt.playbook_of(branch, books) or books.get(lane.removesuffix('-ready'))))\n    else:\n        print('panel')\nelse:\n    print(rt.tier_of(os.getcwd(), sys.argv[3], rt.playbook_of(branch, books)))\n";
    let mut cmd = Command::new("python3");
    cmd.arg("-c").arg(code).arg(&script).arg(lane).arg(head).arg(settings.trunk_ref()).current_dir(tools_dir);
    let Ok(out) = bounded::run(&mut cmd, None, 120, "ready-triage review level") else {
        return "panel".to_string();
    };
    if !out.status.success() {
        return "panel".to_string();
    }
    let level = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match level.as_str() {
        "none" | "cheap" | "strong" | "panel" => level,
        _ => "panel".to_string(),
    }
}

/// Creates `review-tools-trunk.<pid>.<random>` under `common_dir`, retrying until a name is free; the pid stays
/// field 2 for the shells' stale sweep (`cut -d. -f2`).
fn create_review_tools_dir(common_dir: &Path) -> Result<PathBuf, Refusal> {
    for _ in 0..16 {
        let dir = common_dir.join(format!("review-tools-trunk.{}.{}", std::process::id(), random_suffix()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(Refusal::Failed(format!("could not create trunk tools dir {}: {err}", dir.display()))),
        }
    }
    Err(Refusal::Failed(format!("no free review-tools-trunk dir name for pid {} under {}", std::process::id(), common_dir.display())))
}

/// Per-process random: `RandomState` is OS-seeded, as `gate::create_private_dir` relies on.
fn random_suffix() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

/// Trunk's `tools/` extracted by `git archive` under the git common dir, so a candidate's copies never run. A stale
/// extraction whose owner pid is dead is cleared first, never by age. Extraction reads the fetched trunk ref.
struct TrunkTools;

impl TrunkTools {
    fn extract(repo: &Path, settings: &Settings) -> Result<PathBuf, Refusal> {
        let common = settings.git.text(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        let common_dir = PathBuf::from(common.map_err(failed)?);
        clear_stale_review_tools(&common_dir);
        let dir = create_review_tools_dir(&common_dir)?;
        let make = || -> anyhow::Result<()> {
                let trunk = settings.trunk_ref();
            // To a file, as `tools/land-batch.sh` does, not a pipe into tar: tar may stop at the archive's end marker
            // before the last block is written, and the writer's broken pipe would then fail a good extraction.
            let tar = dir.join("trunk-tools.tar");
            let tar_arg = tar.to_str().ok_or_else(|| anyhow::anyhow!("path {} is not UTF-8", tar.display()))?;
            let archive = settings.git.run(repo, &["archive", "-o", tar_arg, &trunk, "tools"])?;
            if !archive.status.success() {
                anyhow::bail!("git archive {trunk} tools failed: {}", String::from_utf8_lossy(&archive.stderr).trim());
            }
            // A tar failure refuses, never falls back.
            let what = "tar extract trunk tools";
            let mut cmd = Command::new("tar");
            cmd.arg("-x").arg("-f").arg(&tar).arg("-C").arg(&dir);
            let out = bounded::run(&mut cmd, None, settings.git_timeout_secs, what)?;
            if !out.status.success() {
                anyhow::bail!("{what} exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(())
        };
        if let Err(err) = make() {
            let _ = fs::remove_dir_all(&dir);
            return Err(Refusal::Failed(format!("could not extract trunk tools for review: {err:#}")));
        }
        Ok(dir)
    }
}

fn clear_stale_review_tools(common_dir: &Path) {
    let Ok(entries) = fs::read_dir(common_dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("review-tools-trunk.").and_then(|rest| rest.split('.').next()) else { continue };
        if !owner_alive(pid) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn owner_alive(pid: &str) -> bool {
    let Ok(pid) = pid.parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 sends nothing; it only tests existence and permission.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Whether two trunk profile lists name the same files at the same blob shas.
pub(crate) fn same_profiles(old_profiles: &[LoadedProfile], new_profiles: &[LoadedProfile]) -> bool {
    old_profiles.len() == new_profiles.len()
        && old_profiles.iter().zip(new_profiles).all(|(a, b)| a.path == b.path && a.blob_sha == b.blob_sha)
}

/// Whether `trunk_paths` (what landed on trunk since the head's gate base) is disjoint from `head_paths`
/// and touches no global/shared build or table file and no crate coupled by workspace dependency to any
/// crate in `head_paths`. `merged_tree` must be a checkout of the merged tree so both sides' manifests are
/// reflected in the dependency graph. `ours` rows of the trunk's tools/generated-files.tsv are exempt: the
/// lander's `merge_trunk` regenerates them on the merged tree, so a change to one alone cannot conflict or
/// invalidate the gate.
pub(crate) fn disjoint_paths_safe(
    merged_tree: &Path,
    head_paths: &[String],
    trunk_paths: &[String],
    regenerated: &BTreeSet<String>,
) -> anyhow::Result<bool> {
    if trunk_paths.is_empty() {
        return Ok(true);
    }
    if head_paths.is_empty() {
        return Ok(false);
    }
    let head_paths: Vec<&str> = head_paths.iter().map(String::as_str).filter(|p| !regenerated.contains(*p)).collect();
    let trunk_paths: Vec<&str> = trunk_paths.iter().map(String::as_str).filter(|p| !regenerated.contains(*p)).collect();
    let head_touches_crates = head_paths.iter().any(|p| p.starts_with("crates/"));
    let head_touches_assets = head_paths.iter().any(|p| p.starts_with("assets/"));
    let trunk_touches_crates = trunk_paths.iter().any(|p| p.starts_with("crates/"));
    let trunk_touches_assets = trunk_paths.iter().any(|p| p.starts_with("assets/"));
    if (head_touches_crates && trunk_touches_assets) || (head_touches_assets && trunk_touches_crates) {
        return Ok(false);
    }
    if head_paths.iter().any(|p| is_global_gate_path(p)) {
        return Ok(false);
    }
    let head_set: BTreeSet<&str> = head_paths.iter().copied().collect();
    for path in &trunk_paths {
        if is_global_gate_path(path) || head_set.contains(path) {
            return Ok(false);
        }
    }
    let head_crates = crate_names(&head_paths);
    let trunk_crates = crate_names(&trunk_paths);
    if head_crates.is_empty() || trunk_crates.is_empty() {
        return Ok(true);
    }
    if head_crates.iter().any(|c| trunk_crates.contains(c)) {
        return Ok(false);
    }
    let (deps, rdeps) = workspace_crate_graph(merged_tree)?;
    let coupled_deps = reachable(&head_crates, &deps);
    if trunk_crates.iter().any(|c| coupled_deps.contains(c)) {
        return Ok(false);
    }
    let coupled_rdeps = reachable(&head_crates, &rdeps);
    if trunk_crates.iter().any(|c| coupled_rdeps.contains(c)) {
        return Ok(false);
    }
    Ok(true)
}

/// Paths that affect the whole workspace, shared generated tables, ratchets, toolchain/lint config, or
/// gate profiles and therefore never take the disjoint-path shortcut.
fn is_global_gate_path(path: &str) -> bool {
    const EXACT: &[&str] = &[
        "Cargo.lock", "Cargo.toml", "clippy.toml", "rust-toolchain", "rust-toolchain.toml",
        "docs/tables.md", "docs/how-frank-works.md", "docs/settings.md", "docs/tools.md", "docs/cli-subcommands.md",
    ];
    const PREFIXES: &[&str] = &[
        "owners/", "profiles/", "metrics/", "tests/gate/", "tests/bloat/", "tests/bake/",
        "tests/layers/", "tests/names/", "tests/unwrap/", "tests/unused/", "tools/",
    ];
    EXACT.contains(&path)
        || Path::new(path).file_name().is_some_and(|n| n == "Cargo.toml")
        || path.split('/').next() == Some(".cargo")
        || PREFIXES.iter().any(|p| path.starts_with(p))
}

fn crate_names(paths: &[&str]) -> BTreeSet<String> {
    paths
        .iter()
        .filter_map(|p| p.strip_prefix("crates/")?.split_once('/'))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Builds `(deps, rdeps)` over `crates/*/Cargo.toml` by scanning `"../<dep>"` path dependencies.
fn workspace_crate_graph(repo: &Path) -> anyhow::Result<(BTreeMap<String, Vec<String>>, BTreeMap<String, Vec<String>>)> {
    let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut rdeps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let crates_dir = repo.join("crates");
    if !crates_dir.is_dir() {
        return Ok((deps, rdeps));
    }
    for entry in fs::read_dir(&crates_dir)? {
        let dir = entry?.path();
        let manifest_path = dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let manifest = fs::read_to_string(&manifest_path)?;
        for dep in path_deps_in_manifest(&manifest) {
            deps.entry(name.clone()).or_default().push(dep.clone());
            rdeps.entry(dep).or_default().push(name.clone());
        }
    }
    Ok((deps, rdeps))
}

fn path_deps_in_manifest(manifest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = manifest;
    while let Some(idx) = rest.find("\"../") {
        rest = &rest[idx + 4..];
        if let Some(end) = rest.find('"') {
            let dep = rest[..end].split('/').next().unwrap_or("");
            if !dep.is_empty() && dep != "." && dep != ".." {
                out.push(dep.to_string());
            }
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    out
}

fn reachable(seeds: &BTreeSet<String>, graph: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut visited: BTreeSet<String> = seeds.clone();
    let mut queue: VecDeque<String> = seeds.iter().cloned().collect();
    while let Some(node) = queue.pop_front() {
        if let Some(nexts) = graph.get(&node) {
            for next in nexts {
                if visited.insert(next.clone()) {
                    queue.push_back(next.clone());
                }
            }
        }
    }
    visited
}

