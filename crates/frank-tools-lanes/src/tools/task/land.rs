//! Landing a child's READY branch without a human, when `task.autoLand` is on.
//!
//! A child ends its work by naming the commit it wants landed, and nobody is at the keyboard
//! overnight to run the lander. With `task.autoLand` the root chat runs
//! `tools/land-branch.sh` itself, and the lander's own verdict (its `LANDED` line, or its refusal) is appended to the child's result, so the parent reads the outcome with the report.
//! A project with no `task.landScript` lands each head with its own `frank land <branch>` in its main checkout, when its settings turn the factory on with a check command.
//!
//! Heads that become ready while another is still queued land together through `tools/land-batch.sh`
//! (one gate, one landing, ready order). A missing script keeps the one-head path. A batch that
//! exits non-zero is reported with each head's branch name, then those heads land one at a time.
//!
//! Source: earlier Frank cd5a1377ec8: crates/frank-coding/src/tools/task/land.rs

use std::path::{Path, PathBuf};
use std::time::Duration;

use frank_archive::session_archive::lane_facts::LandStatus;
use frank_loader::playbook_header::{Gate, SeatGates};
use frank_loader::profile::Selected;
use frank_loader::workflow_check::{Review, review_of_head};
use frank_proc::process_groups::{GroupGuard, Pgid, term_group};
use tokio::process::Command;

use super::{agents, brief_check};
#[path = "land/donor.rs"]
mod donor;
use donor::archive_blocker;
#[path = "land/visual.rs"]
mod visual;
pub(super) use visual::split_bin;
#[path = "drain.rs"]
mod drain;
pub(super) use super::reviewed_head::reviewed_head;
pub use super::review_facts::review_counts;
pub use super::verifier_head::named_commits;
use frank_settings::lanes::LanesSettings;

/// Longest `LAND_REVIEW` text the lander receives, in characters. Observed Review text is 385
/// characters at p50, 907 at p90 and 987 at the max per line, and several reviewers joined with
/// ` | ` can run longer. The cap keeps a landings.tsv row readable; the cut ends with `…` so a
/// reader sees that the text was shortened.
const REVIEW_CAP_CHARS: usize = 1500;

/// What a landing attempt came to, with the lander verdict text appended to the lane output.
///
/// `Landed` means a lander run exited 0 and `sha` is the commit it landed. `Refused` means no
/// lander run landed; `reason` is the one-line cause `refusal_reason` takes from `text`.
#[derive(Debug, PartialEq, Eq)]
pub enum Landing {
    Landed { sha: String, text: String },
    /// `may_have_landed` is set when the lander run that decided the refusal was cut at its timeout, exited
    /// `LANDER_UNCONFIRMED`, or a queued batch's drain was dropped before its verdict: the head may still be on
    /// master.
    Refused {
        reason: String,
        text: String,
        may_have_landed: bool,
        status: LandStatus,
    },
}

impl Landing {
    /// The verdict word and findings a held review landing carries, for the implementer's one rework
    /// round. `None` for every other landing and for a refusal that is not the review hold's FAIL or
    /// FINDINGS.
    pub fn held_review_verdict(&self) -> Option<(String, String)> {
        match self {
            Landing::Refused {
                text,
                status: LandStatus::HeldReview,
                ..
            } => held_review_verdict_of(text),
            _ => None,
        }
    }
}

/// The findings text of a held review refusal in `output`, and the verdict word it carried (FAIL or
/// FINDINGS): the last refusal of either word wins, because the landing hold appends the current
/// refusal after the report, so an earlier refusal of the other word must not shadow it. A hit counts
/// only when the marker sits in the refusal header `refused_review` writes — the line starts
/// `reviewer <id> (<model>) returned VERDICT: <word> on <sha8>: ` — so a marker quoted inside the
/// findings text (or anywhere after the header's colon) cannot steal the round. `None` when `output`
/// carries no such refusal.
pub fn held_review_verdict_of(output: &str) -> Option<(String, String)> {
    // Headers are located in the whole text, not line by line: a refusal's findings run to the
    // next header or the end of the text (they are multiline by construction), so the winning
    // header's findings are the slice after its `: ` up to the next header start. Take the last
    // header whose shape matches exactly; a marker quoted inside findings is not a header unless
    // it opens a line with the full `reviewer <id> (<model>) returned …` shape, and the last real
    // header still wins over an earlier one.
    let mut headers: Vec<(usize, String, usize)> = Vec::new();
    for word in ["FAIL", "FINDINGS"] {
        let marker = format!(" returned VERDICT: {word} on ");
        let mut at = 0;
        while let Some(found) = output[at..].find(&marker) {
            let index = at + found;
            let start = output[..index].rfind('\n').map_or(0, |newline| newline + 1);
            let line_head = &output[start..index];
            // The full header shape, anchored at the line start: `reviewer <id> (<model>)` and nothing
            // between the model group and ` returned`, so a quoted `returned VERDICT: …` inside findings
            // on the same line cannot pass as a header.
            let shaped = line_head.strip_prefix("reviewer ").is_some_and(|rest| {
                let Some((id, after_id)) = rest.split_once(' ') else {
                    return false;
                };
                !id.is_empty()
                    && after_id.starts_with('(')
                    && after_id
                        .split_once(')')
                        .is_some_and(|(_, tail)| tail.is_empty())
            });
            if shaped {
                headers.push((index, word.to_owned(), marker.len()));
            }
            at = index + marker.len();
        }
    }
    headers.sort_by_key(|(index, _, _)| *index);
    let &(index, ref word, marker_len) = headers.last()?;
    let after = &output[index + marker_len..];
    let Some((sha8, _)) = after.split_once(": ") else {
        return None;
    };
    if !is_sha8(sha8) {
        return None;
    }
    let findings_start = index + marker_len + sha8.len() + 2;
    let end = headers
        .iter()
        .filter(|(other, _, _)| *other > index)
        .map(|(other, _, _)| other.saturating_sub(1))
        .next()
        .unwrap_or(output.len());
    let findings = output[findings_start..end.min(output.len())].trim();
    (!findings.is_empty()).then(|| (word.clone(), findings.to_owned()))
}

