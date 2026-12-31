//! The lanes whose brief names an issue or an ask of the chat, and what each cost: the rows
//! `frank status --asks` joins to its table. Read-only, beside `tracked_asks` and `progress_rows`.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::brief_lines::{ask_of_brief, issue_of_brief, issue_on_ask_line};
use super::chat_asks::ChatAsk;
use super::lane_run::brief_of_transcript;
use super::redact::is_marked;
use super::relay_links::holders;

/// One lane whose brief names an issue.
#[derive(Debug, Clone)]
pub struct IssueLane {
    pub issue: i64,
    /// The lane's session file, without a `.zst` ending.
    pub transcript: String,
    /// `None` when the archive has the brief but no lane record yet: the lane has not ended.
    pub lane: Option<String>,
    pub started_ms: Option<i64>,
    pub landed_sha: Option<String>,
    pub landed_at_ms: Option<i64>,
    /// `lane_runs.outcome`, the class the archive gives the lane (`SET_OUTCOME`); `None` with no record.
    pub outcome: Option<String>,
    /// `lane_runs.branch` is set: the lane wrote on a branch of its own. Reviewers and verifiers never do.
    pub branch: bool,
    /// The repository the lane works in, `lane_facts.target_repo`; `None` when the record names none or there is no record.
    pub repo: Option<String>,
    /// `lane_runs.deliverable_kind`, what the lane was spawned to deliver; `None` when the record names none or there is no record.
    pub deliverable_kind: Option<String>,
}

/// The chat ask a lane is linked to: a `user_asks` row, or a typed ask by its text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum AskKey {
    /// The `user_asks` row's id. The lane's `IssueLane::issue` repeats it.
    Row(i64),
    /// The text of the typed ask whose words the lane quotes (`ChatAsk::text`); its `IssueLane::issue` is `NO_ASK`.
    Text(String),
}

/// The `lane_runs` columns `lane_row` reads, in order, then the repository and the ask: the issue is the ninth,
/// the repository the tenth, the ask the eleventh and the deliverable kind the twelfth.
const LANE_COLUMNS: &str = "lane_runs.lane, lane_runs.transcript, lane_runs.started_ms, lane_runs.landed, lane_runs.landed_sha, lane_runs.landed_at_ms, lane_runs.outcome, lane_runs.branch, lane_runs.issue, lane_facts.target_repo, lane_runs.ask, lane_runs.deliverable_kind";

/// The tables `LANE_COLUMNS` reads: each lane's record and its facts, which name the repository it works in.
const LANE_FROM: &str = "lane_runs LEFT JOIN lane_facts ON lane_facts.lane = lane_runs.lane";

/// The newest run first where a revive shares the transcript, and so the start, of the lane it continues.
const NEWEST_FIRST: &str = "ORDER BY lane_runs.started_ms DESC, lane_runs.rowid DESC";

const BRIEF_WORDS: [&str; 6] = ["issue", "issues", "fixes", "closes", "resolves", "refs"];

/// The full-text index finds messages that name one of the requested issues with one of
/// `BRIEF_WORDS` before the number. Only the first user message of each session file qualifies.
/// `issue_of_brief` settles which issue each states. The records query below reads lanes
/// whose issue is already recorded in `lane_runs.issue`.
const BRIEFS: &str = "SELECT sm.session_file, sm.timestamp_ms, sm.text FROM session_messages_fts f
  JOIN session_messages sm ON sm.id = f.rowid
  WHERE session_messages_fts MATCH ?1 AND sm.role = 'user' AND sm.lane IS NOT NULL
  AND sm.seq = (SELECT MIN(p.seq) FROM session_messages p
    WHERE p.session_file = sm.session_file AND p.role = 'user')";

/// Whether a `lane_runs` name is the `session:<session id>` fallback: the archive's row of a transcript no lane
/// record had named yet. Beside a named lane on the same transcript it is that lane's own work, not another run.
pub fn is_session_row(lane: &str) -> bool {
    lane.starts_with("session:")
}

