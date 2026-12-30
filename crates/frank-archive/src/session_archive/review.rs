use super::*;

mod donor;
mod reconcile;
mod review_ingest;
mod outcome;
pub use outcome::{HeadReviewOutcome, HeadReviewUnresolved, head_review_outcome};
pub(super) use outcome::finding_blocks;

pub use donor::head_review_blocker_donor;

use reconcile::finish_running_review_at_settle;
use super::reported_head_patterns::{
    REPORTED_CLAIM_LINE, REPORTED_DIFF_LINE, REPORTED_FULL_HEAD_LINE, REPORTED_HEAD_LINE,
};
use rusqlite::OptionalExtension;
pub use review_ingest::{ReviewIngestOutcome, ingest_review_lane};
pub(super) use review_ingest::synthesize_lane_run;

/// The `lane_runs` columns a reviewer run copies.
pub(super) struct ReviewLane {
    pub(super) model: Option<String>,
    pub(super) models: Option<String>,
    pub(super) thinking: Option<String>,
    pub(super) model_calls: i64,
    pub(super) tool_calls: i64,
    pub(super) total_tokens: i64,
    pub(super) cost_nano: i64,
    pub(super) wall_ms: Option<i64>,
    pub(super) state: Option<String>,
    pub(super) parent: Option<String>,
    pub(super) label: Option<String>,
    pub(super) started_ms: Option<i64>,
    pub(super) seat: Option<String>,
}

/// The sha a report names as the head it reviewed: its full `Reviewed head: <40-hex>` line, else its `Reviewed` line,
/// else a verifier's `claim <sha> in build <sha>` line. `None` when it names none. Shared with the task tool's review refusal.
pub fn reported_head(report: &str) -> Option<String> {
    if let Some(found) = REPORTED_FULL_HEAD_LINE.as_ref().ok()?.captures(report) {
        return Some(found[1].to_owned());
    }
    if let Some(found) = REPORTED_HEAD_LINE.as_ref().ok()?.captures(report) {
        return Some(found[1].to_owned());
    }
    if let Some(found) = REPORTED_CLAIM_LINE.as_ref().ok()?.captures(report) {
        return Some(found[1].to_owned());
    }
    REPORTED_DIFF_LINE.as_ref().ok()?.captures(report).map(|found| found[1].to_owned())
}