/// `sha8` as `refused_review` writes it: the first 8 chars of a reviewed head, 7–8 lowercase hex
/// when the head was short.
fn is_sha8(text: &str) -> bool {
    (7..=8).contains(&text.len())
        && !text.is_empty()
        && text.chars().all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
}

/// The landing kind of a brief, from its `playbook:` line, for `LAND_KIND`: `bug` for bug-fix and
/// perf-issue, `feature` for feature, prototype and visual-parity, `refactor` for refactoring,
/// `docs` for authoring-a-skill, `chore` for any other playbook, and `unknown` when the brief names
/// no playbook.
pub fn playbook_kind(brief: &str) -> &'static str {
    let Some(playbook) = brief_check::playbook_of(brief) else {
        return "unknown";
    };
    let name = playbook.strip_suffix(".md").unwrap_or(&playbook);
    if name.starts_with("bug-fix") || name.starts_with("perf-issue") {
        "bug"
    } else if ["feature", "prototype", "visual-parity"]
        .iter()
        .any(|kind| name.starts_with(kind))
    {
        "feature"
    } else if name.starts_with("refactoring") {
        "refactor"
    } else if name.starts_with("authoring-a-skill") {
        "docs"
    } else {
        "chore"
    }
}

/// The seat gates the brief's playbook sets, resolved from the profile the daemon runs. A brief that
/// names no playbook, or a name the profile does not hold, gives every seat `Off`. A brief whose setup
/// runs no review turns the reviewer gate `Off`.
pub fn playbook_gates(brief: &str, selected: &Selected) -> SeatGates {
    let Some(file) = brief_check::playbook_of(brief) else {
        return SeatGates::default();
    };
    let name = file.strip_suffix(".md").unwrap_or(&file);
    let mut gates = selected
        .playbook(name, &mut Vec::new())
        .map(|playbook| playbook.gates)
        .unwrap_or_default();
    if frank_loader::brief::says_no_review(brief) {
        gates.reviewer = Gate::Off;
    }
    gates
}

/// The lane's brief: `task` itself when it names a playbook, else the session journal's first user
/// message. A resumed lane's task is a continuation instruction with no `playbook:` line, so the
/// playbook its seats come from is only in the brief — the same text its chat was started with.
pub fn brief_of(task: &str, transcript: Option<&std::path::Path>) -> String {
    if frank_loader::workflow_check::playbook_named(task).is_some() {
        return task.to_owned();
    }
    transcript
        .and_then(|path| frank_session::session::SessionManager::open_read_only(path).ok())
        .and_then(|session| session.original_brief().ok().flatten())
        .unwrap_or_else(|| task.to_owned())
}

/// Lands the branch `output` names, when its first line reads `READY <sha>`, and appends what the
/// lander said. An output that is not a READY result is left as it is, and so is a `READY <sha>` from a run
/// that cannot commit (`write` false): its report names no landing. `kind` is the brief's
/// landing kind (`playbook_kind`), passed to the lander as `LAND_KIND`; `transcript` is the lane's
/// session file, passed as `LAND_TRANSCRIPT`.
pub async fn land(
    cwd: &Path,
    output: &mut String,
    req: &LandRequest<'_>,
    timeout: Duration,
) {
    land_env(cwd, output, &[], req, timeout).await;
}

/// What one landing needs from its lane: the brief's landing kind, the lane's session file, the review
/// rule the hold applies, the landing scripts the settings name, the trunk heads land onto, and the run's write grant
/// (`claim_check::landing_claim` reads a READY sha as a claim only for a run that can commit).
#[derive(Clone, Copy)]
pub struct LandRequest<'a> {
    pub kind: &'a str,
    pub transcript: Option<&'a Path>,
    pub review: &'a ReviewRule,
    /// The seat gates the brief's playbook sets; the review hold refuses a required seat with no verdict.
    pub gates: SeatGates,
    pub scripts: &'a frank_settings::task::LandingScripts,
    pub trunk: &'a str,
    pub write: bool,
    pub stale_timeout: Duration,
    pub stale_hook: Option<StaleRetryHook>,
    pub stale_record: Option<&'a Path>,
}

/// A STALE branch handed to the daemon batch hook: what the batch needs to land it.
#[derive(Clone)]
pub struct StaleJob {
    pub root: PathBuf,
    pub branch: String,
    pub sha: String,
    pub batch_script: String,
    pub extra_env: Vec<(String, String)>,
    pub trunk: String,
    pub timeout: Duration,
    pub record_path: PathBuf,
}

/// The daemon hook that queues a `StaleJob` and returns the batch id it joined.
pub type StaleRetryHook = fn(StaleJob) -> Result<String, String>;

/// The `lanes.review*` settings the review hold reads: the seat whose reviewer children gate a head,
/// the base a head's changed files are read from, and the paths that make a change need a reviewer.
#[derive(Debug, Clone)]
pub struct ReviewRule {
    pub seat: String,
    /// The verifier seat (`lanes.verifierSeat`) whose newest child gates a head.
    pub verifier: String,
    pub base: String,
    pub paths: Vec<String>,
    /// The most bytes of a reviewer's findings a refusal carries (`lanes.reviewFindingsBytes`).
    pub findings_bytes: usize,
    /// The resolved archive DB path the archive blocker reads; `None` checks no archive rows.
    pub archive: Option<PathBuf>,
    /// Why the archive path could not be resolved, when it could not; the archive blocker refuses
    /// fail-closed on it instead of silently checking no archive rows.
    pub archive_error: Option<String>,
}

impl ReviewRule {
    pub fn of(lanes: &LanesSettings) -> Self {
        Self {
            seat: lanes.review_seat.clone(),
            verifier: lanes.verifier_seat.clone(),
            base: lanes.review_base.clone(),
            paths: lanes.review_paths.clone(),
            findings_bytes: lanes.review_findings_bytes,
            archive: None,
            archive_error: None,
        }
    }

