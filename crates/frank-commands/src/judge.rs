//! `frank judge`: scores a report against its brief's acceptance lines with the decision judge. The
//! scoring lives in `frank_runtime::judge` and `frank_tools_lanes::judge`; this module loads the
//! settings, calls it and prints the verdict lines. `--agreement` checks the settle judge's flags in
//! `data/judge-flags.tsv` against what landed on master.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::DateTime;
use frank_archive::session_archive::{LaneRecord, lanes_tsv::lanes_tsv_records};
use frank_decision::{DecisionJudge, HttpTransport};
use frank_judge::{Answer, Judge, Mask, Question};
use frank_runtime::judge::{passes, score};
use frank_runtime::runtime::setup::Setup;
use frank_session::session::lane_report::report_of;
use frank_session::session::{SessionEntry, SessionManager};
use frank_settings::judge::{JudgeSettings, decision_judge};
use frank_settings::land::LandSettings;
use frank_tools_lanes::judge::{Verdict, cut_from_front, parse_acceptance};
use frank_tools_web::semantic::RecordedJudge;
use frank_types::{Message, UserContent, UserMessageContent};

/// The first flag row `--agreement` counts: the window the Frank unit was asked about.
const AGREEMENT_SINCE: &str = "2026-11-05T06:34:00Z";

/// The printed verdicts, one `PASS  0.91  <line>` or `FAIL  0.12  <line>` per line, then `score: N/M`.
pub fn verdict_lines(verdicts: &[Verdict], threshold: f32) -> Vec<String> {
    let mut out: Vec<String> = verdicts
        .iter()
        .map(|verdict| {
            let word = if verdict.pass(threshold) {
                "PASS"
            } else {
                "FAIL"
            };
            format!("{word}  {:.2}  {}", verdict.p_yes, verdict.line)
        })
        .collect();
    out.push(format!(
        "score: {}/{}",
        passes(verdicts, threshold),
        verdicts.len()
    ));
    out
}

/// Scores the report at `report` against the acceptance lines of the brief at `brief`, prints the
/// verdicts, and returns whether every line passed.
pub fn run(trust_override: Option<bool>, brief: &Path, report: &Path) -> Result<bool> {
    let setup = Setup::load(trust_override)?;
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let credentials = setup.global_only.settings.get::<JudgeSettings>();
    let brief_text = std::fs::read_to_string(brief)
        .with_context(|| format!("reading brief {}", brief.display()))?;
    let report_text = std::fs::read_to_string(report)
        .with_context(|| format!("reading report {}", report.display()))?;
    if parse_acceptance(&brief_text).is_empty() {
        bail!(
            "no acceptance bullets under `# Acceptance` in {}",
            brief.display()
        );
    }
    let verdicts = score(
        &LazyDecision::new(
            judge,
            credentials,
            frank_runtime::judge::session_mask(
                setup.loaded.settings.get::<frank_settings::secrets::SecretsSettings>(),
                &setup.agent_dir,
                &setup.cwd,
            )?,
            &setup.agent_dir,
            setup.loaded.settings.get::<frank_settings::session_search::SessionSearchSettings>().archive_path.as_deref(),
        ),
        &brief_text,
        cut_from_front(&report_text, judge.max_state_chars).0,
        judge.excerpt_chars,
        judge.lexical_coverage,
    )?;
    for line in verdict_lines(&verdicts, judge.threshold) {
        println!("{line}");
    }
    Ok(passes(&verdicts, judge.threshold) == verdicts.len())
}

/// `frank judge --agreement`: the confusion table over the ledger's lanes, and with `rescore` the
/// before and after false-alarm rates over the first N lanes that have a transcript.
pub fn agreement_report(
    trust_override: Option<bool>,
    ledger: Option<PathBuf>,
    transcripts: Option<PathBuf>,
    rescore_count: Option<usize>,
) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let ledger = ledger.unwrap_or_else(|| setup.agent_dir.join("data/judge-flags.tsv"));
    let trunk = &setup.loaded.settings.get::<LandSettings>().target_ref;
    if trunk.is_empty() {
        bail!(
            "land.targetRef is empty: set it to the trunk ref the lanes land on (for example origin/main) for frank judge --agreement"
        );
    }
    let lanes = lanes(&ledger, &setup.cwd, trunk)?;
    let mut out = agreement(&ledger, &lanes, trunk)?;
    if let Some(count) = rescore_count {
        let transcripts = transcripts.unwrap_or_else(|| setup.agent_dir.join("sessions"));
        let judge = setup.loaded.settings.get::<JudgeSettings>();
        let jev = LazyDecision::new(
            judge,
            setup.global_only.settings.get::<JudgeSettings>(),
            frank_runtime::judge::session_mask(
                setup.loaded.settings.get::<frank_settings::secrets::SecretsSettings>(),
                &setup.agent_dir,
                &setup.cwd,
            )?,
            &setup.agent_dir,
            setup.loaded.settings.get::<frank_settings::session_search::SessionSearchSettings>().archive_path.as_deref(),
        );
        out.push_str(&rescore(
            &lanes,
            &lanes_tsv_records(&setup.agent_dir, &setup.loaded.settings),
            &transcripts,
            judge,
            &jev,
            count,
        )?);
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// A row's sha is on the trunk (`squash` false), or a squash commit on the trunk
    /// landed the lane (`squash` true: R8 (b) or (c)).
    Good { squash: bool },
    /// The lane names a sha, and none is on the trunk.
    Bad,
    /// No row names a sha.
    Unknown,
}