/// The head a review records, the value `review_runs.head_sha` takes: the full sha its report named (`reported_head`),
/// else the full sha its brief names. Only a full 40-hex id records a head; compared in lower case.
pub fn review_head(reported: Option<&str>, brief_head: Option<String>) -> Option<String> {
    let named = reported.map(str::to_owned).or(brief_head)?.to_ascii_lowercase();
    (named.len() == 40 && named.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(named)
}

/// The head the reviewer whose transcript is at `path` records, read the way the archive reads it (`review_head`).
/// `None` when the transcript cannot be read or names no head.
pub fn transcript_head(path: &Path) -> Option<String> {
    let lines = transcript_lines(path)?;
    let reported = frank_session::session::lane_report::report_of(path)
        .as_deref()
        .and_then(reported_head);
    review_head(reported.as_deref(), transcript_brief_head_in(&lines))
}

/// The full report the lane whose transcript is at `path` delivered: `shown_report`, the reader `lane_runs.report`
/// is backfilled from and `frank lane show --report` falls back to. The live lane row holds the report's first line
/// only (`report_clip`); this is the whole text, so a `Try this:` line further down is in it. `None` when the
/// transcript cannot be read or holds no report. Reads the file without writing to it.
pub fn transcript_report(path: &Path) -> Option<String> {
    let resolved = frank_session::session::store_caps::resolve_transcript(path)?;
    let manager = frank_session::session::SessionManager::open_read_only_lenient_in_memory(&resolved).ok()?;
    frank_session::session::lane_report::shown_report(&manager).ok().flatten()
}

/// The parsed JSON lines of the transcript at `path`; `None` when it cannot be read.
fn transcript_lines(path: &Path) -> Option<Vec<serde_json::Value>> {
    let bytes = frank_session::session::store_caps::read_transcript(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    )
}

/// The head named by a transcript's brief, or else by its launch context (`gated_head_in`).
fn transcript_brief_head_in(lines: &[serde_json::Value]) -> Option<String> {
    brief_text(lines)
        .and_then(|brief| head_sha_of(&brief).ok().flatten())
        .or_else(|| gated_head_in(lines))
}

/// The text of a transcript's first user message: the brief its child was spawned with.
fn brief_text(lines: &[serde_json::Value]) -> Option<String> {
    lines
        .iter()
        .find(|line| line["type"] == "message" && line["message"]["role"] == "user")
        .and_then(|line| match &line["message"]["content"] {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Array(parts) => Some(
                parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
}

/// The full sha that `sha` names in the repository at `dir`, when it names exactly one commit. `None`
/// when git does not answer there. The task tool's review refusal (`brief_check::review_head_problems`)
/// resolves a brief's sha in the item's own checkout.
pub fn full_sha_in(dir: &Path, sha: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}")])
        .output()
        .ok()?;
    let full = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| full.trim().to_owned())
}

/// `full_sha_in` in the process's own directory.
pub fn full_sha(sha: &str) -> Option<String> {
    full_sha_in(Path::new("."), sha)
}

/// One blocking archive review of a head: lane, model, verdict word (`FAIL`/`FINDINGS`), findings as
/// `<priority> <file>:<line> | <title>` joined `; `, oldest first; never empty (bare rows block nothing);
/// `head_review_blocker` and `head_review_outcome` return it.
pub struct HeadReviewBlocker {
    pub lane: String,
    pub model: String,
    pub word: String,
    pub findings: String,
}

/// One counted review row competing to be its model's newest in `head_review_blocker`: its
/// `(settle, id, lane)` order, larger wins, and its finding rows (`FAIL`/`FINDINGS` only).
pub(super) struct HeadReviewCandidate {
    pub(super) order: (i64, i64, String),
    pub(super) lane: Option<String>,
    pub(super) model: Option<String>,
    pub(super) word: String,
    pub(super) verdict_line: Option<String>,
    pub(super) findings: Vec<String>,
    pub(super) blocking: bool,
}

/// Whether the archive holds a decided `review_runs` row for `head`, under the same predicate as
/// `head_review_blocker`: the stored `head_sha` and `head` name one commit (`head_identity`). A row decides only when its `verdict_line` carries a verdict
/// word `head_review_blocker_counted` counts as a candidate (`PASS`, `FAIL`, `FINDINGS` or
/// `BLOCKED`, by `lane_report::verdict_word`) and, for `FINDINGS`, it carries at least one
/// `review_findings` row: a bare `FINDINGS` is INVALID (`review-ready.py` `reviews_from`:
/// 530-531), an attempt that decides nothing, so the caller may fall back to an ancestor's rows
/// exactly as a NULL or blank `verdict_line` does. Any other decided row on the head itself
/// still bars that fallback.
/// `Err` when the archive cannot be read, matching `head_review_blocker`.
pub fn head_has_review_row(conn: &Connection, head: &str) -> Result<bool, rusqlite::Error> {
    let mut stmt = conn.prepare(concat!(
        "SELECT r.id, r.verdict_line FROM review_runs r WHERE ",
        super::head_identity::same_commit!("?1", "r.head_sha"),
    ))?;
    let rows = stmt
        .query_map(params![head], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (id, line) in rows {
        let word = line
            .as_deref()
            .and_then(frank_session::session::lane_report::verdict_word)
            .unwrap_or_default();
        if matches!(word.as_str(), "PASS" | "FAIL" | "BLOCKED") {
            return Ok(true);
        }
        if word == "FINDINGS"
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM review_findings WHERE run_id = ?1)",
                params![id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Identity comes from the table, never string shape or verdict word. A full request matches an
/// identical stored head, plus a short stored head when exactly one full identity shares its prefix
/// and it is the request; a short request resolves only with exactly one matching full identity.
/// Zero matches is `unattributed`; >1 (or one other than the request) is `ambiguous` and holds.
/// (`head_review_outcome` in `outcome.rs` is that computation; a stored abbreviation the archive
/// holds no full row for still resolves when git resolves it to the requested head.)
///
/// The blocking review the archive holds for `head`, newest-counted-per-model by settle time,
/// mirroring the grouping of `tools/review-ready.py` `_newest_counted`, over resolved rows only,
/// and whose verdict word (`lane_report::verdict_word` of its stored `verdict_line`) counts. The head and the stored
/// `head_sha` are compared in lowercase, so an uppercase `head` matches a lowercase stored sha.
/// Shared with the task tool's review hold. `Err` when the archive cannot be read, so a caller can
/// refuse rather than land blind.
///
/// Counted rows are grouped by model (a `None` or empty model keys on its lane alone, so unknown-model
/// reviews never supersede one another) and only the newest counted row per model stands: a newer
/// `PASS` supersedes an older `FAIL` from the same model, and a newer blocking row supersedes an older
/// `PASS`. Newest is by settle time, `started_ms + lane_runs.wall_ms` joined on the row's lane when
/// both are present, else `started_ms + minutes * 60000`, then `started_ms`, then `-1`; the
/// `lane_runs.updated_at_ms` joined on the row's lane is the archive ingest clock and must not be
/// used for settle time: same-head same-model rows tie on it, so the winner would be arbitrary.
/// Ties break on `(settle, id, lane)`, larger wins. Counted for grouping are `PASS` at or above
/// this build's `HEAD_REVISION`, `FAIL` (any), and `FINDINGS` with at least one `review_findings`
/// row; a `PASS` below `HEAD_REVISION` counts for nothing (dropped before grouping, as in the
/// strict gate), so a stale `PASS` never supersedes a same-model blocker that counts at any
/// revision; a `FINDINGS` row with none is INVALID: it neither counts nor supersedes an older
/// counted row for its model, and any other verdict word counts for nothing.
/// `FINDINGS` with rows but none priority 0/1 (unknown/unparseable priorities block) re-reads as a `PASS` with follow-ups in every counting mode (Own/Fallback/Donor), counting/superseding as `PASS` and holding nothing, exactly as `tools/review-ready.py` strict reads it; the stale-`PASS` drop applies to that effective `PASS`.
///
/// Returns the earliest blocker among per-model winners that are `FAIL`/`FINDINGS` with finding rows, by `(settle, id, lane)`. Deliberate divergence from strict: a bare `FAIL` tallies `FAIL=1` there and counts/supersedes here too,
/// but blocks nothing itself (`HeadReviewBlocker.findings` is never empty), so a newest bare `FAIL` supersedes an older same-model blocker then holds nothing.
pub fn head_review_blocker(
    conn: &Connection,
    head: &str,
) -> Result<Option<HeadReviewBlocker>, rusqlite::Error> {
    donor::head_review_blocker_counted(conn, head, donor::ReviewCountMode::Own)
}

/// `head_review_blocker` for an ancestor head reached only because the landing tip has no review
/// row of its own: the same newest-counted-per-model grouping, except a newest `BLOCKED` row per
/// model also blocks. The strict gate (`tools/review-ready.py`) tallies `BLOCKED` on the ancestor
/// it falls back to, so a `BLOCKED` ancestor must refuse here too rather than slip past as no
/// blocker. A `BLOCKED` winner with no finding rows synthesizes its findings from its stored
/// `verdict_line` (or the bare `VERDICT: BLOCKED` when blank), so the returned blocker's findings
/// stay never-empty. `FAIL` keeps its veto exactly as in `head_review_blocker`.
pub fn head_review_blocker_fallback(
    conn: &Connection,
    head: &str,
) -> Result<Option<HeadReviewBlocker>, rusqlite::Error> {
    donor::head_review_blocker_counted(conn, head, donor::ReviewCountMode::Fallback)
}


/// The rules that name a review's head, in match order; the first rule that matches a brief gives
/// the head, its last capture group. `target_head` (a declaration at the start of a line) runs first
/// so a brief's named target is not rebound by an incidental later `the head` mention. `gated_decl`
/// and `frozen_head` run next: a `gated head:`/`gated head is` declaration or a `frozen head <sha>`
/// target names the head outright, while a plain `gated head` mention in a delta brief is incidental.
/// `delta_head` follows `frozen_head`: it binds the later head only when a delta cue (`to`, `now on`,
/// `after`, `from`) sits immediately between the two `the head` mentions, so a new-first brief (`Review
/// the head NEW ... the earlier review covered the head OLD`) falls through to `the_head` and binds the new head. `the_head`
/// follows so the exact form the refusal text tells callers to write
/// wins over that incidental mention; `gated_head` comes after so an inline declaration with no `the head`
/// form keeps the head it names.
/// `tools/review-head-backfill.py` reads this block: one rule per line.
#[rustfmt::skip]
const HEAD_RULES: [(&str, &str); 10] = [
    ("target_head", r"(?im)^[ \t]*(?:#[ \t]*)?(?:gated head|the head|frozen head)\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("gated_decl", r"(?i)\bgated head\s*(?::|is\b)[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("frozen_head", r"(?i)\bfrozen head\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("delta_head", r"(?is)\bthe head\b[^0-9a-f\n]{0,25}\b[0-9a-f]{7,40}\b[^\w\n]{0,10}?\b(?:to|now on|after|from)\b[^\w\n]{0,10}?\b(?:the head|gated head|frozen head)\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("the_head", r"(?i)\bthe head\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("gated_head", r"(?i)\bgated head\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("head_anchor", r"(?i)\b(?:head|gated)\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
    ("range", r"([0-9a-f]{7,40}\^?|origin/[\w/-]+|\w[\w/-]*)\.\.([0-9a-fA-F]{40})(?:[^\w^]|$)"),
    ("base_head", r"\b[0-9a-f]{7,40}\^\s+([0-9a-f]{7,40})\b"),
    ("commit_anchor", r"(?i)\bcommit\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b"),
];

/// The revision of the head derivation (`reported_head`, `head_sha_of`, `review_head` and `gated_head_in`). Bump it with any
/// change to that rule: `backfill_review_runs` re-ingests every `review_runs` row written under an older revision, and the
/// strict gate reader (`tools/review-ready.py`) does not count a PASS row written under an older revision as verdict
/// evidence; FAIL/FINDINGS rows still count, so a stale veto is never dropped. Revision 15 also covers the reviewer
/// ingest rule change (verdict_of_signals over all accepted yields, replacing last-yield-only ingest): every PASS row
/// below 15 is blanked and re-ingested a capped batch per backfill pass, so a landing right after the install can read
/// PASS=0 until the backfill catches up. Revision 16 covers the merged sha-binding change to
/// `reported_head`/`range`/`review_head`: PASS rows below 16 are likewise blanked and re-ingested. Revision 17 binds a
/// verdict-line sha to the recorded head: a PASS naming another head is no verdict. Revision 18 covers the delta-head
/// rule: a brief naming two heads binds the later one. Revision 17 meant different things on two branches, so rows
/// stamped 17 under either rule re-ingest. Revision 19 binds the full `Reviewed head: <40-hex>` line first: a prose
/// `Reviewed` line above it (`Reviewed 65b25a0a and d0c4c53e ...`) no longer takes the head, so rows stamped 18 re-ingest.
const HEAD_REVISION: i64 = 19;

static HEAD_PATTERNS: std::sync::LazyLock<Vec<Result<regex::Regex, regex::Error>>> =
    std::sync::LazyLock::new(|| HEAD_RULES.into_iter().map(|(_, pattern)| regex::Regex::new(pattern)).collect());

/// The head a review brief names, or `None`. Errors only when a rule does not compile. Shared with the task tool's review refusal (`brief_check::review_head_problems`).
pub fn head_sha_of(brief: &str) -> anyhow::Result<Option<String>> {
    for pattern in HEAD_PATTERNS.iter() {
        if let Some(caps) = pattern.as_ref().map_err(|error| error.clone())?.captures(brief) {
            return Ok(caps.iter().last().flatten().map(|head| head.as_str().to_owned()));
        }
    }
    Ok(None)
}

/// The one full sha that a launch-context entry (`type` `system_prompt`) names as `gated head <sha>`, or `None` when
/// none names one or two different shas compete. Incidental mentions in tool output must not bind; only launch context names the review target.
fn gated_head_in(lines: &[serde_json::Value]) -> Option<String> {
    let pattern = regex::Regex::new(r"(?i:\bgated head)[\s:]*([0-9a-f]{40})\b").ok()?;
    let mut shas = Vec::new();
    for line in lines.iter().filter(|line| line["type"] == "system_prompt") {
        collect_gated_heads(line, &pattern, &mut shas);
    }
    shas.sort_unstable();
    shas.dedup();
    if shas.len() == 1 { shas.pop() } else { None }
}

/// Searches decoded string values, never `Value::to_string`: the serialized `\n` escape puts a word character
/// before `Gated`, so the `\b` in the pattern fails on the JSON text but matches the decoded prompt.
fn collect_gated_heads(value: &serde_json::Value, pattern: &regex::Regex, shas: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => shas.extend(pattern.captures_iter(text).map(|found| found[1].to_owned())),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_gated_heads(item, pattern, shas);
            }
        }
        serde_json::Value::Object(fields) => {
            for field in fields.values() {
                collect_gated_heads(field, pattern, shas);
            }
        }
        _ => {}
    }
}

/// The `review_runs.state` a reviewer lane writes: `HEAD_UNKNOWN_STATE` when the lane has settled
/// and its brief named no head, otherwise the lane state itself. A lane that settled in one of
/// `REVIEW_UNEXPECTED_EXIT_STATES` keeps that state even with no head.
pub(super) fn review_state<'a>(
    lane_state: Option<&'a str>,
    head_sha: Option<&str>,
) -> Option<&'a str> {
    match (head_sha, lane_state) {
        (None, Some(state))
            if state != LANE_RUNNING_STATE && !REVIEW_UNEXPECTED_EXIT_STATES.contains(&state) =>
        {
            Some(HEAD_UNKNOWN_STATE)
        }
        (None, None) => Some(HEAD_UNKNOWN_STATE),
        _ => lane_state,
    }
}

/// The `review_runs.state` of a settled reviewer lane whose brief named no head, unless the lane
/// settled in one of `REVIEW_UNEXPECTED_EXIT_STATES`. It tells a review whose head is unknown
/// apart from a review of a known head.
pub(super) const HEAD_UNKNOWN_STATE: &str = "head-unknown";

/// The lane states of a reviewer lane that stopped without finishing its review. Its review row keeps
/// that state, head or no head, so a failed reviewer does not read as `head-unknown`.
pub(super) const REVIEW_UNEXPECTED_EXIT_STATES: [&str; 3] = ["failed", "cancelled", "budget"];

/// The lane state of a reviewer lane still running. Until a lane settles, its review row keeps
/// tracking the lane state, because the brief may be missing from a transcript not yet fully read.
const LANE_RUNNING_STATE: &str = "running";

/// The `review_runs` upsert, keyed by `run_key`. `parent_unit` is the spawning lane's unit
/// (`lane_runs.parent`); `FILL_PARENT_UNITS` fills it again once that unit is recorded.
pub(super) const REVIEW_RUN_UPSERT: &str = "
INSERT INTO review_runs (run_key, source, lane, label, parent_unit, repo_range, head_sha, head_revision,
  brief_sha256, role_sha256, seat, model, models, thinking, model_calls, tool_calls, total_tokens,
  cost_nano, minutes, state, started_ms, verdict_line, overall_correctness, findings_count, transcript_size)
VALUES (:run_key, :source, :lane, :label, (SELECT unit FROM lane_runs WHERE lane = :spawner),
  :repo_range, :head_sha, :head_revision, :brief_sha256, :role_sha256, :seat, :model, :models, :thinking, :model_calls, :tool_calls, :total_tokens, :cost_nano,
  :minutes, :state, :started_ms, :verdict_line, :overall_correctness, :findings_count, :transcript_size)
ON CONFLICT(run_key) DO UPDATE SET source = excluded.source, lane = excluded.lane,
  label = excluded.label, parent_unit = excluded.parent_unit, repo_range = excluded.repo_range,
  head_sha = excluded.head_sha, head_revision = excluded.head_revision, brief_sha256 = excluded.brief_sha256, role_sha256 = excluded.role_sha256, seat = excluded.seat,
  model = excluded.model, models = excluded.models, thinking = excluded.thinking,
  model_calls = excluded.model_calls, tool_calls = excluded.tool_calls, total_tokens = excluded.total_tokens, cost_nano = excluded.cost_nano, minutes = CASE WHEN excluded.state = 'running' AND review_runs.state <> 'running' AND excluded.transcript_size <= review_runs.transcript_size THEN review_runs.minutes ELSE excluded.minutes END, state = CASE WHEN excluded.state = 'running' AND review_runs.state <> 'running' AND excluded.transcript_size <= review_runs.transcript_size THEN review_runs.state ELSE excluded.state END, started_ms = excluded.started_ms,
  verdict_line = CASE WHEN excluded.state = 'running' AND review_runs.state <> 'running' AND excluded.transcript_size <= review_runs.transcript_size THEN review_runs.verdict_line ELSE excluded.verdict_line END, overall_correctness = CASE WHEN excluded.state = 'running' AND review_runs.state <> 'running' AND excluded.transcript_size <= review_runs.transcript_size THEN review_runs.overall_correctness ELSE excluded.overall_correctness END, findings_count = CASE WHEN excluded.state = 'running' AND review_runs.state <> 'running' AND excluded.transcript_size <= review_runs.transcript_size THEN review_runs.findings_count ELSE excluded.findings_count END, transcript_size = CASE WHEN excluded.state = 'running' AND review_runs.state <> 'running' AND excluded.transcript_size <= review_runs.transcript_size THEN review_runs.transcript_size ELSE excluded.transcript_size END";

/// The `review_findings` upsert. The label columns are left out on purpose: a label a person set
/// survives a re-ingest of the run.
pub(super) const REVIEW_FINDING_UPSERT: &str = "
INSERT INTO review_findings (run_id, ordinal, file_path, line_start, line_end, priority, confidence,
  title, body)
VALUES (:run_id, :ordinal, :file_path, :line_start, :line_end, :priority, :confidence, :title,
  :body)
ON CONFLICT(run_id, ordinal) DO UPDATE SET file_path = excluded.file_path,
  line_start = excluded.line_start, line_end = excluded.line_end, priority = excluded.priority,
  confidence = excluded.confidence, title = excluded.title, body = excluded.body";

/// The most reviewer lanes one `backfill_review_runs` pass re-ingests. A `HEAD_REVISION` bump makes every
/// older `review_runs` row pending at once, and each costs a full transcript read and parse, so the cap
/// spreads that work over passes, newest lanes first. A lane whose ingest did not write a row stays
/// pending and does not count toward the cap, so the pass reaches older lanes behind it.
/// `backfill_lane_reports` bounds its pass the same way: only a written report counts, so unreadable
/// transcripts cannot starve readable ones, and the most recently settled lanes go first.
const BACKFILL_PASS_LIMIT: usize = 500;

/// How long a still-`running` `review_runs` row with no `lane_runs` row (an orphan the
/// `lane_runs`-driven backfill can never reach) must sit before `backfill_review_runs` finishes it
/// as terminal (an earlier issue). Rows keyed by `started_ms`, their only timestamp: a genuinely running
/// reviewer has a `lane_runs` row, so orphans past this age are settled evidence the lane-driven
/// pass missed, not live reviews.
const ORPHAN_RUNNING_REVIEW_AGE_MS: i64 = 3_600_000;

/// Ingests every reviewer lane whose `review_runs` row is missing, whose state moved since it was
/// written, or whose `head_revision` is old. A row with no verdict is otherwise re-read only when
/// unstamped or its transcript size changed, since the lane record's state can lag the reviewer's
/// settle (an earlier issue); a change to the verdict rule is delivered by bumping `HEAD_REVISION`.
/// The pass cap bounds the parses. Returns the rows `ingest_review_run` wrote, and each lane
/// whose ingest failed with its error: one lane's failure does not end the pass for the lanes
/// after it.
pub fn backfill_review_runs(
    conn: &Connection,
    reviewer_seat: &str,
) -> anyhow::Result<(usize, Vec<(String, anyhow::Error)>)> {
    // `other_pending` is every pre-#312 clause; the growth gate below applies only to rows
    // selected solely by `verdict_missing`, so a state move or a head revision bump still
    // re-ingests even when the transcript size is unchanged.
    // The COALESCEs: with no review row every `r.*` compare is NULL, and rusqlite cannot decode
    // NULL into a bool, so both flags read 0/1 always.
    let unexpected_exits = format!("'{}'", REVIEW_UNEXPECTED_EXIT_STATES.join("','"));
    let sql = format!(
        "SELECT l.lane, l.transcript, r.transcript_size, l.state, \
         COALESCE((r.run_key IS NOT NULL AND r.verdict_line IS NULL), 0) AS verdict_missing, \
         COALESCE((r.run_key IS NULL OR (r.state IS NOT (CASE WHEN r.head_sha IS NULL \
         AND l.state IS NOT '{}' AND (l.state IS NULL OR l.state NOT IN ({unexpected_exits})) \
         THEN '{}' ELSE l.state END) AND NOT (r.state = '{}' AND r.head_sha IS NOT NULL)) \
         OR r.head_revision < {}), 0) AS other_pending \
         FROM lane_runs l LEFT JOIN review_runs r ON r.run_key = l.lane \
         WHERE l.seat = ?1 AND (other_pending OR verdict_missing) \
         ORDER BY l.started_ms DESC, l.rowid",
        LANE_RUNNING_STATE, HEAD_UNKNOWN_STATE, HEAD_UNKNOWN_STATE, HEAD_REVISION,
    );
    // A row below HEAD_REVISION carries a verdict computed under an older rule. While its re-ingest is
    // still pending (the pass cap, or an unreadable transcript returning Ok(false)) a stored PASS must
    // not count, so this pass clears PASS rows to NULL first; blocking verdicts (FAIL/FINDINGS/BLOCKED) are
    // preserved until recomputed, because blanking a blocking row past the cap would hide it from the
    // gate while a newer PASS authorizes the head. The re-ingest that follows writes the new line.
    // "Reads as PASS" is the frozen gate's own grammar (`verdict_of_recorded`, mirroring
    // tools/review-ready.py verdict_of): Python's `re.I` also matches a Unicode `VERDİCT:`, which
    // the daemon's ASCII `verdict_word` misses, and an older rule stored spellings like
    // `VERDICT: **PASS**` verbatim, which a literal prefix would miss too.
    {
        let mut stale = conn.prepare(
            &format!(
                "SELECT rowid, verdict_line FROM review_runs \
                 WHERE head_revision < {HEAD_REVISION} AND verdict_line IS NOT NULL"
            ),
        )?;
        let rows: Vec<(i64, String)> = stale
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stale);
        for (rowid, _) in rows
            .iter()
            .filter(|(_, line)| frank_session::session::lane_report::verdict_of_recorded(line).as_deref() == Some("PASS"))
        {
            conn.execute(
                "UPDATE review_runs SET verdict_line = NULL WHERE rowid = ?1",
                params![rowid],
            )?;
        }
    }
    // Rows stored `head-unknown` for a lane that stopped unfinished take the lane's state here: most
    // have no transcript left on disk, so no re-ingest can rewrite them.
    conn.execute(
        &format!(
            "UPDATE review_runs SET state = \
             (SELECT l.state FROM lane_runs l WHERE l.lane = review_runs.run_key) \
             WHERE state = ?2 AND head_sha IS NULL AND EXISTS \
             (SELECT 1 FROM lane_runs l WHERE l.lane = review_runs.run_key AND l.seat = ?1 \
             AND l.state IN ({unexpected_exits}))"
        ),
        params![reviewer_seat, HEAD_UNKNOWN_STATE],
    )?;
    let pending = conn
        .prepare(&sql)?
        .query_map(params![reviewer_seat], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut ingested = 0;
    let mut failures = Vec::new();
    for (lane, transcript, ingested_size, lane_state, verdict_missing, other_pending) in pending {
        if ingested == BACKFILL_PASS_LIMIT {
            break;
        }
        // A row selected only because it has no verdict is re-ingested only when unstamped or
        // its transcript grew since the row was written; an unchanged running lane stays cheap
        // (an earlier issue's constraint).
        if verdict_missing && !other_pending {
            if let Some(stamped) = ingested_size {
                let grown = fs::metadata(&transcript)
                    .ok()
                    .and_then(|meta| i64::try_from(meta.len()).ok())
                    .is_some_and(|size| size != stamped);
                if !grown {
                    continue;
                }
            }
        }
        match ingest_review_run(conn, &lane, Path::new(&transcript), lane_state.as_deref()) {
            Ok(true) => ingested += 1,
            Ok(false) => {}
            Err(error) => failures.push((lane, error)),
        }
    }
    // Orphan pass (an earlier issue): `review_runs` rows still `running` with no `lane_runs` row are
    // unreachable above, which drives FROM `lane_runs`, and would pend a settled lane forever.
    // A genuinely running reviewer has a `lane_runs` row (any state), so it is excluded here by
    // definition; an orphan older than `ORPHAN_RUNNING_REVIEW_AGE_MS` (keyed by `started_ms`, the
    // row's only timestamp) is finished terminal, verdict/findings untouched.
    let cutoff = i64::try_from(frank_types::now_ms())
        .unwrap_or(i64::MAX)
        .saturating_sub(ORPHAN_RUNNING_REVIEW_AGE_MS);
    conn.execute(
        "UPDATE review_runs SET state = CASE WHEN head_sha IS NULL THEN ?2 ELSE 'failed' END \
         WHERE state = ?1 AND started_ms IS NOT NULL AND started_ms < ?3 \
         AND NOT EXISTS (SELECT 1 FROM lane_runs WHERE lane_runs.lane = review_runs.lane)",
        params![LANE_RUNNING_STATE, HEAD_UNKNOWN_STATE, cutoff],
    )?;
    prune_orphan_review_aliases(conn)?;
    Ok((ingested, failures))
}

/// Deletes alias `review_runs` rows: one reviewer run left under a lane id that `lane_runs` no longer
/// holds, beside the twin row of the lane id it does hold, so its cost and findings count twice. The
/// twin is another row with a `lane_runs` row and the same parent unit, label, brief, start, cost and
/// head; two orphans matching only each other both
/// stay. A row whose verdict line differs from the twin's stays, so no verdict the landing hold reads
/// is lost, and so does a row with a finding a person labelled. Returns the rows deleted. The unary + keeps SQLite off the `review_runs_unit` index, which made this query take seconds.
fn prune_orphan_review_aliases(conn: &Connection) -> anyhow::Result<usize> {
    const ORPHAN_ALIAS: &str = "SELECT r.id FROM review_runs r \
         WHERE NOT EXISTS (SELECT 1 FROM lane_runs l WHERE l.lane = r.run_key) \
         AND EXISTS (SELECT 1 FROM review_runs o WHERE o.id <> r.id \
           AND EXISTS (SELECT 1 FROM lane_runs l WHERE l.lane = o.run_key) \
           AND +o.parent_unit IS r.parent_unit AND o.label IS r.label \
           AND o.brief_sha256 IS r.brief_sha256 AND o.started_ms IS r.started_ms \
           AND o.cost_nano IS r.cost_nano AND o.head_sha IS r.head_sha \
           AND (r.verdict_line IS NULL OR r.verdict_line IS o.verdict_line)) \
         AND NOT EXISTS (SELECT 1 FROM review_findings f WHERE f.run_id = r.id AND f.label <> 'unlabelled')";
    conn.execute(&format!("DELETE FROM review_findings WHERE run_id IN ({ORPHAN_ALIAS})"), [])?;
    Ok(conn.execute(&format!("DELETE FROM review_runs WHERE id IN ({ORPHAN_ALIAS})"), [])?)
}

/// The lanes whose lane record grants a write, the grant `lane_run` reads. `lanes.keepResultDays`
/// drops a settled lane's record, so the row alone names the grant no more; `seat_write` cannot
/// stand in for it, since it is set for any seat whose tools name write, a reviewer's scoped
/// `write(research/**)` included. A row that already holds a `head` or a `claimed_head` keeps the grant:
/// both are set only for a write-granted lane (see `granted`).
pub(super) fn write_granted_ids(lanes: &[super::LaneRecord]) -> HashSet<String> {
    lanes.iter().filter(|record| record.write).map(|record| record.id.clone()).collect()
}

/// Whether `lane` held a write grant: its record grants one, or its row already carries a `head` or a
/// `claimed_head`, which only a write-granted lane gets. `head` outlives the record: `lanes.keepResultDays`
/// drops the record, and the row keeps the head it stored.
fn granted(write_granted: &HashSet<String>, lane: &str, claimed_head: Option<&str>, head: Option<&str>) -> bool {
    write_granted.contains(lane) || claimed_head.is_some() || head.is_some_and(|h| !h.is_empty())
}

/// Writes the `report` column of every settled lane whose report is NULL: the text `frank lane show
/// --report` prints (`shown_report` of the lane's transcript). A lane with no report text stores the
/// empty string, which marks the lane examined so the next pass does not reselect it. A lane that
/// held a write grant (`granted`) also gets `ready_sha` derived from that report when it is still
/// NULL, and `ready_at_ms` for the sha the row ends up with, read from this transcript.
/// A report longer than `report_page_bytes` keeps its first `report_page_bytes` bytes, cut at a char
/// boundary, then `\n[report cut at <cut> of <total_bytes> bytes; full text in transcript <transcript>]`;
/// 0 keeps the whole report. A transcript that
/// cannot be read keeps NULL and is tried again on the next pass. One pass writes at most
/// `BACKFILL_PASS_LIMIT` rows, most recently settled first (`started_ms + wall_ms`). `only_lane`
/// `None` is the whole pass; `Some(lane)` is one settled lane written at daemon settle, which
/// leaves other lanes alone. Returns the rows written.
pub fn backfill_lane_reports(conn: &Connection, report_page_bytes: usize, write_granted: &HashSet<String>, only_lane: Option<&str>) -> anyhow::Result<usize> {
    let pending = conn
        .prepare(
            "SELECT lane, transcript, claimed_head, ready_sha, head FROM lane_runs \
             WHERE COALESCE(state, '') <> 'running' AND report IS NULL AND transcript IS NOT NULL \
             AND (?1 IS NULL OR lane = ?1) \
             ORDER BY COALESCE(started_ms, 0) + COALESCE(wall_ms, 0) DESC",
        )?
        .query_map(params![only_lane], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut written = 0;
    for (lane, transcript, claimed_head, stored_sha, head) in pending {
        if written == BACKFILL_PASS_LIMIT {
            break;
        }
        // A moved transcript has no local file: the row keeps its values until the file is fetched back.
        if frank_session::session::transcript_offload::refuse_moved(Path::new(&transcript)).is_err() {
            continue;
        }
        let Ok(session) = frank_session::session::SessionManager::open_read_only(Path::new(&transcript))
        else {
            continue;
        };
        let Ok(report) = frank_session::session::lane_report::shown_report(&session) else {
            continue;
        };
        let report = report.map_or_else(String::new, |text| {
            bound_report(&text, report_page_bytes, &transcript)
        });
        let ready_sha = if granted(write_granted, &lane, claimed_head.as_deref(), head.as_deref()) {
            super::lane_run::ready_sha_of_report(&report, true)
        } else {
            None
        };
        let ready_at = stored_sha
            .clone()
            .or_else(|| ready_sha.clone())
            .and_then(|sha| ready_at_of(&session, &sha));
        conn.execute(
            "UPDATE lane_runs SET report = ?1, ready_sha = COALESCE(ready_sha, ?3), \
             ready_at_ms = COALESCE(ready_at_ms, ?4) WHERE lane = ?2",
            params![report, lane, ready_sha, ready_at],
        )?;
        written += 1;
    }
    Ok(written)
}

/// Fills `ready_sha` on rows a pass before this change left NULL, from the report text the archive
/// backfilled from `shown_report`: only lanes that held a write grant (`granted`), and never an
/// existing value. A row that gains a sha also gets `ready_at_ms` from its transcript; an unreadable
/// transcript leaves it NULL. `seat_write = 1` narrows the scan: a write-granted lane always has it, since
/// `lane_run` derives it, `head` and `claimed_head` from the same grant. Returns the rows written.
/// Then derives the review counts ([`super::lane_facts::count_reviews`]), which are keyed by `ready_sha`.
pub fn backfill_ready_shas(conn: &Connection, write_granted: &HashSet<String>) -> anyhow::Result<usize> {
    // A row with no `claimed_head` is scanned only when its report names READY in its first 200 bytes, so a
    // pass reads the reports that can carry a landing sha rather than every write-seat report.
    let pending = conn
        .prepare(
            "SELECT lane, claimed_head, head FROM lane_runs \
             WHERE ready_sha IS NULL AND seat_write = 1 AND report IS NOT NULL AND report <> '' \
             AND (COALESCE(claimed_head, '') != '' OR instr(substr(report, 1, 200), 'READY') != 0)",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let granted_lanes: Vec<String> = pending
        .into_iter()
        .filter(|(lane, claimed_head, head)| {
            granted(write_granted, lane, claimed_head.as_deref(), head.as_deref())
        })
        .map(|(lane, _, _)| lane)
        .collect();
    let mut written = 0;
    for lane in granted_lanes {
        let Some((report, transcript)) = conn
            .query_row(
                "SELECT report, transcript FROM lane_runs \
                 WHERE lane = ?1 AND ready_sha IS NULL AND seat_write = 1 AND report IS NOT NULL AND report <> ''",
                params![lane],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            continue;
        };
        let Some(sha) = super::lane_run::ready_sha_of_report(&report, true) else {
            continue;
        };
        let gained = conn.execute(
            "UPDATE lane_runs SET ready_sha = ?1 WHERE lane = ?2 AND ready_sha IS NULL",
            params![sha, lane],
        )?;
        if gained == 0 {
            continue;
        }
        written += gained;
        let Ok(session) = frank_session::session::SessionManager::open_read_only_lenient(Path::new(&transcript))
        else {
            continue;
        };
        if let Some(at) = ready_at_of(&session, &sha) {
            conn.execute(
                "UPDATE lane_runs SET ready_at_ms = COALESCE(ready_at_ms, ?1) WHERE lane = ?2",
                params![at, lane],
            )?;
        }
    }
    super::lane_facts::count_reviews(conn)?;
    Ok(written)
}

/// The READY time of `sha` in `session`'s own entries; `None` when its entries cannot be read.
fn ready_at_of(session: &frank_session::session::SessionManager, sha: &str) -> Option<i64> {
    let cows = session.entries().ok()?;
    let entries: Vec<&SessionEntry> = cows.iter().map(|entry| &**entry).collect();
    let own = super::lane_run::own_entries(&entries, session.header().inherited_event_count);
    super::lane_run::ready_at_ms(own, sha)
}

/// `text` whole when it fits in `limit` bytes (0 means no limit), else its first `limit` bytes cut at
/// a char boundary followed by a marker naming the cut, the total byte length, and the transcript
/// holding the full text.
fn bound_report(text: &str, limit: usize, transcript: &str) -> String {
    if limit == 0 || text.len() <= limit {
        return text.to_owned();
    }
    let mut cut = limit;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n[report cut at {} of {} bytes; full text in transcript {}]",
        &text[..cut],
        cut,
        text.len(),
        transcript
    )
}

/// Stores the run of each record that shares its transcript with a revive: a lane that revived
/// another reads from its admission, a lane that was revived reads to its settle. Other lanes get no
/// row and are read whole. A bound stored earlier stays when `records` no longer names it.
pub(super) fn store_run_windows(conn: &Connection, records: &[super::LaneRecord]) -> rusqlite::Result<()> {
    let revived: HashSet<&str> = records
        .iter()
        .filter_map(|record| record.revived_from.as_deref().filter(|from| *from != record.id))
        .collect();
    let seconds = |at: Option<u64>| at.and_then(|at| i64::try_from(at).ok());
    for record in records {
        let start = seconds(record.started_at.filter(|_| record.revived_from.is_some()));
        let end = seconds(record.settled_at.filter(|_| revived.contains(record.id.as_str())));
        if start.is_some() || end.is_some() {
            conn.execute(
                "INSERT INTO lane_run_windows (lane, start_s, end_s) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(lane) DO UPDATE SET start_s = COALESCE(excluded.start_s, start_s), \
                 end_s = COALESCE(excluded.end_s, end_s)",
                params![record.id, start, end],
            )?;
        }
    }
    Ok(())
}

/// Fills a blank `review_runs.verdict_line` from the lane's stored accepted report (`lane_runs.report`)
/// when the reviewer transcript cannot be read. Never overwrites a recorded verdict, and a verdict line
/// naming a sha that disagrees with the report/row head stays NULL.
fn fill_review_from_stored_report(
    conn: &Connection,
    lane: &str,
    lane_state: Option<&str>,
) -> anyhow::Result<bool> {
    use frank_session::session::lane_report;

    let report: Option<Option<String>> = conn
        .query_row(
            "SELECT report FROM lane_runs WHERE lane = ?1",
            params![lane],
            |row| row.get(0),
        )
        .optional()?;
    let Some(report) = report.flatten().filter(|text| !text.trim().is_empty()) else {
        return Ok(false);
    };
    let stored: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT verdict_line, head_sha FROM review_runs WHERE run_key = ?1",
            params![lane],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((stored_verdict, stored_head)) = stored else {
        return Ok(false);
    };
    if stored_verdict.as_deref().is_some_and(|line| !line.trim().is_empty()) {
        return Ok(false);
    }

    const MARKER: &str = "verdict:";
    let mut markers: Vec<(String, Option<String>)> = Vec::new();
    for line in lane_report::verdict_prose_lines(&report) {
        let stripped = line.trim().trim_matches(|c: char| c == '*' || c == '_');
        if !stripped
            .as_bytes()
            .get(..MARKER.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(MARKER.as_bytes()))
        {
            continue;
        }
        let rest = stripped[MARKER.len()..]
            .trim_start_matches(|c: char| c == ':' || c == '*' || c == '_' || c.is_whitespace());
        let probe = format!("verdict: {rest}");
        let Some(word) = lane_report::verdict_word(&probe) else {
            continue;
        };
        let sha = lane_report::verdict_line_sha(&probe);
        markers.push((word, sha));
    }
    let Some((final_word, _)) = markers.last() else {
        return Ok(false);
    };
    // The sha names the head of the last marker line that carries a verdict word, as
    // `reviewer_verdict_sha_of_transcript` reads it.
    let named_sha = markers
        .iter()
        .rev()
        .find(|(word, _)| !word.is_empty())
        .and_then(|(_, sha)| sha.clone());
    let fail_marker = markers
        .iter()
        .any(|(word, _)| word == "FAIL" || word == "INCORRECT");
    let findings_marker = markers.iter().any(|(word, _)| word == "FINDINGS");
    let blocked_marker = markers.iter().any(|(word, _)| word == "BLOCKED");
    let final_pass = matches!(final_word.as_str(), "PASS" | "CORRECT");
    let reduced = if final_pass && !fail_marker && !findings_marker && !blocked_marker {
        Some("PASS")
    } else if final_word == "BLOCKED" && !fail_marker {
        Some("BLOCKED")
    } else if fail_marker {
        Some("FAIL")
    } else if findings_marker {
        Some("FINDINGS")
    } else if blocked_marker {
        Some("BLOCKED")
    } else {
        None
    };
    let Some(word) = reduced else {
        return Ok(false);
    };

    let reported = reported_head(&report);
    let head_sha = review_head(reported.as_deref(), None).or(stored_head);
    let cross_head = match (named_sha.as_deref(), head_sha.as_deref()) {
        (Some(named), Some(head)) => !(head.starts_with(named) || named.starts_with(head)),
        _ => false,
    };
    let verdict_line = (!cross_head).then(|| format!("VERDICT: {word}"));
    let state = review_state(lane_state, head_sha.as_deref());
    let changed = conn.execute(
        "UPDATE review_runs SET verdict_line = ?1, head_sha = ?2, head_revision = ?3, \
         state = COALESCE(?4, state) WHERE run_key = ?5 \
         AND (verdict_line IS NULL OR trim(verdict_line) = '')",
        params![
            verdict_line.as_deref(),
            head_sha.as_deref(),
            HEAD_REVISION,
            state,
            lane
        ],
    )?;
    Ok(changed > 0)
}

/// Writes `lane`'s `review_runs` row from its `lane_runs` row and transcript. `false` when no `lane_runs` row
/// names `lane` or the transcript cannot be read. The state is `settled_state` when the lane's settle writes it.
pub fn ingest_review_run(conn: &Connection, lane: &str, transcript: &Path, settled_state: Option<&str>) -> anyhow::Result<bool> {
    ingest_review_run_deadline(conn, lane, transcript, settled_state, None)
}

/// [`ingest_review_run`] under a caller's deadline: the transcript is read and parsed before its write
/// transaction begins, so the connection's busy timeout is re-capped from the time still left at that
/// transaction, and the lock wait there cannot run past the deadline by the parse time. `None` keeps the
/// connection's busy timeout as it stands.
pub fn ingest_review_run_deadline(
    conn: &Connection,
    lane: &str,
    transcript: &Path,
    settled_state: Option<&str>,
    deadline: Option<Instant>,
) -> anyhow::Result<bool> {
    let Some(facts) = conn
        .query_row(
            "SELECT model, models, thinking, model_calls, tool_calls, total_tokens, cost_nano, \
             wall_ms, state, parent, label, started_ms, seat FROM lane_runs WHERE lane = ?1",
            params![lane],
            |row| {
                Ok(ReviewLane {
                    model: row.get(0)?,
                    models: row.get(1)?,
                    thinking: row.get(2)?,
                    model_calls: row.get(3)?,
                    tool_calls: row.get(4)?,
                    total_tokens: row.get(5)?,
                    cost_nano: row.get(6)?,
                    wall_ms: row.get(7)?,
                    state: row.get(8)?,
                    parent: row.get(9)?,
                    label: row.get(10)?,
                    started_ms: row.get(11)?,
                    seat: row.get(12)?,
                })
            },
        )
        .optional()?
    else {
        if let Some(state) = settled_state {
            finish_running_review_at_settle(conn, lane, state)?;
        }
        return Ok(false);
    };
    // Resolve the recorded filename first (`lane_runs` still names the plain `.jsonl` after the sweep
    // compresses it): `read_transcript` decodes only a path already ending `.zst`, so an unresolved
    // plain name would return Ok(false) and a just-cleared PASS could never be restored by replay.
    // Through read_transcript like report_of, so a compressed transcript re-ingests under a revision
    // bump instead of leaving the stored row stale forever.
    let resolved = frank_session::session::store_caps::resolve_transcript(transcript)
        .unwrap_or_else(|| transcript.to_path_buf());
    let transcript = resolved.as_path();
    let text = match read_transcript(transcript) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => {
            if let Some(state) = settled_state {
                finish_running_review_at_settle(conn, lane, state)?;
            }
            if fill_review_from_stored_report(conn, lane, settled_state.or(facts.state.as_deref()))? {
                return Ok(true);
            }
            return Ok(false);
        }
    };
    // A torn transcript is unreadable evidence: `reviewer_verdict_of_transcript` reads no verdict from
    // it, so the upsert below would overwrite a stored FAIL/BLOCKED hold with NULL. Keep that row
    // verbatim, same as the stored-FAIL-never-to-PASS guard: torn evidence cannot stand behind
    // clearing a recorded blocking verdict. A stored PASS is not preserved here; the below-revision
    // clear in `backfill_review_runs` already nulled it, and this early return leaves it NULL.
    if frank_session::session::lane_report::has_torn_record(&text) {
        let stored: Option<Option<String>> = conn
            .query_row(
                "SELECT verdict_line FROM review_runs WHERE run_key = ?1",
                params![lane],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        if let Some(Some(stored_line)) = stored
            && matches!(
                frank_session::session::lane_report::verdict_of_recorded(&stored_line).as_deref(),
                Some("FAIL" | "FINDINGS" | "BLOCKED")
            )
        {
            if let Some(state) = settled_state.or(facts.state.as_deref()) {
                finish_running_review_at_settle(conn, lane, state)?;
            }
            return Ok(false);
        }
        // Torn but unguarded (no stored blocking verdict): no pre-upsert finish here. The upsert
        // below writes state and verdict together in one Immediate transaction (`:state` is
        // `review_state(settled_state.or(facts.state), head_sha)`, non-`running` at settle), so the
        // row is never finished by a separate write that a later guard could strand blank: the tx
        // either commits the whole row from the surviving transcript or writes nothing. A genuinely
        // `running` settle still writes `running`, and the stale-size guards below plus the upsert
        // CASEs keep a non-running stored row standing against it.
    }
    let transcript_size = i64::try_from(text.len()).ok();
    { let incoming_state = review_state(settled_state.or(facts.state.as_deref()), None); if incoming_state == Some(LANE_RUNNING_STATE) {
        let stored: Option<(Option<String>, Option<i64>)> = conn.query_row("SELECT state, transcript_size FROM review_runs WHERE run_key = ?1", params![lane], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        if let Some((Some(stored_state), stored_size)) = stored && stored_state != LANE_RUNNING_STATE && transcript_size.is_some_and(|size| Some(size) <= stored_size) { return Ok(false); }
    } }
    let lines: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let role_sha256 = lines
        .first()
        .and_then(|header| header["childComposition"]["roleSha256"].as_str())
        .map(str::to_owned);
    let brief = brief_text(&lines);
    let brief_sha256 = brief.as_ref().map(|text| {
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    });
    let repo_range = match &brief {
        Some(text) => regex::Regex::new(r"\b([0-9a-f]{7,40})\.\.([0-9a-f]{7,40})\b")?
            .captures(text)
            .map(|found| format!("{}..{}", &found[1], &found[2])),
        None => None,
    };
    // A transcript shared with a revive holds other reviews' yields: the verdict, its sha and its
    // findings come from the latest review this lane saw, up to where it settled.
    let end = conn
        .query_row(
            "SELECT end_s FROM lane_run_windows WHERE lane = ?1",
            params![lane],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .and_then(|at| u64::try_from(at).ok());
    let run_text = frank_session::session::lane_report::round_transcript(&text, end);
    // Every accepted yield's data, oldest first: the findings rows and the verdict both come from the
    // same set the one total rule (`verdict_of_signals`) reads, so a second yield cannot erase the
    // first's blocking finding, and a torn record reads as no verdict at all.
    let datas = frank_session::session::lane_report::accepted_yield_datas(&run_text);
    let data = datas.last();
    let overall_correctness = data.and_then(|data| data["overall_correctness"].as_str());
    let mut verdict_line = frank_session::session::lane_report::reviewer_verdict_of_transcript(&run_text);
    let brief_head = brief.as_deref().map(head_sha_of).transpose()?.flatten();
    // `report_of` reads the file's newest report, which is a later revive's when the run has an end.
    let reported = match end {
        Some(_) => data
            .and_then(|data| data["report"].as_str().or_else(|| data["explanation"].as_str()))
            .and_then(reported_head),
        None => frank_session::session::lane_report::report_of(transcript)
            .as_deref()
            .and_then(reported_head),
    };
    let head_sha = review_head(
        reported.as_deref(),
        brief_head.clone().or_else(|| gated_head_in(&lines)),
    );
    // A verdict naming another head is no verdict on this one.
    if let (Some(named), Some(head)) = (frank_session::session::lane_report::reviewer_verdict_sha_of_transcript(&run_text), head_sha.as_deref())
        && !(head.starts_with(&named) || named.starts_with(head)) {
        verdict_line = None;
    }
    if reported.is_some() && head_sha != brief_head {
        eprintln!(
            "frank: review {lane} reports head {head_sha:?}, its brief names {brief_head:?}; recording the reported head"
        );
    }
    // The findings of every accepted yield, oldest first: a blocking finding an earlier yield raised keeps
    // its row when a later clean yield is the last one, so the stored FAIL always has its finding.
    let findings: Vec<&serde_json::Value> = datas
        .iter()
        .filter_map(|data| data["findings"].as_array())
        .flatten()
        .collect();
    // A marker-only FAIL/FINDINGS with no finding rows is reclassified INVALID (not counted) by
    // tools/review-ready.py, while land.rs pass_of refuses the same head: synthesize one P1 row from
    // the FAIL signal so the stored FAIL counts, naming the disagreeing marker lines in its body.
    let synthetic_finding: Option<(String, String)> =
        if findings.is_empty()
            && matches!(
                verdict_line
                    .as_deref()
                    .and_then(frank_session::session::lane_report::verdict_of_recorded)
                    .as_deref(),
                Some("FAIL" | "FINDINGS")
            ) {
            let mut markers: Vec<String> = Vec::new();
            for data in &datas {
                for key in ["explanation", "report", "details"] {
                    if let Some(text) = data[key].as_str() {
                        for line in text.lines() {
                            if frank_session::session::lane_report::verdict_line(line).is_some() {
                                markers.push(line.trim().to_owned());
                            }
                        }
                    }
                }
            }
            if markers.is_empty() {
                // No marker in a yield text: fall back to the decoded strings of the transcript
                // (assistant text), never the raw JSON lines, which would quote a whole record. Transcript
                // order in `lines` is chronological, but the stack walk pops it backwards, so a marker list
                // built by popping would name the newest line first and read the sequence in reverse
                // (lane-example): collect in file order by consuming the stack from the front.
                let round: Vec<serde_json::Value> =
                    run_text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
                let mut stack: Vec<&serde_json::Value> = round.iter().collect();
                stack.reverse();
                while let Some(value) = stack.pop() {
                    match value {
                        serde_json::Value::String(text) => {
                            for line in text.lines() {
                                if frank_session::session::lane_report::verdict_line(line).is_some() {
                                    markers.push(line.trim().to_owned());
                                }
                            }
                        }
                        serde_json::Value::Array(items) => stack.extend(items),
                        serde_json::Value::Object(fields) => stack.extend(fields.values()),
                        _ => {}
                    }
                }
            }
            // Only a later PASS marker actually overrides the FAIL this row records; other non-FAIL markers
            // (BLOCKED before it, a verdict-less marker) disagree with nothing and name no later PASS.
            let overridden_by_pass = markers.iter().enumerate().any(|(index, line)| {
                frank_session::session::lane_report::verdict_of_recorded(line).as_deref() == Some("PASS")
                    && markers[..=index]
                        .iter()
                        .any(|earlier| {
                            matches!(
                                frank_session::session::lane_report::verdict_of_recorded(earlier).as_deref(),
                                Some("FAIL" | "FINDINGS")
                            )
                        })
            });
            let title = if overridden_by_pass {
                "VERDICT: FAIL overridden by later PASS line".to_owned()
            } else {
                "VERDICT: FAIL with no findings".to_owned()
            };
            let body = if markers.is_empty() {
                format!("Reduced verdict {verdict_line:?} with no finding rows in any accepted yield.")
            } else {
                format!(
                    "Reduced verdict {verdict_line:?} with no finding rows in any accepted yield. Marker lines:\n{}",
                    markers.join("\n")
                )
            };
            Some((title, body))
        } else {
            None
        };
    let findings_count = findings.len() + usize::from(synthetic_finding.is_some());
    let minutes = facts.wall_ms.map(|ms| ms as f64 / 60_000.0);
    // The parse above ran before this transaction begins; re-cap the wait from the caller's deadline
    // still remaining, so the `BEGIN IMMEDIATE` wait cannot overshoot it by the parse time.
    if let Some(deadline) = deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        conn.busy_timeout(left.min(Duration::from_millis(i32::MAX as u64)))?;
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Re-check stale inside the Immediate tx: a settle on its own conn can commit between the pre-tx check and here; under Immediate it committed before (seen below) or waits on busy_timeout for this tx, so returning false before any write keeps its verdict and findings from this snapshot's count-based DELETE.
    { let stale: Option<(Option<String>, Option<i64>)> = tx.query_row("SELECT state, transcript_size FROM review_runs WHERE run_key = ?1", params![lane], |row| Ok((row.get(0)?, row.get(1)?))).optional()?; if review_state(settled_state.or(facts.state.as_deref()), None) == Some(LANE_RUNNING_STATE) && stale.is_some_and(|(state, size)| state.as_deref().is_some_and(|state| state != LANE_RUNNING_STATE) && transcript_size.is_some_and(|n| Some(n) <= size)) { return Ok(false); } }
    tx.execute(
        REVIEW_RUN_UPSERT,
        named_params! {
            ":run_key": lane,
            ":source": "lane",
            ":lane": lane,
            ":label": facts.label,
            ":spawner": facts.parent,
            ":repo_range": repo_range,
            ":head_sha": head_sha.as_deref(),
            ":head_revision": HEAD_REVISION,
            ":brief_sha256": brief_sha256,
            ":role_sha256": role_sha256,
            ":seat": facts.seat,
            ":model": facts.model,
            ":models": facts.models,
            ":thinking": facts.thinking,
            ":model_calls": facts.model_calls,
            ":tool_calls": facts.tool_calls,
            ":total_tokens": facts.total_tokens,
            ":cost_nano": facts.cost_nano,
            ":minutes": minutes,
            ":state": review_state(settled_state.or(facts.state.as_deref()), head_sha.as_deref()),
            ":started_ms": facts.started_ms,
            ":verdict_line": verdict_line,
            ":overall_correctness": overall_correctness,
            ":findings_count": i64::try_from(findings_count)?,
            ":transcript_size": transcript_size,
        },
    )?;
    let run_id: i64 = tx.query_row(
        "SELECT id FROM review_runs WHERE run_key = ?1",
        params![lane],
        |row| row.get(0),
    )?;
    for (ordinal, item) in (0_i64..).zip(findings.iter()) {
        let integer = |value: &serde_json::Value| {
            value
                .as_i64()
                .or_else(|| value.as_str()?.parse::<i64>().ok())
        };
        let priority = match &item["priority"] {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        let confidence = item["confidence"]
            .as_f64()
            .or_else(|| item["confidence"].as_str()?.parse::<f64>().ok());
        tx.execute(
            REVIEW_FINDING_UPSERT,
            named_params! {
                ":run_id": run_id,
                ":ordinal": ordinal,
                ":file_path": item["file_path"].as_str(),
                ":line_start": integer(&item["line_start"]),
                ":line_end": integer(&item["line_end"]),
                ":priority": priority,
                ":confidence": confidence,
                ":title": item["title"].as_str().unwrap_or(""),
                ":body": item["body"].as_str().unwrap_or(""),
            },
        )?;
    }
    if let Some((title, body)) = &synthetic_finding {
        tx.execute(
            REVIEW_FINDING_UPSERT,
            named_params! {
                ":run_id": run_id,
                ":ordinal": i64::try_from(findings.len())?,
                ":file_path": Option::<&str>::None,
                ":line_start": Option::<i64>::None,
                ":line_end": Option::<i64>::None,
                ":priority": "1",
                ":confidence": Option::<f64>::None,
                ":title": title,
                ":body": body,
            },
        )?;
    }
    tx.execute(
        "DELETE FROM review_findings WHERE run_id = ?1 AND ordinal >= ?2",
        params![run_id, i64::try_from(findings_count)?],
    )?;
    if let Some(text) = &brief {
        tx.execute(
            "INSERT OR IGNORE INTO review_briefs (sha256, text) VALUES (?1, ?2)",
            params![brief_sha256, text],
        )?;
    }
    tx.commit()?;
    Ok(true)
}