    /// The archive the archive blocker reads, resolved by the caller from its agent dir and the
    /// `sessionSearch.archivePath` setting. A resolution error is kept on the rule, so the archive
    /// blocker refuses fail-closed rather than checking no archive rows.
    pub fn with_archive_result(mut self, resolved: Result<PathBuf, String>) -> Self {
        match resolved {
            Ok(path) => self.archive = Some(path),
            Err(error) => self.archive_error = Some(error),
        }
        self
    }
}

/// The same landing for the daemon's settle of a top-level lane (`frank lane spawn` with no
/// `--parent`) that no `task` call collects: `LAND_INSTALL=0`
/// defers the install, because `frank update` re-execs the daemon image and the settle runs on the
/// daemon's event loop. The next parent-side landing or `tools/drain.sh --land` installs. `kind` is
/// the brief's landing kind, passed as `LAND_KIND`; `transcript` is the lane's session file, passed
/// as `LAND_TRANSCRIPT`. Returns `None` when `output` has no READY sha, else the landing.
pub async fn land_deferred(
    cwd: &Path,
    output: &mut String,
    req: &LandRequest<'_>,
    timeout: Duration,
) -> Option<Landing> {
    land_env(cwd, output, &[("LAND_INSTALL", "0")], req, timeout).await
}

/// The review hold every READY head faces before it lands, on every landing path (an earlier issue,
/// an earlier issue). It runs in `land_env`. `Ok` is the case the head may land on, `Err` the refusal line.
/// `transcript` is the lane's session file, `sha` the head, `rule` the `lanes.review*` settings. The
/// reviewed head is `reviewed_head`: the head itself, or the commit below the mechanical commits the
/// gate made after the review. A head with no reviewer child is judged by `workflow_check::review_of_head`:
/// a head whose change needs no reviewer passes with `no review needed: <why>`, and one that needs one
/// is refused. `trunk` is the trunk ref a mechanical merge brings in. `exact_head` (the project lander) counts only a
/// review of `sha` itself, never of an earlier commit below mechanical ones. A reviewer counts only when the head it records (`transcript_head`) is the reviewed head,
/// and a counted one must also have started at or after the reviewed head's commit time. A head whose reviewer children ran passes only when each such child completed with
/// VERDICT: PASS; a FAIL is refused on every path. A finding-free completed BLOCKED winner (BLOCKEDF) is skipped only beside a completed PASS winner. A child that ended without completing (failed, cancelled, budget) returned no verdict, so it is not counted and does not veto;
/// at least one counted PASS is still required. A reviewer's verdict word is the word after the last `VERDICT:` in its yield's explanation, else in
/// its report, else in its last assistant text (`lane_report::transcript_verdict_word`). A verifier's word is the `VERDICT` line of its report (`lane_report::verifier_verdict_word`), else its yield's `status`; only the newest verifier (by `at`) gates (#428: a later PASS supersedes an earlier FAIL, a still-running verifier (`duration_ms` `None`) refuses). After the child-ledger checks pass, the archive's `review_runs` rows for both the landing tip and the reviewed head are checked too: a FAIL or FINDINGS row with at least one finding row refuses the landing as a reviewer refusal (a bare verdict row is INVALID and vetoes nothing), and an archive that exists but cannot be resolved, stat'ed, opened, or read refuses fail-closed naming the head.
pub fn review_hold(
    transcript: Option<&Path>,
    cwd: &Path,
    sha: &str,
    rule: &ReviewRule,
    gates: SeatGates,
    trunk: &str,
    exact_head: bool,
) -> Result<String, String> {
    // A claim names its head in full: an abbreviation would match any full id beginning with it.
    if sha.len() != 40 {
        return Err(format!(
            "the READY claim {sha} is not a full 40-character sha, so no review can be matched to it; yield the full sha"
        ));
    }
    let reviewed = if exact_head {
        sha.to_owned()
    } else {
        reviewed_head(cwd, sha, trunk)
    };
    let sha8 = reviewed.get(..8).unwrap_or(reviewed.as_str());
    let head_ms = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["log", "-1", "--format=%ct", reviewed.as_str()])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map(|secs| secs.saturating_mul(1000));
    let Some(head_ms) = head_ms else {
        return Err(format!(
            "cannot read the commit time of {sha8}, so its review cannot be placed"
        ));
    };
    let children = transcript.map(|path| frank_archive::child_ledger::read(&agents::dir_of_path(path))).unwrap_or_default();
    let verifying: Vec<&frank_archive::child_ledger::ChildEntry> = [&rule.verifier[..]].into_iter().flat_map(|seat| super::review_facts::reviews_of(&children, seat, sha, &reviewed)).filter(|child| child.started >= head_ms && counts_for_hold(child)).collect();
    if gates.verifier == Gate::Required && verifying.is_empty() {
        return Err(format!(
            "required verifier child returned no verdict on {sha8} (verifier_gate: required)"
        ));
    }
    // #428: newest verifier by `at` gates; a still-running one refuses via pass_of.
    if let Some(child) = verifying.iter().find(|c| c.duration_ms.is_none()).or_else(|| verifying.iter().max_by_key(|c| c.at)) {
        pass_of(child, &rule.verifier, sha8, rule.findings_bytes, true)?;
        visual::check(child, gates.verifier, cwd, sha, trunk)?;
    }
    let reviewing: Vec<&frank_archive::child_ledger::ChildEntry> = super::review_facts::reviews_of(&children, &rule.seat, sha, &reviewed).into_iter().filter(|child| child.started >= head_ms && counts_for_hold(child)).collect();
    if gates.reviewer == Gate::Required && reviewing.is_empty() {
        return Err(format!(
            "required reviewer child returned no verdict on {sha8} (reviewer_gate: required)"
        ));
    }
    if reviewing.is_empty() {
        return match review_of_head(cwd, &rule.base, sha, &[], &rule.paths) {
            Ok(Review::NotNeeded(why)) => match archive_blocker(rule, &[sha, reviewed.as_str()], sha8, cwd, sha, trunk) {
                Ok(Some(refusal)) | Err(refusal) => Err(refusal),
                Ok(None) => Ok(format!("no review needed: {why}")),
            },
            Ok(Review::Missing { touched, reason }) => Err(format!(
                "no reviewer child ran on {sha8}, so the head has no PASS; the rule asks for one: {reason} ({})",
                touched.join(", ")
            )),
            Ok(Review::Reviewers(_)) => Err(format!(
                "no reviewer child ran on {sha8}, so the head has no PASS"
            )),
            Err(error) => Err(format!(
                "cannot list the files {sha8} changes from {}, so its review requirement is unknown: {error:#}",
                rule.base
            )),
        };
    }
    // Newest per model gates; BLOCKEDF skipped only beside a PASS, else `pass_of` refuses.
    let winners = super::reviewer_tier::newest_per_model(&reviewing);
    let has_pass = winners.iter().any(|child| super::review_facts::is_completed_pass(child));
    let mut passes = Vec::new();
    for child in &winners {
        if !(has_pass && super::review_facts::is_finding_free_blocked(child)) { passes.push(pass_of(child, &rule.seat, sha8, rule.findings_bytes, false)?); }
    }
    if let Some(refusal) =
        archive_blocker(rule, &[sha, reviewed.as_str()], sha8, cwd, sha, trunk)?
    {
        return Err(refusal);
    }
    Ok(format!("reviewed by {}", passes.join("; ")))
}