/// A commit on the trunk: its full sha, its subject and its body.
struct Commit {
    sha: String,
    subject: String,
    body: String,
}

/// One lane's flag rows in the window: whether any row FAILed, and the non-empty shas they name.
struct Lane {
    id: String,
    outcome: Outcome,
    flagged: bool,
}

/// Reads the lanes of `ledger` from the window on, with each lane's outcome against `trunk` in `repo`.
/// A row that does not have eight tab fields or a parseable time is ignored.
fn lanes(ledger: &Path, repo: &Path, trunk: &str) -> Result<Vec<Lane>> {
    let text = std::fs::read_to_string(ledger)
        .with_context(|| format!("reading ledger {}", ledger.display()))?;
    let since = DateTime::parse_from_rfc3339(AGREEMENT_SINCE)?;
    let mut by_lane: BTreeMap<&str, (bool, Vec<&str>)> = BTreeMap::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let &[time, lane, _label, sha, _bullet, _p_yes, word, _note] = cells.as_slice() else {
            continue;
        };
        let Ok(time) = DateTime::parse_from_rfc3339(time) else {
            continue;
        };
        if time < since {
            continue;
        }
        let (flagged, shas) = by_lane.entry(lane).or_default();
        *flagged |= word == "FAIL";
        if !sha.is_empty() {
            shas.push(sha);
        }
    }
    let commits = master_commits(repo, trunk)?;
    let mut lanes = Vec::new();
    for (id, (flagged, shas)) in by_lane {
        let direct = shas
            .iter()
            .any(|sha| commits.iter().any(|commit| commit.sha.starts_with(sha)));
        let outcome = if direct {
            Outcome::Good { squash: false }
        } else if shas.is_empty() {
            Outcome::Unknown
        } else if squash_names_lane(&commits, id) || listed_by_squash(repo, &shas, &commits)? {
            Outcome::Good { squash: true }
        } else {
            Outcome::Bad
        };
        lanes.push(Lane {
            id: id.to_owned(),
            outcome,
            flagged,
        });
    }
    Ok(lanes)
}

/// Every commit on `trunk`, one `git log` call. The records are split on `%x1e`, because a
/// body spans lines.
fn master_commits(repo: &Path, trunk: &str) -> Result<Vec<Commit>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["log", trunk, "--format=%H%x1f%s%x1f%b%x1e"])
        .output()
        .with_context(|| format!("running git log {trunk}"))?;
    if !output.status.success() {
        bail!(
            "git log {trunk} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\x1e')
        .filter_map(|record| {
            let mut fields = record.splitn(3, '\x1f');
            Some(Commit {
                sha: fields.next()?.trim().to_owned(),
                subject: fields.next()?.to_owned(),
                body: fields.next()?.to_owned(),
            })
        })
        .collect())
}

/// The ref of a `<anything>: squash of <ref>` subject.
fn squash_ref(subject: &str) -> Option<&str> {
    subject
        .split_once(": squash of ")
        .map(|(_, reference)| reference.trim())
}