/// The runs found for each (issue or chat ask, transcript): the key is an issue number, or an `AskKey` for a chat ask.
type Found<K> = BTreeMap<(K, String), Vec<IssueLane>>;

/// The runs of `found` with the key each was found for. A `session:` row beside a named lane is left out.
fn runs_of<K: Clone>(mut found: Found<K>) -> impl Iterator<Item = (K, IssueLane)> {
    let has_lane_id = |run: &IssueLane| run.lane.as_deref().is_some_and(|lane| !is_session_row(lane));
    for runs in found.values_mut() {
        if runs.iter().any(has_lane_id) {
            runs.retain(has_lane_id);
        }
    }
    found
        .into_iter()
        .flat_map(|((key, _), runs)| runs.into_iter().map(move |run| (key.clone(), run)))
}

/// A lane whose brief has an `ask: N` line, and the issue its record names.
struct AskedLane {
    ask: i64,
    recorded: Option<i64>,
    /// Its `issue` is `ask`.
    lane: IssueLane,
}

impl AskedLane {
    /// Whether `ask: N` is issue N and not the ask with that id (see `means_issue`).
    fn means_issue(&self, created: &BTreeMap<i64, i64>) -> bool {
        means_issue(self.ask, self.lane.started_ms, created)
    }
}

/// Whether a bare `ask: N` on a lane that started at `started_ms` is issue N and not the ask with that id: N is one
/// of the issues `created` holds, by number with the time each was created, and the lane started after N was. The
/// numbers of the two overlap.
fn means_issue(ask: i64, started_ms: Option<i64>, created: &BTreeMap<i64, i64>) -> bool {
    match (started_ms, created.get(&ask)) {
        (Some(started), Some(created)) => started > *created,
        _ => false,
    }
}