fn counts_for_hold(child: &frank_archive::child_ledger::ChildEntry) -> bool { child.duration_ms.is_none() || child.status == "completed" }

/// The refusal a reviewer's verdict makes: the verdict word, then what it found, so the implementer's
/// one rework round gets those findings verbatim. `held_review_verdict_of` reads this line back.
fn refused_review(id: &str, model: &str, word: &str, sha8: &str, findings: &str) -> String {
    format!("reviewer {id} ({model}) returned VERDICT: {word} on {sha8}: {findings}")
}

/// The text a rework round sends the lane whose head a reviewer refused: the findings verbatim, and
/// what to do with them, so the lane repairs the work it already did. `word` is the verdict the held
/// review carried (FAIL or FINDINGS), so the prompt never names a verdict the reviewer did not give.
pub fn rework_text_for(word: &str, findings: &str) -> String {
    format!(
        "A reviewer refused your head and returned VERDICT: {word}. Fix exactly these findings on the work you already did; do not start the task over and do not redo work these findings do not name:\n\n{findings}"
    )
}

/// Claims the one rework round a reviewer's FAIL gives a lane: writes the `review-rework` marker
/// beside the child ledger `transcript` owns, and `Err`s when a round was already taken. One owner
/// for the bound, so the `task` child path and the daemon's lane settle cannot each take their own.
pub fn take_rework_round(transcript: &Path, findings: &str) -> Result<(), String> {
    take_round(transcript, findings)
}

/// Removes the marker `take_rework_round` wrote, for a start that was refused. Safe only because
/// `take_round` refuses an existing marker, so the caller wrote this one itself.
pub fn give_back_rework_round(transcript: &Path) {
    let guard = rework_guard(transcript);
    if let Err(error) = std::fs::remove_file(&guard)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "frank: cannot give the rework round back in {}: {error}",
            guard.display()
        );
    }
}

/// A rework round that was taken and has not started, as its marker records it. `head` and `repo`
/// may be empty.
#[derive(Debug, Clone)]
pub struct PendingRework {
    pub lane: String,
    pub word: String,
    pub head: String,
    pub repo: PathBuf,
    pub findings: String,
}

/// The first line of a marker whose round has not started. A marker without it is a started round,
/// which is also how an older build wrote every marker.
const PENDING_REWORK: &str = "review-rework pending\n";

/// `take_rework_round` for a round that waits before it starts: the marker keeps what a later
/// daemon start needs to run it.
pub fn take_pending_rework_round(transcript: &Path, round: &PendingRework) -> Result<(), String> {
    let PendingRework { lane, word, head, repo, findings } = round;
    take_round(
        transcript,
        &format!("{PENDING_REWORK}{lane}\t{word}\t{head}\t{}\n{findings}", repo.display()),
    )
}

/// The round `transcript`'s marker holds as not started: `None` for no marker or a started one.
pub fn pending_rework(transcript: &Path) -> Option<PendingRework> {
    let text = std::fs::read_to_string(rework_guard(transcript)).ok()?;
    let (header, findings) = text.strip_prefix(PENDING_REWORK)?.split_once('\n')?;
    let mut fields = header.split('\t');
    Some(PendingRework {
        lane: fields.next()?.to_owned(),
        word: fields.next()?.to_owned(),
        head: fields.next()?.to_owned(),
        repo: PathBuf::from(fields.next()?),
        findings: findings.to_owned(),
    })
}

/// Records that a pending round has started, or will never start: the marker keeps the findings
/// only. A marker that is not pending is left as it is.
pub fn mark_rework_started(transcript: &Path) {
    let Some(round) = pending_rework(transcript) else {
        return;
    };
    let guard = rework_guard(transcript);
    if let Err(error) = write_marker(&guard, &round.findings) {
        eprintln!(
            "frank: cannot mark the rework round started in {}: {error}",
            guard.display()
        );
    }
}

/// Claims the round by writing `marker`, unless one is already there.
fn take_round(transcript: &Path, marker: &str) -> Result<(), String> {
    let guard = rework_guard(transcript);
    if guard.is_file() {
        return Err(format!(
            "it already took its one rework round on {}; a second reviewer FAIL starts no second round",
            guard.display()
        ));
    }
    let dir = agents::dir_of_path(transcript);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot record the rework round in {}: {error}", dir.display()))?;
    write_marker(&guard, marker)
        .map_err(|error| format!("cannot record the rework round in {}: {error}", guard.display()))
}

/// Replaces the marker whole, through a sibling temp file, so a kill never leaves half of one.
fn write_marker(guard: &Path, text: &str) -> std::io::Result<()> {
    let temp = guard.with_extension("tmp");
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, guard)
}

/// Where the one-rework-round bound for a lane lives: beside the child ledger its session owns, so it
/// travels with the session and a lane resumed from it keeps its bound.
fn rework_guard(transcript: &Path) -> PathBuf {
    agents::dir_of_path(transcript).join("review-rework")
}