/// Whether `reference` holds `lane_id` as a whole token: the id is preceded and followed by either
/// the string's edge or a char that is not alphanumeric, `-` or `_`. `frank/lane/lane-example` names
/// `lane-example`, `lane-example` does not, and `lane-10245x` does not.
fn names_lane_token(reference: &str, lane_id: &str) -> bool {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '-' || ch == '_';
    reference.match_indices(lane_id).any(|(at, _)| {
        let before = reference[..at].chars().next_back();
        let after = reference[at + lane_id.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// R8 (b): a squash commit on the trunk names the lane in its ref.
fn squash_names_lane(commits: &[Commit], lane_id: &str) -> bool {
    commits
        .iter()
        .filter_map(|commit| squash_ref(&commit.subject))
        .any(|reference| names_lane_token(reference, lane_id))
}

/// R8 (c): a squash commit's body lists `subject` as a `- <subject>` line.
fn squash_lists_subject(commits: &[Commit], subject: &str) -> bool {
    commits
        .iter()
        .filter(|commit| squash_ref(&commit.subject).is_some())
        .any(|commit| {
            commit.body.lines().any(|line| {
                line.strip_prefix("- ")
                    .is_some_and(|item| item.trim_end() == subject)
            })
        })
}

/// R8 (c) for a lane: one `git log -1` per sha, run only once the lane is not on master and no
/// squash names it. A sha the repo does not know has no subject and is skipped.
fn listed_by_squash(repo: &Path, shas: &[&str], commits: &[Commit]) -> Result<bool> {
    for sha in shas {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["log", "-1", "--format=%s", sha])
            .output()
            .context("running git log -1")?;
        if !output.status.success() {
            continue;
        }
        let subject = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !subject.is_empty() && squash_lists_subject(commits, &subject) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `flagged / good` as a percentage, or `n/a` when no lane is good.
fn pct(flagged: usize, good: usize) -> String {
    if good == 0 {
        "n/a".to_owned()
    } else {
        format!("{:.1}%", flagged as f64 * 100.0 / good as f64)
    }
}

/// The confusion table over the GOOD and BAD lanes, flag yes and no, and the false-alarm rate.
fn agreement(ledger: &Path, lanes: &[Lane], trunk: &str) -> Result<String> {
    // Rows are flag yes and no; columns are GOOD and BAD.
    let mut table = [[0usize; 2]; 2];
    let mut unknown = 0usize;
    for lane in lanes {
        let column = match lane.outcome {
            Outcome::Good { .. } => 0,
            Outcome::Bad => 1,
            Outcome::Unknown => {
                unknown += 1;
                continue;
            }
        };
        table[usize::from(!lane.flagged)][column] += 1;
    }
    let good = table[0][0] + table[1][0];
    let mut out = format!(
        "outcome: GOOD/BAD from git log {trunk}; flags: rows since {AGREEMENT_SINCE} in {}\n",
        ledger.display()
    );
    out.push_str(&format!("{:<16}{:>6}{:>6}\n", "", "GOOD", "BAD"));
    out.push_str(&format!(
        "{:<16}{:>6}{:>6}\n",
        "flagged yes", table[0][0], table[0][1]
    ));
    out.push_str(&format!(
        "{:<16}{:>6}{:>6}\n",
        "flagged no", table[1][0], table[1][1]
    ));
    out.push_str(&format!("unknown (no sha): {unknown} lanes\n"));
    let squashed = lanes
        .iter()
        .filter(|lane| lane.outcome == Outcome::Good { squash: true })
        .count();
    out.push_str(&format!("squash-landed: {squashed} lanes\n"));
    out.push_str(&format!(
        "false alarm: {} of {good} good lanes flagged ({})\n",
        table[0][0],
        pct(table[0][0], good)
    ));
    Ok(out)
}

/// The first `count` GOOD or BAD lanes that have a transcript with a brief and a report, scored
/// again with the current logic, next to their ledger flags. A lane whose transcript the daemon's
/// `lanes.tsv` does not name is counted as `no transcript`; a transcript whose brief has no
/// acceptance bullets is counted as `no acceptance` and skipped.
fn rescore(
    lanes: &[Lane],
    records: &[LaneRecord],
    transcripts: &Path,
    judge: &JudgeSettings,
    jev: &LazyDecision<'_>,
    count: usize,
) -> Result<String> {
    let judged: Vec<&Lane> = lanes
        .iter()
        .filter(|lane| lane.outcome != Outcome::Unknown)
        .collect();
    let paths = transcripts_of(records, transcripts);
    let no_transcript = judged
        .iter()
        .filter(|lane| !paths.contains_key(&lane.id))
        .count();
    let mut out = format!(
        "{:<14}{:<9}{:<7}{}\n",
        "lane", "outcome", "ledger", "rescore"
    );
    let (mut before, mut before_good, mut after) = (0usize, 0usize, 0usize);
    let mut scored = 0usize;
    let mut no_acceptance = 0usize;
    for lane in judged {
        if scored == count {
            break;
        }
        let Some(path) = paths.get(&lane.id) else {
            continue;
        };
        let Some(brief) = brief_of(path) else {
            no_acceptance += 1;
            continue;
        };
        if parse_acceptance(&brief).is_empty() {
            no_acceptance += 1;
            continue;
        }
        let Some(report) = report_of(path) else {
            continue;
        };
        let verdicts = score(
            jev,
            &brief,
            cut_from_front(&report, judge.max_state_chars).0,
            judge.excerpt_chars,
            judge.lexical_coverage,
        )?;
        let flagged_now = passes(&verdicts, judge.threshold) < verdicts.len();
        scored += 1;
        let outcome = if matches!(lane.outcome, Outcome::Good { .. }) {
            "GOOD"
        } else {
            "BAD"
        };
        out.push_str(&format!(
            "{:<14}{:<9}{:<7}{}\n",
            lane.id,
            outcome,
            flag_word(lane.flagged),
            flag_word(flagged_now)
        ));
        if matches!(lane.outcome, Outcome::Good { .. }) {
            before_good += 1;
            before += usize::from(lane.flagged);
            after += usize::from(flagged_now);
        }
    }
    out.push_str(&format!(
        "before: false alarm {before} of {before_good} ({})\n",
        pct(before, before_good)
    ));
    out.push_str(&format!(
        "after: false alarm {after} of {before_good} ({})\n",
        pct(after, before_good)
    ));
    out.push_str(&format!("no transcript: {no_transcript} lanes\n"));
    out.push_str(&format!("no acceptance: {no_acceptance} lanes\n"));
    Ok(out)
}

fn flag_word(flagged: bool) -> &'static str {
    if flagged { "flag" } else { "pass" }
}

/// The transcript of each lane: the transcript of its last record, kept when it is a path that
/// lies under `dir` and exists.
fn transcripts_of(records: &[LaneRecord], dir: &Path) -> HashMap<String, PathBuf> {
    let mut last: HashMap<&str, Option<&str>> = HashMap::new();
    for record in records {
        last.insert(&record.id, record.transcript.as_deref());
    }
    last.into_iter()
        .filter_map(|(id, transcript)| {
            let path = PathBuf::from(transcript?);
            (path.starts_with(dir) && path.is_file()).then(|| (id.to_owned(), path))
        })
        .collect()
}

/// The lane's original brief: the first user message in its full transcript. `None` when the
/// transcript cannot be read or holds no user message.
fn brief_of(path: &Path) -> Option<String> {
    let manager = SessionManager::open_read_only(path).ok()?;
    manager.entries().ok()?.iter().find_map(|entry| {
        let SessionEntry::Message(message) = &**entry else {
            return None;
        };
        let Message::User(user) = &message.message else {
            return None;
        };
        Some(match &user.content {
            UserMessageContent::Text(text) => text.clone(),
            UserMessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    UserContent::Text(text) => Some(text.text.as_str()),
                    UserContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        })
    })
}

/// The decision judge, built on the first `judge` call. A run with no acceptance lines never calls it,
/// so it reads no key. Each call of the built judge is recorded in the archive under `agent_dir`.
pub struct LazyDecision<'a> {
    judge: &'a JudgeSettings,
    credentials: &'a JudgeSettings,
    mask: Option<Mask>,
    agent_dir: &'a Path,
    archive_path: Option<&'a str>,
    built: Mutex<Option<DecisionJudge<HttpTransport>>>,
}

impl<'a> LazyDecision<'a> {
    pub fn new(
        judge: &'a JudgeSettings,
        credentials: &'a JudgeSettings,
        mask: Option<Mask>,
        agent_dir: &'a Path,
        archive_path: Option<&'a str>,
    ) -> Self {
        Self {
            judge,
            credentials,
            mask,
            agent_dir,
            archive_path,
            built: Mutex::new(None),
        }
    }
}

impl Judge for LazyDecision<'_> {
    fn judge(&self, state: &str, questions: &[Question]) -> Result<Vec<Answer>> {
        let mut built = self
            .built
            .lock()
            .map_err(|_| anyhow!("the decision judge lock is poisoned"))?;
        if built.is_none() {
            *built = Some(decision_judge(
                self.judge,
                self.credentials,
                Duration::from_secs(self.judge.timeout_secs),
                self.mask.clone(),
            )?);
        }
        match built.as_ref() {
            Some(jev) => RecordedJudge {
                agent_dir: self.agent_dir,
                archive_path: self.archive_path,
                model: &self.judge.model,
                mask: self.mask.as_ref(),
                judge: jev,
            }
            .judge(state, questions),
            None => bail!("the decision judge was not built"),
        }
    }
}