/// The lanes whose `ask: N` line has one of `numbers`, the newest run first.
fn lanes_asked(conn: &Connection, numbers: &[i64]) -> anyhow::Result<Vec<AskedLane>> {
    let numbers = serde_json::to_string(numbers)?;
    let mut asked = conn.prepare(&format!(
        "SELECT {LANE_COLUMNS} FROM {LANE_FROM} WHERE lane_runs.ask IN (SELECT value FROM json_each(?1)) {NEWEST_FIRST}"
    ))?;
    let lanes = asked
        .query_map(params![numbers], |row| {
            let ask: i64 = row.get(10)?;
            Ok(AskedLane { ask, recorded: row.get(8)?, lane: lane_row(row, ask)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(lanes)
}

/// The lanes whose brief names one of `issues`, each the issue's number and the milliseconds it was created. A
/// lane's brief is its first user message in the archive, and a lane run with a record is taken from the record.
/// A brief that states no issue but has the line `ask: N` names issue N when the lane started after N was created.
/// A lane id is one run: each appears once per issue, and a revive on the transcript of the lane it continues is a
/// run of its own, listed before that lane. Which lanes count for a project is the caller's choice, from
/// `IssueLane::repo` and the transcript path.
pub fn issue_lanes(conn: &Connection, issues: &[(i64, i64)]) -> anyhow::Result<Vec<IssueLane>> {
    if issues.is_empty() {
        return Ok(Vec::new());
    }
    let created: BTreeMap<i64, i64> = issues.iter().copied().collect();
    let numbers: Vec<i64> = created.keys().copied().collect();
    let mut found = Found::<i64>::new();
    let terms: Vec<String> = numbers
        .iter()
        .flat_map(|issue| BRIEF_WORDS.map(|word| format!("\"{word} {issue}\"")))
        .collect();
    let query = terms.join(" OR ");
    let mut briefs = conn.prepare(BRIEFS)?;
    let mut on_transcript = conn.prepare(&format!(
        "SELECT {LANE_COLUMNS} FROM {LANE_FROM} WHERE lane_runs.transcript IN (?1, ?1 || '.zst') {NEWEST_FIRST}"
    ))?;
    for row in briefs.query_map(params![query], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })? {
        let (file, timestamp_ms, text) = row?;
        let Some(issue) = issue_of_brief(&text).filter(|issue| created.contains_key(issue)) else {
            continue;
        };
        let recorded = on_transcript
            .query_map(params![file], |row| {
                Ok((row.get::<_, Option<i64>>(8)?, lane_row(row, issue)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // The newest run is the brief's whatever its record says; an earlier one recorded for another issue is not.
        let mut runs: Vec<IssueLane> = recorded
            .into_iter()
            .enumerate()
            .filter(|(at, (stated, _))| *at == 0 || stated.is_none_or(|stated| stated == issue))
            .map(|(_, (_, lane))| lane)
            .collect();
        if runs.is_empty() {
            runs.push(brief_lane(issue, file.clone(), timestamp_ms));
        }
        found.insert((issue, file), runs);
    }
    let ids = serde_json::to_string(&numbers)?;
    let mut records = conn.prepare(&format!(
        "SELECT {LANE_COLUMNS} FROM {LANE_FROM} WHERE lane_runs.issue IN (SELECT value FROM json_each(?1)) {NEWEST_FIRST}"
    ))?;
    let mut lanes = records
        .query_map(params![ids], |row| {
            let issue: i64 = row.get(8)?;
            lane_row(row, issue)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    lanes.extend(
        lanes_asked(conn, &numbers)?
            .into_iter()
            .filter(|asked| asked.recorded.is_none() && asked.means_issue(&created))
            .map(|asked| asked.lane),
    );
    for lane in lanes {
        let runs = found.entry((lane.issue, lane.transcript.clone())).or_default();
        if runs.iter().all(|run| run.lane != lane.lane) {
            runs.push(lane);
        }
    }
    Ok(runs_of(found).map(|(_, lane)| lane).collect())
}

/// The lanes whose `ask: N` line names one of `asks`, ids of `user_asks`, each keyed `AskKey::Row` with that id, which
/// its `IssueLane::issue` repeats. `issues` is what `issue_lanes` takes. A lane whose N is the issue of that number, by
/// its record or by the rule `issue_lanes` reads a bare `ask: N` with, does not serve the ask N and is left out.
pub fn ask_lanes(
    conn: &Connection,
    asks: &[i64],
    issues: &[(i64, i64)],
) -> anyhow::Result<Vec<(AskKey, IssueLane)>> {
    let created: BTreeMap<i64, i64> = issues.iter().copied().collect();
    let mut found = Found::<AskKey>::new();
    for asked in lanes_asked(conn, asks)? {
        if asked.recorded != Some(asked.ask) && !asked.means_issue(&created) {
            found
                .entry((AskKey::Row(asked.ask), asked.lane.transcript.clone()))
                .or_default()
                .push(asked.lane);
        }
    }
    Ok(runs_of(found).collect())
}

/// The shortest quoted span, in characters, that links a lane to a chat ask by its words.
pub(super) const WORD_LINK_MIN: usize = 16;

/// The `issue` of a lane a quote links to a typed ask no `user_asks` row holds: that message has no row id to repeat.
const NO_ASK: i64 = 0;

/// The lanes whose brief's first `ask: ` line, or a relayed message sent to them, quotes a span of at least
/// `WORD_LINK_MIN` characters (see `quoted_spans`) that a typed ask the user sent before contains: before the lane
/// started for a brief, before the message was sent for a relay. A span links to the newest such ask a `user_asks`
/// row holds, else to the newest typed ask (`ChatAsk::ask`) with the span, by that message's text (`AskKey::Text`):
/// each distinct typed message is its own row. A lane started when its brief was typed, as
/// `issue_lanes` has its start when no record exists. Briefs and relays sent at or after `since_ms` are read, the
/// window `chat_asks` reads its messages in, so every message one can link is in `chats`. `chats` are those
/// messages, newest first. A relay's quotes were matched when the archive took it in (`relay_links`).
pub fn word_lanes(conn: &Connection, chats: &[ChatAsk], since_ms: i64) -> anyhow::Result<Vec<(AskKey, IssueLane)>> {
    // The predicate is the `ask: ` line filter below, in SQL: a line starts with `ask: ` exactly when the text,
    // with a newline in front, has a newline and `ask: `. `session_messages_ask_line` has the same predicate.
    let mut briefs = conn.prepare(
        "SELECT sm.session_file, sm.timestamp_ms, sm.text FROM session_messages sm
        WHERE sm.role = 'user' AND sm.lane IS NOT NULL AND sm.timestamp_ms >= ?1
        AND instr(char(10) || sm.text, char(10) || 'ask: ') > 0
        AND sm.seq = (SELECT MIN(p.seq) FROM session_messages p
          WHERE p.session_file = sm.session_file AND p.role = 'user')",
    )?;
    let mut on_transcript = conn.prepare(&format!(
        "SELECT {LANE_COLUMNS} FROM {LANE_FROM} WHERE lane_runs.transcript IN (?1, ?1 || '.zst') {NEWEST_FIRST}"
    ))?;
    // Each quote: its file, when the lane was told, whether by a relay, and the chat messages that have the words.
    let mut quotes: Vec<(String, i64, bool, Vec<&ChatAsk>)> = Vec::new();
    for brief in briefs.query_map(params![since_ms], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
    })? {
        let (file, started_ms, text) = brief?;
        let Some(line) = text.lines().find_map(|line| line.strip_prefix("ask: ")) else {
            continue;
        };
        // An `ask: ` line naming an issue (#N) outside quoted words quotes that issue, not a chat ask; its
        // words belong to the issue. A `#N` only inside the quote is part of the quoted words.
        if issue_on_ask_line(&outside_quotes(line)).is_some() {
            continue;
        }
        for span in quoted_spans(line).into_iter().filter(|span| span.chars().count() >= WORD_LINK_MIN) {
            let held = chats.iter().filter(|chat| chat.text.contains(span)).collect();
            quotes.push((file.clone(), started_ms, false, held));
        }
    }
    // An archive no newer pass has opened for writing has no `relay_word_link` table yet.
    let relayed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'relay_word_link')",
        [],
        |row| row.get(0),
    )?;
    if relayed {
        // Newest first: a later relay reaches every run an earlier one did. The text, file and time come from the
        // rows as they are now: a redacted relay has no quote left, a dropped row has no row, a transcript rehydrated
        // from `.zst` to `.jsonl` has the plain file. The entry ids say the row is still the message that was linked,
        // not an id the archive reused.
        let mut statement = conn.prepare(
            // Grouped once over the whole link table, then cut by time on the outer join: an `IN` list of the window's
            // messages made one index probe per message (about 2 million on the live archive, 1.1 s of CPU).
            "SELECT sm.id, sm.session_file, sm.timestamp_ms, sm.text FROM (
               SELECT relay_id, max(relay_entry) AS relay_entry FROM relay_word_link GROUP BY relay_id) l
             JOIN session_messages sm ON sm.id = l.relay_id AND sm.entry_id = l.relay_entry
             WHERE sm.timestamp_ms >= ?1",
        )?;
        let mut relays = Vec::new();
        for row in statement.query_map(params![since_ms], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })? {
            let (id, file, sent_ms, text) = row?;
            if is_marked(&text) {
                continue;
            }
            let spans: Vec<String> = quoted_spans(&text)
                .into_iter()
                .filter(|span| span.chars().count() >= WORD_LINK_MIN)
                .map(str::to_owned)
                .collect();
            if !spans.is_empty() {
                relays.push((id, file, sent_ms, spans));
            }
        }
        // Newest first, as the table used to be read. Sorted in memory, so the text is not sorted in SQL.
        relays.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
        let spans = relays.iter().flat_map(|(_, _, _, spans)| spans).map(String::as_str);
        let places = holders(spans, chats.iter().map(|chat| chat.text.as_str()));
        for (_, file, sent_ms, spans) in &relays {
            for held in spans.iter().filter_map(|span| places.get(span.as_str())) {
                quotes.push((file.clone(), *sent_ms, true, held.iter().map(|&at| &chats[at]).collect()));
            }
        }
    }
    let mut found = Found::<AskKey>::new();
    for (file, started_ms, relay, held) in quotes {
        // A message a `user_asks` row holds is the newest such one, as before; else the newest typed ask with the
        // span, an ask as `asks::is_ask_message` labels it (`ChatAsk::ask`) and no row yet holds.
        let Some(chat) = held
            .iter()
            .find(|chat| chat.asked_ms < started_ms && !chat.asks.is_empty())
            .or_else(|| held.iter().find(|chat| chat.asked_ms < started_ms && chat.ask && chat.asks.is_empty()))
        else {
            continue;
        };
        // Each distinct typed message is its own row, so the lane links by the message's text, whether a
        // `user_asks` row holds the message or not. Linking by the row would put the lane on every row holding a
        // message that row holds, and a row can hold messages of other words, which are other asks' rows.
        let entry = (AskKey::Text(chat.text.clone()), file.clone());
        if found.contains_key(&entry) {
            continue;
        }
        let mut runs: Vec<IssueLane> = on_transcript
            .query_map(params![file], |row| lane_row(row, NO_ASK))?
            .collect::<rusqlite::Result<_>>()?;
        if relay {
            // A relay reaches only the runs already started when it was sent; an older run never received it.
            runs.retain(|run| run.started_ms.is_some_and(|at| at <= started_ms));
            if runs.is_empty() {
                continue;
            }
        } else if runs.is_empty() {
            runs.push(brief_lane(NO_ASK, file.clone(), started_ms));
        }
        found.insert(entry, runs);
    }
    Ok(runs_of(found).collect())
}

/// `line` with its quoted spans (straight double quotes, curly double quotes or backticks, as `quoted_spans` reads
/// them) left out; a quote that is never closed ends the scan.
fn outside_quotes(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let Some(at) = rest.find(['"', '“', '`']) else {
            text.push_str(rest);
            break;
        };
        let Some(open) = rest[at..].chars().next() else {
            break;
        };
        text.push_str(&rest[..at]);
        text.push(' ');
        let close = if open == '“' { '”' } else { open };
        let body = &rest[at + open.len_utf8()..];
        let Some(end) = body.find(close) else {
            break;
        };
        rest = &body[end + close.len_utf8()..];
    }
    text
}

/// The spans of `line` quoted with straight double quotes, curly double quotes or backticks, in order, each without its
/// quotes. A quote that is never closed ends the scan.
pub(super) fn quoted_spans(line: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find(['"', '“', '`']) {
        let Some(open) = rest[at..].chars().next() else {
            break;
        };
        let close = if open == '“' { '”' } else { open };
        let body = &rest[at + open.len_utf8()..];
        let Some(end) = body.find(close) else {
            break;
        };
        spans.push(&body[..end]);
        rest = &body[end + close.len_utf8()..];
    }
    spans
}

/// The lane of a brief with no `lane_runs` row yet: no lane id, started when its brief was typed.
fn brief_lane(issue: i64, transcript: String, started_ms: i64) -> IssueLane {
    IssueLane {
        issue,
        transcript,
        lane: None,
        started_ms: Some(started_ms),
        landed_sha: None,
        landed_at_ms: None,
        outcome: None,
        branch: false,
        repo: None,
        deliverable_kind: None,
    }
}

/// The issue of `issues` that the brief of the lane transcript at `transcript` names, as `issue_lanes` reads it: the
/// issue its brief states, else a bare `ask: N` that `means_issue` reads as issue N for a lane that started at
/// `started_ms`. The archive's first user message of that session file, without its `.zst`, is the brief; a transcript
/// the archive has not read gives its brief from the file itself. `None` when neither names one of `issues` or the
/// file cannot be read.
pub fn issue_of_transcript(
    conn: &Connection,
    transcript: &Path,
    issues: &[(i64, i64)],
    started_ms: Option<i64>,
) -> anyhow::Result<Option<i64>> {
    let text = transcript.to_string_lossy();
    let file = text.strip_suffix(".zst").unwrap_or(text.as_ref());
    let archived: Option<String> = conn
        .query_row(
            "SELECT text FROM session_messages WHERE session_file = ?1 AND role = 'user' ORDER BY seq LIMIT 1",
            params![file],
            |row| row.get(0),
        )
        .optional()?;
    let Some(brief) = archived.or_else(|| brief_of_transcript(transcript)) else {
        return Ok(None);
    };
    let created: BTreeMap<i64, i64> = issues.iter().copied().collect();
    Ok(match issue_of_brief(&brief) {
        Some(issue) => created.contains_key(&issue).then_some(issue),
        None => ask_of_brief(&brief).filter(|&ask| means_issue(ask, started_ms, &created)),
    })
}

/// A stored transcript path without its `.zst` ending.
fn plain(transcript: String) -> String {
    match transcript.strip_suffix(".zst") {
        Some(path) => path.to_owned(),
        None => transcript,
    }
}

/// One `lane_runs` row as an `IssueLane` for `issue`, its transcript without a `.zst` ending.
fn lane_row(row: &Row<'_>, issue: i64) -> rusqlite::Result<IssueLane> {
    let landed: i64 = row.get(3)?;
    let landed_sha: Option<String> = row.get(4)?;
    let branch: Option<String> = row.get(7)?;
    let repo: Option<String> = row.get(9)?;
    Ok(IssueLane {
        issue,
        transcript: plain(row.get(1)?),
        lane: Some(row.get(0)?),
        started_ms: row.get(2)?,
        landed_sha: landed_sha.filter(|sha| landed == 1 && !sha.is_empty()),
        landed_at_ms: row.get(5)?,
        outcome: row.get(6)?,
        branch: branch.is_some_and(|branch| !branch.is_empty()),
        repo: repo.filter(|repo| !repo.is_empty()),
        deliverable_kind: row.get::<_, Option<String>>(11)?.filter(|kind| !kind.is_empty()),
    })
}

/// What the archive holds of one lane in a root's tree.
pub struct TreeCost {
    pub root: String,
    pub lane: String,
    /// The lane's session file, without a `.zst` ending.
    pub transcript: String,
    /// The cost in nano-USD. The archive reads a transcript onto one row, so where runs share one, that row
    /// has the cost of them all and the others have none.
    pub cost_nano: i64,
}

/// The cost of every root and each lane under it, one row per lane, and of the `session:` row on the same
/// transcript, which has the cost until the lane's own row is read. A lane with no record is not returned; a
/// root with no record still seeds its tree. `CROSS JOIN` holds SQLite to an index lookup for each lane of the
/// tree; it otherwise scans `lane_runs` once per root.
const TREE_COSTS: &str = "WITH RECURSIVE tree(lane) AS (
  SELECT ?1
  UNION
  SELECT l.lane FROM lane_runs l JOIN tree t ON l.parent = t.lane)
SELECT l.lane, l.transcript, l.cost_nano FROM tree t CROSS JOIN lane_runs l ON l.lane = t.lane
UNION ALL
SELECT s.lane, s.transcript, s.cost_nano FROM tree t CROSS JOIN lane_runs l ON l.lane = t.lane
  CROSS JOIN lane_runs s ON s.transcript IN (l.transcript,
  CASE WHEN l.transcript LIKE '%.zst' THEN substr(l.transcript, 1, length(l.transcript) - 4)
  ELSE l.transcript || '.zst' END)
  WHERE s.lane LIKE 'session:%' AND s.lane <> l.lane";

/// Every root and each lane under it, with its cost. `UNION` ends the walk at a cycle.
pub fn tree_costs(conn: &Connection, roots: &[String]) -> anyhow::Result<Vec<TreeCost>> {
    let mut statement = conn.prepare(TREE_COSTS)?;
    let mut out = Vec::new();
    for root in roots {
        for row in statement.query_map(params![root], |row| {
            Ok(TreeCost {
                root: root.clone(),
                lane: row.get(0)?,
                transcript: plain(row.get(1)?),
                cost_nano: row.get(2)?,
            })
        })? {
            out.push(row?);
        }
    }
    Ok(out)
}