/// The PASS line of one `role` child (`reviewer` or `verifier`) that ran at the head `sha8`: it must have
/// ended, completed, and its verdict word must be PASS. Any other outcome is the refusal line.
fn pass_of(
    child: &frank_archive::child_ledger::ChildEntry,
    role: &str,
    sha8: &str,
    findings_bytes: usize,
    verifier: bool,
) -> Result<String, String> {
    let model = child.model.as_deref().unwrap_or("unknown");
    // A child started again after its last run has an old `completed` status and transcript
    // until that run ends; only an end written after the latest start counts as its review.
    if child.duration_ms.is_none() {
        return Err(format!(
            "{role} {} ({model}) has not ended its run on {sha8}, so it has no VERDICT line",
            child.id
        ));
    }
    let path = match (child.status.as_str(), &child.transcript) {
        ("completed", Some(path)) => path,
        (status, _) => {
            return Err(format!(
                "{role} {} ({model}) ended {status} with no VERDICT line on {sha8}",
                child.id
            ));
        }
    };
    let word = if verifier {
        frank_session::session::lane_report::verifier_verdict_word(path)
    } else {
        frank_session::session::lane_report::transcript_verdict_word(path)
    };
    let Some(word) = word else {
        return Err(format!(
            "{role} {} ({model}) has no VERDICT line on {sha8}",
            child.id
        ));
    };
    if word != "PASS" {
        if !verifier {
            let findings = super::review_facts::reviewer_findings(path, findings_bytes);
            return Err(refused_review(&child.id, model, &word, sha8, &findings));
        }
        return Err(format!(
            "{role} {} ({model}) returned VERDICT: {word} on {sha8}. Next: fix and verify a new head; a later verifier PASS on that new head supersedes this {word}.",
            child.id
        ));
    }
    Ok(format!("{} ({model}) VERDICT: PASS", child.id))
}

/// The notes ref that holds each head's review PASS; `record_pass` writes it.
const PASS_NOTES_REF: &str = "--ref=frank-review";

/// Records the review hold's `case` on `sha` as a note in `frank-review`. The first line starts with
/// `PASS`; the case follows on the next line.
pub fn record_pass(cwd: &Path, sha: &str, case: &str) -> Result<(), String> {
    let sha8 = sha.get(..8).unwrap_or(sha);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "notes",
            PASS_NOTES_REF,
            "add",
            "-f",
            "-m",
            &format!("PASS {sha}\n{case}"),
            sha,
        ])
        .output()
        .map_err(|error| format!("could not record the review PASS on {sha8}: {error}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "could not record the review PASS on {sha8}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Lands with `extra_env` set on the lander's process, and `LAND_REVIEW`, `LAND_KIND` and, when the
/// lane has a transcript, `LAND_TRANSCRIPT` set too. Returns `None` when `output` has no READY
/// sha; otherwise appends the landing text to `output` and returns the landing.
async fn land_env(
    cwd: &Path,
    output: &mut String,
    extra_env: &[(&str, &str)],
    req: &LandRequest<'_>,
    timeout: Duration,
) -> Option<Landing> {
    let LandRequest {
        kind,
        transcript,
        review,
        gates,
        scripts,
        trunk,
        write,
        stale_timeout,
        stale_hook,
        stale_record,
    } = *req;
    // A project with no `task.landScript` has no lander to judge its head, so its reviewer is required.
    let project_lands = scripts.project.is_some() && scripts.lander.is_empty();
    let gates = if project_lands {
        SeatGates {
            reviewer: Gate::Required,
            ..gates
        }
    } else {
        gates
    };
    let sha = frank_archive::claim_check::landing_claim(output.as_str(), write)?;
    // A sha this repo does not hold is a commit in another repository, so there is nothing
    // to land here and the report stands.
    let holds = {
        let (check_cwd, check_sha) = (cwd.to_path_buf(), sha.clone());
        tokio::task::spawn_blocking(move || frank_archive::claim_check::repo_holds(&check_cwd, &check_sha))
            .await
    };
    match holds {
        Ok(true) => {}
        Ok(false) => return None,
        Err(_) => {
            let text = format!(
                "the repo check did not finish on {}",
                sha.get(..8).unwrap_or(&sha)
            );
            drain::comment_refused(cwd, &sha, &text, timeout, trunk).await;
            return Some(refused(text));
        }
    }
    let hold = {
        let (hold_transcript, hold_cwd, hold_sha, hold_review, hold_trunk) = (
            transcript.map(Path::to_path_buf),
            cwd.to_path_buf(),
            sha.clone(),
            review.clone(),
            trunk.to_owned(),
        );
        tokio::task::spawn_blocking(move || -> Result<String, String> {
            let case = review_hold(
                hold_transcript.as_deref(),
                &hold_cwd,
                &hold_sha,
                &hold_review,
                gates,
                &hold_trunk,
                project_lands,
            )?;
            if let Err(error) = record_pass(&hold_cwd, &hold_sha, &case) {
                eprintln!("land: git notes {PASS_NOTES_REF} on {hold_sha}: {error}");
            }
            Ok(case)
        })
        .await
    };
    let hold = match hold {
        Ok(hold) => hold,
        Err(_) => Err(format!(
            "the review hold did not finish on {}",
            sha.get(..8).unwrap_or(&sha)
        )),
    };
    let case = match hold {
        Ok(case) => case,
        Err(text) => {
            drain::comment_refused(cwd, &sha, &text, timeout, trunk).await;
            output.push_str("\n\n");
            output.push_str(&text);
            return Some(Landing::Refused {
                reason: text.clone(),
                text,
                may_have_landed: false,
                status: LandStatus::HeldReview,
            });
        }
    };
    let review = review_text(output.as_str());
    let record = if review.is_empty() {
        case.clone()
    } else {
        format!("{case} | {review}")
    };
    output.push_str("\n\n");
    output.push_str(&format!("review hold: {case}"));
    let transcript = transcript.map(|path| path.to_string_lossy().into_owned());
    let mut env = extra_env.to_vec();
    env.push(("LAND_REVIEW", record.as_str()));
    env.push(("LAND_KIND", kind));
    if let Some(path) = &transcript {
        env.push(("LAND_TRANSCRIPT", path.as_str()));
    }
    let landing = match repo_root(cwd).await {
        Some(root) => {
            let batch = root.join(&scripts.batch);
            if !scripts.batch.is_empty() && batch.is_file() {
                drain::enqueue_and_drain(
                    &root,
                    &sha,
                    env,
                    timeout,
                    stale_timeout,
                    stale_hook,
                    stale_record,
                    scripts,
                    trunk,
                )
                .await
            } else {
                landed(LandedInputs {
                    root: &root,
                    sha: &sha,
                    extra_env: &env,
                    timeout,
                    stale_timeout,
                    stale_hook,
                    stale_record,
                    scripts,
                    trunk,
                    emit: &mut print_issue_comment,
                })
                .await
            }
        }
        None => refused(format!(
            "autoLand: {cwd:?} is not inside a git worktree, so nothing landed"
        )),
    };
    match &landing {
        Landing::Landed { .. } => {}
        // A pull request is opened for a person to merge, so it is not a refusal to comment on.
        Landing::Refused { status: LandStatus::PullRequest, .. } => {}
        Landing::Refused { status: LandStatus::Stale, reason, text, may_have_landed: false }
            if reason.contains("landing: retrying as BATCH") || text.contains("landing: retrying as BATCH") => {}
        Landing::Refused {
            reason,
            may_have_landed: false,
            ..
        } => {
            drain::comment_refused(cwd, &sha, reason, timeout, trunk).await;
        }
        // A lander cut at its timeout, a batch whose drain was dropped, or an unconfirmed push may still have pushed
        // the head: no refusal is posted.
        Landing::Refused {
            may_have_landed: true,
            ..
        } => {}
    }
    let text = match &landing {
        Landing::Landed { text, .. } | Landing::Refused { text, .. } => text,
    };
    output.push_str("\n\n");
    output.push_str(text);
    Some(landing)
}

/// The text of a queued head whose batch drain was dropped before the batch's verdict (an earlier issue). The detached
/// lander may still land the head, so the refusal is not commented.
const BATCH_DROPPED: &str = "autoLand: batch dropped before a verdict";

/// A refused landing whose reason is read from its own text.
fn refused(text: String) -> Landing {
    Landing::Refused {
        reason: refusal_reason(&text),
        text,
        may_have_landed: false,
        status: LandStatus::Refused,
    }
}

/// A refusal whose lander may still have pushed the head (a run cut at its timeout, a dropped batch drain, or an
/// unconfirmed push), so no comment is posted for it.
fn refused_maybe_landed(text: String) -> Landing {
    Landing::Refused {
        reason: refusal_reason(&text),
        text,
        may_have_landed: true,
        status: LandStatus::Refused,
    }
}

/// The url of the pull request a `frank land` run opened: the `PULL REQUEST <url>` line it printed.
fn pull_request_url(output: &str) -> Option<&str> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("PULL REQUEST "))
        .map(str::trim)
}

/// The `issue comment: ` lines one lander run printed.
fn issue_comments(output: &str) -> impl Iterator<Item = &str> {
    output
        .lines()
        .filter(|line| line.starts_with("issue comment: "))
}

/// The daemon log line for one `issue comment:` line a lander run printed. A run hands its lines over as
/// it returns, so a drain cancelled after a run loses none of that run's lines.
fn print_issue_comment(line: &str) {
    eprintln!("frank-daemon: {line}");
}

/// The one line that names why a landing was refused: the last line starting with a refusal
/// marker, else the last non-empty line that is not an `autoLand:` note, else the whole text.
/// Tabs become spaces and the result is cut to 300 characters.
fn refusal_reason(text: &str) -> String {
    const MARKERS: [&str; 13] = [
        "STALE ",
        "CONFLICT",
        "conflict:",
        "RED",
        "UNRUN",
        "DIRTY",
        "TIMEOUT",
        "PUSH-FAILED",
        "MOVED",
        "NOBRANCH",
        "RETRY",
        "NOT-INSTALLED",
        "refresh:",
    ];
    let lines: Vec<&str> = text.lines().collect();
    let line = lines
        .iter()
        .rev()
        .copied()
        .find(|line| MARKERS.iter().any(|marker| line.starts_with(marker)))
        .or_else(|| {
            lines
                .iter()
                .rev()
                .copied()
                .find(|line| !line.trim().is_empty() && !line.starts_with("autoLand:"))
        });
    let reason = line.map_or_else(|| text.trim().to_owned(), str::to_owned);
    reason.replace('\t', " ").chars().take(300).collect()
}

/// The last line of the verdict a lander cut at its timeout leaves, after the output it printed before the
/// cut: the head may already be on master.
const LANDER_OVERRAN: &str = "the land was still running when the settle stopped waiting";

/// The exit code `tools/land-branch.sh` gives a push it made that the trunk read-back could not confirm.
const LANDER_UNCONFIRMED: i32 = 12;

/// The env var that lets a `frank land` run from the daemon's settle, which a lane's own tools never do
/// (`frank-build`'s `refusal::LAND_FROM_LANE_ENV`; this crate does not depend on `frank-build`).
const LAND_FROM_LANE_ENV: &str = "FRANK_LAND_FROM_LANE";

/// Inputs of one `landed` run.
struct LandedInputs<'a> {
    root: &'a Path,
    sha: &'a str,
    extra_env: &'a [(&'a str, &'a str)],
    timeout: Duration,
    stale_timeout: Duration,
    stale_hook: Option<StaleRetryHook>,
    stale_record: Option<&'a Path>,
    scripts: &'a frank_settings::task::LandingScripts,
    trunk: &'a str,
    emit: &'a mut (dyn FnMut(&str) + Send),
}

/// Lands `sha` from the first branch whose lander exits 0. A STALE branch merging cleanly
/// onto `trunk` is handed to the daemon batch hook as pending (no inline retry, #128); the settle
/// timeout bounds the first run only.
async fn landed(request: LandedInputs<'_>) -> Landing {
    let LandedInputs {
        root,
        sha,
        extra_env,
        timeout,
        stale_timeout,
        stale_hook,
        stale_record,
        scripts,
        trunk,
        emit,
    } = request;
    let branches = branches_at(root, sha).await;
    if branches.is_empty() {
        return refused(format!(
            "autoLand: no branch in {root:?} has head {sha}, so nothing landed"
        ));
    }
    // A project with no `task.landScript` lands by its own `frank land <branch>`, when it has one.
    let project = scripts.project.as_ref().filter(|_| scripts.lander.is_empty());
    if project.is_none() && scripts.lander.is_empty() {
        return refused("autoLand: task.landScript is not set, so nothing landed".to_owned());
    }
    let lander = root.join(&scripts.lander);
    if project.is_none() && !lander.is_file() {
        return refused(format!(
            "autoLand: {} is missing, so nothing landed",
            lander.display()
        ));
    }
    let project_env: Vec<(&str, &str)> = extra_env
        .iter()
        .copied()
        .chain([(LAND_FROM_LANE_ENV, "1")])
        .collect();
    let sha8 = sha.get(..8).unwrap_or(sha);
    let mut text = String::new();
    let mut won = false;
    let mut overran = false;
    // Queued retry is pending, not a refusal: keep trying alternates (another branch may
    // hold this commit); it returns only when nothing lands.
    let mut queued: Option<String> = None;
    for branch in branches {
        let verdict = match project {
            Some(project) => {
                run_with_args(
                    &project.frank,
                    &project.checkout,
                    &["land".to_owned(), branch.clone()],
                    &project_env,
                    timeout,
                    format!("frank land {branch}"),
                )
                .await
            }
            None => {
                run(
                    &lander,
                    &scripts.lander,
                    root,
                    &format!("origin/{branch}"),
                    extra_env,
                    timeout,
                )
                .await
            }
        };
        for line in issue_comments(&verdict.text) {
            emit(line);
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&verdict.to_string());
        overran |= verdict.overran;
        // `frank land` exits 0 after it opens a pull request: the head is not on trunk, so nothing landed.
        if project.is_some()
            && let Some(url) = pull_request_url(&verdict.text)
        {
            return Landing::Refused {
                reason: format!("PULL REQUEST {url}"),
                text,
                may_have_landed: false,
                status: LandStatus::PullRequest,
            };
        }
        // The push may have landed and the lander must not run again for it: stop here, before any queued retry.
        if verdict.unconfirmed() {
            return refused_maybe_landed(text);
        }
        if verdict.stale() && !scripts.batch.is_empty() && merges_clean(root, &branch, trunk).await {
            match (stale_hook, stale_record) {
                (Some(hook), Some(record)) => {
                    let job = StaleJob {
                        root: root.to_path_buf(),
                        branch: branch.clone(),
                        sha: sha.to_owned(),
                        batch_script: scripts.batch.clone(),
                        extra_env: extra_env
                            .iter()
                            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                            .collect(),
                        trunk: trunk.to_owned(),
                        timeout: stale_timeout,
                        record_path: record.to_path_buf(),
                    };
                    match hook(job) {
                        Ok(batch_id) => {
                            queued = Some(format!("landing: retrying as BATCH head={sha8} batch={batch_id}"));
                        }
                        Err(error) => {
                            text.push_str(&format!("\nlanding: retrying as BATCH failed: {error}"));
                        }
                    }
                }
                _ => {
                    let reason = "landing: retrying as BATCH unavailable: no daemon batch hook".to_owned();
                    return Landing::Refused {
                        text: format!("{text}\n{reason}"),
                        reason,
                        may_have_landed: overran,
                        status: LandStatus::Stale,
                    };
                }
            }
        }
        if verdict.lands() {
            won = true;
            break;
        }
    }
    if won {
        Landing::Landed {
            sha: sha.to_owned(),
            text,
        }
    } else if let Some(reason) = queued {
        Landing::Refused {
            text: format!("{text}\n{reason}"),
            reason,
            may_have_landed: overran,
            status: LandStatus::Stale,
        }
    } else if overran {
        refused_maybe_landed(text)
    } else {
        refused(text)
    }
}

/// Whether `origin/<branch>` merges cleanly onto `trunk`, by `git merge-tree`'s exit
/// status: only exit 0 is clean.
async fn merges_clean(root: &Path, branch: &str, trunk: &str) -> bool {
    Command::new("git")
        .args([
            "merge-tree",
            "--write-tree",
            trunk,
            &format!("origin/{branch}"),
        ])
        .current_dir(root)
        .output()
        .await
        .is_ok_and(|out| out.status.success())
}

/// One lander run's verdict.
struct Verdict {
    command: String,
    outcome: String,
    /// The lander's exit code, `None` when it never ran to completion.
    code: Option<i32>,
    text: String,
    /// The lander was cut at its timeout, so it may have pushed the head.
    overran: bool,
}

impl Verdict {
    fn lands(&self) -> bool {
        self.code == Some(0)
    }

    /// The lander pushed but could not confirm the push, so the commit may have landed (`LANDER_UNCONFIRMED`).
    fn unconfirmed(&self) -> bool {
        self.code == Some(LANDER_UNCONFIRMED)
    }

    /// A STALE refusal: exit 2 with a `STALE ` line from `tools/land-branch.sh`. A CONFLICT exit 2
    /// has no STALE line, so it is not stale.
    fn stale(&self) -> bool {
        self.code == Some(2) && self.text.lines().any(|line| line.starts_with("STALE "))
    }
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "autoLand: {} {}\n{}",
            self.command, self.outcome, self.text
        )
    }
}

/// One lander run on `refname`. `shown` is the lander as the setting names it, so the verdict reads
/// the same as the batch and retry runs do.
async fn run(
    lander: &Path,
    shown: &str,
    root: &Path,
    refname: &str,
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Verdict {
    run_with_args(
        lander,
        root,
        &[refname.to_owned()],
        extra_env,
        timeout,
        format!("{shown} {refname}"),
    )
    .await
}

async fn run_with_args(
    lander: &Path,
    root: &Path,
    args: &[String],
    extra_env: &[(&str, &str)],
    timeout: Duration,
    command_text: String,
) -> Verdict {
    let mut command = Command::new(lander);
    command
        .args(args)
        .current_dir(root)
        .envs(extra_env.iter().copied())
        .process_group(0)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut overran = false;
    let (outcome, code, text) = match command.spawn() {
        Err(error) => ("could not start".to_owned(), None, error.to_string()),
        Ok(child) => {
            let Some(pgid) = child.id().and_then(Pgid::new) else {
                return Verdict {
                    command: command_text,
                    outcome: "could not start".to_owned(),
                    code: None,
                    text: "the spawned lander has no process id".to_owned(),
                    overran: false,
                };
            };
            let mut guard = GroupGuard::track(pgid);
            let wait = child.wait_with_output();
            // The timer must not drop the Child before stop_stragglers: kill_on_drop would SIGKILL
            // the lander before its EXIT trap releases land.lock.
            tokio::pin!(wait);
            match tokio::time::timeout(timeout, &mut wait).await {
                Ok(Ok(out)) => {
                    let text = output_text(&out);
                    let outcome = match out.status.code() {
                        Some(LANDER_UNCONFIRMED) => format!(
                            "exited {LANDER_UNCONFIRMED}: pushed but not confirmed, the commit may have landed; not landing it again"
                        ),
                        Some(code) => format!("exited {code}"),
                        None => "was killed by a signal".to_owned(),
                    };
                    (outcome, out.status.code(), text)
                }
                Ok(Err(error)) => ("could not start".to_owned(), None, error.to_string()),
                Err(_) => {
                    overran = true;
                    // The lander setsid's out of this group (land-branch.sh detach_from_caller).
                    // SIGTERM lets that waiter forward the signal to the new session before SIGKILL.
                    term_group(pgid);
                    // The output the run printed before the cut is still its output: its `issue comment:`
                    // lines reach the sink as a run that returns does. The wait is read before
                    // stop_stragglers, which reaps the leader and leaves this wait with ECHILD.
                    let late = match tokio::time::timeout(Duration::from_secs(1), &mut wait).await {
                        Ok(Ok(out)) => output_text(&out),
                        _ => String::new(),
                    };
                    guard
                        .stop_stragglers(std::time::Duration::from_millis(800))
                        .await;
                    let text = if late.is_empty() {
                        LANDER_OVERRAN.to_owned()
                    } else {
                        format!("{late}\n{LANDER_OVERRAN}")
                    };
                    (format!("did not finish in {}s", timeout.as_secs()), None, text)
                }
            }
        }
    };
    Verdict {
        command: command_text,
        outcome,
        code,
        text,
        overran,
    }
}

/// A lander run's output: its stdout, then its stderr when that has text, each trimmed at the end.
fn output_text(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut text = stdout.trim_end().to_owned();
    if !stderr.trim().is_empty() {
        text.push('\n');
        text.push_str(stderr.trim_end());
    }
    text
}

async fn repo_root(cwd: &Path) -> Option<std::path::PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .await
        .ok()?;
    let root = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| root.trim().into())
}

/// Every branch in `root` whose head is `sha`. The lane worktrees and the unit branch live in one
/// repository, so the branch is read back from it rather than asked of the child.
async fn branches_at(root: &Path, sha: &str) -> Vec<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "branch",
            "--list",
            "--format=%(refname:short) %(objectname)",
        ])
        .output()
        .await;
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (branch, head) = line.trim().split_once(' ')?;
            head.starts_with(sha).then(|| branch.to_owned())
        })
        .collect()
}

/// The text of every Review line in a child's report, joined with ` | `, for `LAND_REVIEW`.
/// Empty when the report has no Review line.
fn review_text(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut found: Vec<&str> = Vec::new();
    for (index, &line) in lines.iter().enumerate() {
        let Some(rest) = review_remainder(line) else {
            continue;
        };
        if rest.is_empty() {
            found.extend(
                lines[index + 1..]
                    .iter()
                    .copied()
                    .take_while(|next| !next.trim().is_empty())
                    .map(strip_bullet)
                    .filter(|item| !item.is_empty()),
            );
        } else {
            found.push(rest);
        }
    }
    let mapped: String = found
        .join(" | ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if mapped.chars().count() > REVIEW_CAP_CHARS {
        let mut cut: String = mapped.chars().take(REVIEW_CAP_CHARS - 1).collect();
        cut.push('…');
        cut
    } else {
        mapped
    }
}

/// `text` without one pair of backticks around it, when no backtick sits inside the pair.
fn unwrap_code(text: &str) -> &str {
    text.strip_prefix('`')
        .and_then(|inner| inner.strip_suffix('`'))
        .filter(|inner| !inner.contains('`'))
        .unwrap_or(text)
}

/// The remainder after the first `Review:` header on `line`, or `None` when the line has none.
/// `review` must start a word and is followed by optional `**`, `:`, optional `**`.
fn review_remainder(line: &str) -> Option<&str> {
    let line = unwrap_code(line.trim().trim_start_matches(['-', '*', '>']).trim_start());
    line.to_ascii_lowercase()
        .match_indices("review")
        .find_map(|(at, _)| {
            if line[..at]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
            {
                return None;
            }
            let rest = &line[at + "review".len()..];
            let rest = rest.strip_prefix("**").unwrap_or(rest);
            let rest = rest.strip_prefix(':')?;
            let rest = rest.strip_prefix("**").unwrap_or(rest).trim();
            Some(unwrap_code(rest.trim()))
        })
}

/// One bullet item with its marker (`-`, `*` or `digits.`) and the indent before it removed.
fn strip_bullet(line: &str) -> &str {
    let line = line.trim();
    if let Some(rest) = line
        .strip_prefix(['-', '*'])
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return rest.trim();
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    match line[digits..].strip_prefix('.') {
        Some(rest) if digits > 0 && rest.starts_with(char::is_whitespace) => rest.trim(),
        _ => line,
    }
}
