use std::borrow::Cow;
use std::path::Path;

use frank_types::Message;

use super::super::entries::SessionEntry;
use super::super::store::{parse_entry_line, user_message_text};

mod verdicts_verifier;

pub use verdicts_verifier::{
    PICTURES_DETAIL, VerifierSignals, verdict_of_verifier_signals, verifier_bash_runs, verifier_report_images,
    verifier_verdict_word, yield_report_images,
};

const MARKER: &[u8] = b"verdict:";

/// Borrowed report lines outside code examples, without LF, CRLF or CR terminators.
/// A fence closes at zero to three spaces, or at four spaces after a three-space opener.
/// Indented code cannot open a fence.
/// Keep in sync with `_verdict_prose_lines` in tools/review-ready.py.
pub fn verdict_prose_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    let lines = std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let Some(at) = rest.find(['\r', '\n']) else {
            return Some(std::mem::take(&mut rest));
        };
        let (line, end) = rest.split_at(at);
        rest = end.strip_prefix("\r\n").unwrap_or(&end[1..]);
        Some(line)
    });
    let mut fence = None;
    lines.filter(move |line| {
        let bare = line.trim_start_matches(' ');
        let indent = line.len() - bare.len();
        let marker = bare.as_bytes().first().copied().filter(|&b| matches!(b, b'`' | b'~'));
        let run = marker.map_or(0, |mark| bare.bytes().take_while(|&byte| byte == mark).count());
        if let Some((open, width, open_indent)) = fence {
            if (indent < 4 || (indent == 4 && open_indent == 3))
                && marker == Some(open)
                && run >= width
                && bare[run..].trim_matches([' ', '\t']).is_empty()
            {
                fence = None;
            }
            return false;
        }
        if indent >= 4 || bare.starts_with('\t') {
            return false;
        }
        if run >= 3 && let Some(marker) = marker
            && (marker != b'`' || !bare[run..].contains('`'))
        {
            fence = Some((marker, run, indent));
            return false;
        }
        true
    })
}

/// From the last `VERDICT:` outside code examples (any case, any position) to the end of its
/// line, trimmed. `None` when there is no such marker. Inline mentions are still markers here.
pub fn verdict_line(text: &str) -> Option<&str> {
    verdict_prose_lines(text).filter_map(|line| {
        let at = line.as_bytes().windows(MARKER.len())
            .rposition(|window| window.eq_ignore_ascii_case(MARKER))?;
        Some(line[at..].trim_end())
    }).last()
}

/// The verdict word of `text`: first word after its last `VERDICT:` (see `verdict_line`), stripped
/// and upper-cased. `Some("")` if nothing follows, `None` without a marker.
pub fn verdict_word(text: &str) -> Option<String> {
    let line = verdict_line(text)?;
    Some(verdict_token_after_marker(&line[MARKER.len()..]))
}

/// (sha, word) after a `VERDICT` marker, from its first two tokens: a sha-like token (7-40 hex)
/// before a verdict word, or after one, is the sha (lower-cased); the word is the first token's,
/// or the second's when a sha precedes it. Head binding stays with callers that know the head.
fn verdict_parts_after_marker(rest: &str) -> (Option<String>, String) {
    let clean = |token: &str| token.trim_matches(|c: char| !c.is_alphanumeric()).to_uppercase();
    let sha = |token: &str| clean(token).to_ascii_lowercase();
    let verdict = |word: &str| matches!(word, "PASS" | "FAIL" | "FINDINGS" | "BLOCKED" | "CORRECT" | "INCORRECT");
    let mut tokens = rest.split_whitespace();
    let Some(first) = tokens.next() else { return (None, String::new()) };
    let (first_word, second) = (clean(first), tokens.next());
    if is_sha_like(first) && let Some(w) = second.map(clean) && verdict(&w) {
        return (Some(sha(first)), w);
    }
    if verdict(&first_word) && let Some(s) = second.filter(|t| is_sha_like(t)) {
        return (Some(sha(s)), first_word);
    }
    (None, first_word)
}
/// The word of `verdict_parts_after_marker`.
fn verdict_token_after_marker(rest: &str) -> String {
    verdict_parts_after_marker(rest).1
}
/// The sha a verdict line names beside its word (`VERDICT: <sha> PASS` or `VERDICT: PASS <sha>`),
/// lower-cased; `None` when it names none. Callers that know the head bind it themselves.
pub fn verdict_line_sha(line: &str) -> Option<String> {
    let at = line.as_bytes().windows(MARKER.len()).rposition(|w| w.eq_ignore_ascii_case(MARKER))?;
    verdict_parts_after_marker(&line[at + MARKER.len()..]).0
}

/// Whether `token` (edges stripped) is sha-like: 7-40 hex digits.
fn is_sha_like(token: &str) -> bool {
    let token = token.trim_matches(|c: char| !c.is_alphanumeric());
    (7..=40).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The word a report gives for its verdict: first word after a line-opening `VERDICT` (colon
/// accepted, any case). Only the three playbook words count, the last such line wins.
fn verdict_mark_word(text: &str) -> Option<String> {
    const WORD: &str = "VERDICT";
    verdict_prose_lines(text)
        .filter_map(|line| {
            // Emphasis around the marker (`**VERDICT: FAIL**`, `**VERDICT:** FAIL`) still opens with it.
            let line = line.trim().trim_matches(|c: char| c == '*' || c == '_');
            let head = line.as_bytes().get(..WORD.len())?;
            if !head.eq_ignore_ascii_case(WORD.as_bytes()) {
                return None;
            }
            let rest = line[WORD.len()..]
                .trim_start_matches(|c: char| c == ':' || c == '*' || c == '_' || c.is_whitespace());
            Some(verdict_token_after_marker(rest))
        })
        .filter(|word| matches!(word.as_str(), "PASS" | "FAIL" | "BLOCKED"))
        .last()
}

/// `verdict_mark_word` of the final line alone: the last line of `text` that is not blank, a seat
/// canary or `END`.
fn verdict_final_mark_word(text: &str) -> Option<String> {
    let line = verdict_prose_lines(text).map(str::trim).filter(|line| {
        let bare = line.trim_matches(|c: char| c == '*' || c == '_');
        !bare.is_empty() && bare != "END" && !is_seat_canary(bare)
    }).last()?;
    verdict_mark_word(line)
}

/// Whether the last non-blank, non-canary line of `text` is a verdict line (`VERDICT:` then `PASS`,
/// `FAIL` or `BLOCKED`); a seat canary closing the reply after it is skipped.
pub fn ends_with_verdict(text: &str) -> bool {
    ending_verdict_word(text).is_some()
}

/// The verdict word after the opening marker of the ending verdict line: `PASS`/`FAIL`/`BLOCKED`,
/// read after the first marker (never the last).
pub fn ending_verdict_word(text: &str) -> Option<String> {
    let line = verdict_ending(text)?;
    let stripped = line.trim_matches(|c: char| c == '*' || c == '_');
    let word = verdict_token_after_marker(&stripped[MARKER.len()..]);
    matches!(word.as_str(), "PASS" | "FAIL" | "BLOCKED").then_some(word)
}

/// The canonical verdict line of `text`'s ending verdict: `VERDICT: <word>` from
/// `ending_verdict_word`. The line a reader stores or appends, so a quoted marker later on the
/// same line cannot override the opening marker's word downstream.
pub fn ending_verdict_line(text: &str) -> Option<String> {
    ending_verdict_word(text).map(|word| format!("VERDICT: {word}"))
}

/// The last line of `text` that is not blank or a seat canary, when that line opens with `VERDICT:`. A
/// marker quoted inside prose that follows it, or a line that only mentions the marker, does not count.
fn verdict_ending(text: &str) -> Option<&str> {
    let line = verdict_prose_lines(text)
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_seat_canary(line))
        .last()?;
    // Markdown emphasis around the line (`**VERDICT: PASS**`) still opens with the marker once stripped.
    let stripped = line.trim_matches(|c: char| c == '*' || c == '_');
    stripped
        .as_bytes()
        .get(..MARKER.len())?
        .eq_ignore_ascii_case(MARKER)
        .then_some(line)
}

/// Whether `line` is a seat canary: `SEAT-` then an upper-case name, as the role texts end their reply.
fn is_seat_canary(line: &str) -> bool {
    line.strip_prefix("SEAT-").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// The text of a yield field: a string as-is, or an array's strings joined by newlines.
fn yield_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(items) => {
            let parts: Vec<&str> = items.iter().filter_map(|v| v.as_str()).collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

/// Every signal one reviewer yield data object speaks. `verdict_of_signals` alone decides what they
/// mean; this only reads them, in the one case every case in the proof table shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewerSignals {
    /// `overall_correctness` is `correct`.
    pub correct_field: bool,
    /// `overall_correctness` is `incorrect`.
    pub incorrect_field: bool,
    /// The final verdict line (the last line opening with `VERDICT:`, after stripping markdown
    /// emphasis and case) reads PASS.
    pub final_line_pass: bool,
    /// The final verdict line (the last line opening with `VERDICT:`, after stripping markdown
    /// emphasis and case) reads BLOCKED.
    pub final_line_blocked: bool,
    /// Any line-opening marker in the yield text reads FAIL or INCORRECT (any round).
    pub fail_marker: bool,
    /// Any line-opening marker reads FINDINGS.
    pub findings_marker: bool,
    /// Any line-opening marker reads BLOCKED.
    pub blocked_marker: bool,
    /// Any finding has priority 0 or 1 (numeric or string form, `1.0` included).
    pub blocking_finding: bool,
    /// Any finding has a missing or non-numeric priority.
    pub unknown_finding: bool,
}

/// Reads the signals of one reviewer yield data object. A finding's priority counts as blocking
/// when it is the number 0 or 1 (a float-backed `1.0` included) or the string `"0"`/`"1"`, and as
/// unknown when it is missing or anything else; unknown never satisfies PASS.
pub fn reviewer_signals(data: &serde_json::Value) -> ReviewerSignals {
    let texts: Vec<String> = ["explanation", "report"]
        .iter()
        .filter_map(|key| yield_text(&data[*key]))
        .collect();
    let marker_words: Vec<String> = texts
        .iter()
        .flat_map(|text| verdict_prose_lines(text))
        .filter_map(opening_marker_word)
        .collect();
    let last = marker_words.last().map(String::as_str);
    let (mut blocking_finding, mut unknown_finding) = (false, false);
    if let Some(findings) = data["findings"].as_array() {
        for finding in findings {
            let priority = &finding["priority"];
            let number = priority
                .as_f64()
                .or_else(|| priority.as_str().and_then(|text| text.trim().parse::<f64>().ok()));
            match number {
                Some(priority) if priority == 0.0 || priority == 1.0 => blocking_finding = true,
                Some(_) => {}
                None => unknown_finding = true,
            }
        }
    }
    ReviewerSignals {
        correct_field: data["overall_correctness"].as_str() == Some("correct"),
        incorrect_field: data["overall_correctness"].as_str() == Some("incorrect"),
        final_line_pass: matches!(last, Some("PASS") | Some("CORRECT")),
        final_line_blocked: matches!(last, Some("BLOCKED")),
        fail_marker: marker_words
            .iter()
            .any(|word| word == "FAIL" || word == "INCORRECT"),
        findings_marker: marker_words.iter().any(|word| word == "FINDINGS"),
        blocked_marker: marker_words.iter().any(|word| word == "BLOCKED"),
        blocking_finding,
        unknown_finding,
    }
}

/// The verdict word of a set of accepted yields, by the one total rule. PASS has exactly one arm and
/// every condition must hold together: the final yield's field says correct, the final verdict line
/// (after stripping markdown emphasis and case) is PASS, no finding anywhere is priority 0 or 1, no
/// finding anywhere has a missing or non-numeric priority, no FAIL, FINDINGS or BLOCKED marker sits in any
/// accepted yield, and no earlier (non-final) yield conflicts with the final yield. An earlier yield
/// conflicts iff it differs from the final yield and is not supersedeable-incomplete, where
/// supersedeable-incomplete means no incorrect field, no final PASS line, no fail/findings/blocked
/// marker, no blocking finding and no unknown finding: identical earlier signals never conflict, a
/// markerless correct first yield (the verdict-steer case) is superseded by a complete
/// correct+PASS final yield, and an earlier incorrect/marker/blocking/unknown/marker-only-PASS
/// yield still blocks PASS. Anything else is never PASS: BLOCKED when the final yield's final
/// verdict line reads BLOCKED and no accepted yield has a FAIL marker or a blocking finding (so a
/// contract-shaped BLOCKED yield's `incorrect` field alone does not reduce it to FAIL, but a FAIL
/// marker or P0/P1 finding anywhere still yields FAIL), else FAIL when any FAIL signal exists
/// (incorrect field, blocking finding, or a FAIL/INCORRECT marker in any accepted yield), else
/// FINDINGS/BLOCKED markers as before, else no verdict. Both readers (archive ingest and replay,
/// task result and guard) call this one function, so they cannot disagree; the stored line is
/// canonical `VERDICT: <word>`. `signals` is empty when the final record could not be read: that is
/// no verdict, never evidence for PASS.
pub fn verdict_of_signals(signals: &[ReviewerSignals]) -> Option<&'static str> {
    let Some(final_yield) = signals.last() else {
        return None;
    };
    let supersedeable_incomplete = |signal: &ReviewerSignals| {
        !signal.incorrect_field
            && !signal.final_line_pass
            && !signal.fail_marker
            && !signal.findings_marker
            && !signal.blocked_marker
            && !signal.blocking_finding
            && !signal.unknown_finding
    };
    let conflicting = signals[..signals.len() - 1]
        .iter()
        .any(|signal| signal != final_yield && !supersedeable_incomplete(signal));
    let pass = final_yield.correct_field
        && !final_yield.fail_marker
        && !final_yield.findings_marker
        && !final_yield.blocked_marker
        && final_yield.final_line_pass
        && !conflicting
        && signals.iter().all(|signal| {
            !signal.blocking_finding
                && !signal.unknown_finding
                && !signal.fail_marker
                && !signal.findings_marker
                && !signal.blocked_marker
        });
    if pass {
        return Some("PASS");
    }
    if final_yield.final_line_blocked
        && !signals
            .iter()
            .any(|signal| signal.fail_marker || signal.blocking_finding)
    {
        return Some("BLOCKED");
    }
    let fail_signal = signals.iter().any(|signal| {
        signal.incorrect_field || signal.fail_marker || signal.blocking_finding
    });
    if fail_signal {
        return Some("FAIL");
    }
    if signals.iter().any(|signal| signal.findings_marker) {
        return Some("FINDINGS");
    }
    if signals.iter().any(|signal| signal.blocked_marker) {
        return Some("BLOCKED");
    }
    None
}

/// The verdict line of one reviewer yield data object: `verdict_of_signals` over its single set of
/// signals, canonicalised to `VERDICT: <word>`.
pub fn reviewer_verdict_of(data: &serde_json::Value) -> Option<String> {
    verdict_of_signals(&[reviewer_signals(data)])
        .map(|word| format!("VERDICT: {word}"))
}

/// The accepted yield data objects of a transcript's text, oldest first: every yield toolResult whose
/// `details.data` parses to an object, in file order. A line that does not parse at all is a torn
/// record future readers cannot see past; the reducer treats the transcript as unreadable evidence
/// (no verdict), never as proof the older yield stands.
pub fn accepted_yield_datas(text: &str) -> Vec<serde_json::Value> {
    let mut datas = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value["message"]["role"] == "toolResult"
            && value["message"]["toolName"] == "yield"
            && value["message"]["details"]["data"].is_object()
        {
            datas.push(value["message"]["details"]["data"].clone());
        }
    }
    datas
}

/// The recovery state of one run. `Accepted` retains the accepted payload even when that payload
/// is absent, so acceptance and payload presence cannot get out of sync. `Cleared` records the
/// entry that ended the accepted request, so a report fallback can stay in that replacement request.
pub enum YieldRecovery {
    Missing,
    Cleared { boundary: Option<String> },
    Accepted { data: Option<serde_json::Value> },
}

impl YieldRecovery {
    fn accept(&mut self, data: Option<serde_json::Value>) {
        *self = Self::Accepted { data };
    }

    fn clear(&mut self, boundary: Option<String>) {
        *self = Self::Cleared { boundary };
    }

    fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }

    /// The accepted payload, or `None` when no accepted payload stands.
    pub fn into_data(self) -> Option<serde_json::Value> {
        match self {
            Self::Missing | Self::Cleared { .. } => None,
            Self::Accepted { data } => data,
        }
    }

    /// The entry whose later request cleared an accepted yield, when recovery cleared one.
    pub fn cleared_boundary(&self) -> Option<&str> {
        match self {
            Self::Cleared { boundary } => boundary.as_deref(),
            _ => None,
        }
    }
}

/// The payload of a lane's last accepted `yield` in its transcript text, of any JSON type. A revived
/// lane shares the file with its predecessor, so only entries stamped from `start` to `settled_at`
/// (unix seconds) are its own; a missing bound leaves that side open. A later non-wake user message
/// ends the accepted request, including a revive or a model step-up; a wake note does not.
pub fn run_yield_data(
    text: &str,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> Option<serde_json::Value> {
    run_yield_recovery(text, start, settled_at).into_data()
}

/// The typed recovery state of one run, including the entry that cleared an accepted request.
/// The payload reader above keeps its original `Option` shape for existing callers.
pub fn run_yield_recovery(
    text: &str,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> YieldRecovery {
    let mut recovery = YieldRecovery::Missing;
    for line in text.lines() {
        let Ok(raw) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if !in_run(&raw, start, settled_at) {
            continue;
        }
        let boundary = raw.get("id").and_then(serde_json::Value::as_str).map(str::to_owned);
        let Some(SessionEntry::Message(message)) = parse_entry_line(line) else {
            continue;
        };
        match message.message {
            Message::ToolResult(result) if result.tool_name == super::YIELD_TOOL => {
                if result.is_error {
                    // A refusal that ended the child voids its earlier yield, as the live daemon's counts do.
                    let exhausted = result
                        .details
                        .as_ref()
                        .and_then(|details| details.get("yield"))
                        .and_then(|yielded| yielded.get("status"))
                        .and_then(serde_json::Value::as_str)
                        == Some("exhausted");
                    if exhausted && recovery.is_accepted() {
                        recovery.clear(boundary);
                    }
                } else {
                    recovery.accept(
                        result
                            .details
                            .as_ref()
                            .and_then(|details| details.get("data"))
                            .cloned(),
                    );
                }
            }
            Message::User(user)
                if recovery.is_accepted()
                    && !user_message_text(&user.content).starts_with(super::WAKE_OPENING) =>
            {
                // A new request, a revive, or a step-up nudge after an accepted yield means that
                // yield was cleared; a wake note alone does not end the hand-in.
                recovery.clear(boundary);
            }
            _ => {}
        }
    }
    recovery
}

/// Whether a transcript entry is stamped from `start` to `settled_at` (unix seconds). A missing
/// bound leaves that side open, and an entry with no readable stamp counts as inside.
pub fn in_run(entry: &serde_json::Value, start: Option<u64>, settled_at: Option<u64>) -> bool {
    in_run_stamp(entry["timestamp"].as_str().unwrap_or(""), start, settled_at)
}

/// Whether one entry timestamp belongs to the run's inclusive whole-second bounds. An unreadable
/// stamp stays inside, as it does for `in_run`.
pub(crate) fn in_run_stamp(stamp: &str, start: Option<u64>, settled_at: Option<u64>) -> bool {
    let at = chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .and_then(|stamp| u64::try_from(stamp.timestamp()).ok());
    !at.is_some_and(|at| {
        start.is_some_and(|start| at < start) || settled_at.is_some_and(|end| at > end)
    })
}

/// The `customType` of the entry written when a parent's message revives a reviewer that had settled
/// with a report: the one place a new review begins in a transcript. A verdict steer, a wake-up or a
/// resume writes none, so what they interrupted still counts.
pub const REVIEW_ROUND: &str = "frank:review-round";

/// `text` cut to its latest review, up to `settled_at` (unix seconds): the entries after the newest
/// `REVIEW_ROUND` entry. When they hold no verdict (`speaks_verdict`) and the whole text reads FAIL, the whole
/// text is read, so that FAIL stands; an earlier PASS never does.
pub fn round_transcript(text: &str, settled_at: Option<u64>) -> Cow<'_, str> {
    let bounded = match settled_at {
        None => Cow::Borrowed(text),
        Some(_) => Cow::Owned(lines_until(text, settled_at)),
    };
    let (mut entered, mut offset) = (None, 0);
    for line in bounded.split_inclusive('\n') {
        offset += line.len();
        if opens_round(line) {
            entered = Some(offset);
        }
    }
    let round = entered
        .filter(|&at| {
            speaks_verdict(&bounded[at..])
                || reviewer_verdict_of_transcript(&bounded).as_deref() != Some("VERDICT: FAIL")
        })
        .unwrap_or(0);
    match bounded {
        Cow::Borrowed(text) => Cow::Borrowed(&text[round..]),
        Cow::Owned(mut text) => Cow::Owned(text.split_off(round)),
    }
}

/// Whether the transcript line `line` is a `REVIEW_ROUND` entry.
fn opens_round(line: &str) -> bool {
    line.contains(REVIEW_ROUND)
        && serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|entry| entry["type"] == "custom" && entry["customType"] == REVIEW_ROUND)
}

/// How many new reviews were started in the reviewer transcript `text` after its first: its `REVIEW_ROUND` entries.
pub fn reopened_rounds(text: &str) -> usize {
    text.lines().filter(|line| opens_round(line)).count()
}

/// Whether `text` holds a verdict: an accepted yield with a correctness field, a verdict marker or a
/// P0/P1 finding, or a verdict line in the reviewer's own text.
fn speaks_verdict(text: &str) -> bool {
    !own_text_words(text).is_empty()
        || accepted_yield_datas(text).iter().map(reviewer_signals).any(|signals| {
            signals.correct_field
                || signals.incorrect_field
                || signals.final_line_pass
                || signals.final_line_blocked
                || signals.fail_marker
                || signals.findings_marker
                || signals.blocked_marker
                || signals.blocking_finding
        })
}

/// The words of every line-opening `VERDICT:` marker the reviewer wrote in its own reply text.
fn own_text_words(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["message"]["role"] == "assistant")
        .filter_map(|entry| {
            let blocks = entry["message"]["content"].as_array()?;
            Some(blocks.iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n"))
        })
        .flat_map(|body| verdict_prose_lines(&body).filter_map(opening_marker_word).collect::<Vec<_>>())
        .filter(|word| matches!(word.as_str(), "PASS" | "FAIL" | "CORRECT" | "INCORRECT" | "BLOCKED" | "FINDINGS"))
        .collect()
}

/// The entries of `text` stamped up to `settled_at`. A line that does not parse stays, so a torn record
/// still reads as torn.
fn lines_until(text: &str, settled_at: Option<u64>) -> String {
    let own: Vec<&str> = text
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .map_or(true, |entry| in_run(&entry, None, settled_at))
        })
        .collect();
    own.join("\n")
}

/// Whether `text` holds a torn record: a non-blank line that no longer parses as JSON. Ordinary
/// compaction keeps the original entries whole (docs/compaction.md), so an unparseable line is a
/// record cut in half, and an earlier yield past it cannot be trusted as the final word.
pub fn has_torn_record(text: &str) -> bool {
    text.lines().any(|line| {
        !line.trim().is_empty() && serde_json::from_str::<serde_json::Value>(line).is_err()
    })
}

/// (sha, word) after a line-opening `VERDICT:` marker (emphasis on either side skipped); the sha
/// names the head the word is on, when the line names one. `None` without an opening marker.
fn opening_marker_parts(line: &str) -> Option<(Option<String>, String)> {
    let stripped = line.trim().trim_matches(|c: char| c == '*' || c == '_');
    if !stripped.as_bytes().get(..MARKER.len())?.eq_ignore_ascii_case(MARKER) {
        return None;
    }
    let rest = stripped[MARKER.len()..].trim_start_matches(|c: char| c == '*' || c == '_' || c.is_whitespace());
    Some(verdict_parts_after_marker(rest))
}
/// The word of `opening_marker_parts`.
fn opening_marker_word(line: &str) -> Option<String> {
    opening_marker_parts(line).map(|parts| parts.1)
}

/// The verdict line of the transcript at `path`: `verdict_of_signals` over the signals of every
/// accepted yield of its latest review (`round_transcript`, oldest first). A FAIL line in the reviewer's own reply
/// is FAIL. No accepted yield: the pre-yield fallback, the
/// ending verdict line (see `ends_with_verdict`). A torn record
/// (an unparseable line) gives `None`, never an
/// earlier PASS.
pub fn reviewer_verdict_line(path: &Path) -> Option<String> {
    reviewer_verdict_line_at(path, None)
}

/// `reviewer_verdict_line` as it stood at `settled_at` (unix seconds): a settled lane does not take what a
/// later revival wrote into the same transcript.
pub fn reviewer_verdict_line_at(path: &Path, settled_at: Option<u64>) -> Option<String> {
    let text = transcript_text(path)?;
    reviewer_verdict_of_transcript(&round_transcript(&text, settled_at))
}

fn transcript_text(path: &Path) -> Option<String> {
    // Resolve `.jsonl.zst` first, as report_of does, so a compressed transcript decodes here too.
    let resolved = crate::session::store_caps::resolve_transcript(path).unwrap_or_else(|| path.to_path_buf());
    // Queued writer lines must land before a direct byte read, or the verdict can miss them.
    crate::session::store::flush_transcript_writer();
    let bytes = crate::session::store_caps::read_transcript(&resolved).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The sha the verdict `reviewer_verdict_of_transcript` reduces `text` to names, when its marker
/// line named one: the final accepted yield's last opening-marker line on the accepted-yield path,
/// else the ending line on the fallback. A torn record gives `None`, as there it gives no verdict.
pub fn reviewer_verdict_sha_of_transcript(text: &str) -> Option<String> {
    if has_torn_record(text) {
        return None;
    }
    let datas = accepted_yield_datas(text);
    if !datas.is_empty() {
        let last = datas.last()?;
        let texts: Vec<String> = ["explanation", "report"].iter().filter_map(|k| yield_text(&last[*k])).collect();
        // The sha of the marker line the signals read as final (the last one), only when it gives
        // a verdict word there: a marker line with no verdict word produces no signal to bind.
        return texts.iter().flat_map(|t| verdict_prose_lines(t)).filter_map(opening_marker_parts).filter(|p| !p.1.is_empty()).last().and_then(|p| p.0);
    }
    let body = text.lines().rev().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok()).find(|line| line["message"]["role"] == "assistant")?["message"]["content"].as_array()?.iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n");
    verdict_line(&body).and_then(verdict_line_sha)
}
/// The sha of `reviewer_verdict_line` at `path`; `None` when unreadable or its verdict names none.
pub fn transcript_verdict_sha(path: &Path) -> Option<String> {
    let text = transcript_text(path)?;
    reviewer_verdict_sha_of_transcript(&round_transcript(&text, None))
}

/// `reviewer_verdict_line` over transcript text already in hand.
pub fn reviewer_verdict_of_transcript(text: &str) -> Option<String> {
    if has_torn_record(text) {
        return None;
    }
    // A FAIL the reviewer wrote in its own reply stands, whatever a yield or a later line says.
    if own_text_words(text).iter().any(|word| word == "FAIL" || word == "INCORRECT") {
        return Some("VERDICT: FAIL".to_owned());
    }
    let datas = accepted_yield_datas(text);
    if !datas.is_empty() {
        let signals: Vec<ReviewerSignals> =
            datas.iter().map(reviewer_signals).collect();
        return verdict_of_signals(&signals).map(|word| format!("VERDICT: {word}"));
    }
    let lines = || {
        text.lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
    };
    // Scanned directly, not through `report_of` (which gives up at a yield with neither report nor text).
    let reply = lines().find(|line| line["message"]["role"] == "assistant")?;
    let body = reply["message"]["content"]
        .as_array()?
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    ending_verdict_line(&body)
}

/// The verdict word the landing gate (`tools/review-ready.py verdict_of`) reads from a recorded
/// `verdict_line`: its last `verdict:` marker under Python `re.I` — which also matches the Unicode
/// dotted capital İ — the first Rust-whitespace-delimited token after it, edges trimmed of
/// non-alphanumeric ends. FAIL, FINDINGS and BLOCKED read fail-closed (any trimmed token that is that word);
/// PASS reads only when everything stripped was ASCII punctuation, a control or a variation selector,
/// so no spelling the daemon wrote is invented as PASS, and none it wrote is missed as PASS either.
/// The archive's below-revision clear uses this, not `verdict_word`, whose ASCII-only marker misses
/// a `VERDİCT:` the frozen gate counts. Mirrors `verdict_of` token for token; keep them together.
pub fn verdict_of_recorded(text: &str) -> Option<String> {
    // Python `re.I` folds a char by `str.lower` equality plus its special cases (İ and ı both
    // match i, ſ matches s): fold each char to its lowercase, then treat U+0130/U+0131 as i.
    let fold = |c: char| -> char {
        match c {
            '\u{130}' | '\u{131}' => 'i',
            _ => c.to_lowercase().next().unwrap_or(c),
        }
    };
    let lower: Vec<char> = text.chars().map(fold).collect();
    let marker: Vec<char> = "verdict:".chars().collect();
    let mut at: Option<usize> = None;
    let mut start = 0;
    while start + marker.len() <= lower.len() {
        if lower[start..start + marker.len()] == marker[..] {
            at = Some(start);
        }
        start += 1;
    }
    let at = at?;
    let rest: String = text.chars().skip(at + marker.len()).take_while(|c| *c != '\n').collect();
    let mut tok = String::new();
    for c in rest.chars() {
        if c.is_whitespace() {
            if !tok.is_empty() {
                break;
            }
            continue;
        }
        tok.push(c);
    }
    if tok.is_empty() {
        return None;
    }
    let word = tok.trim_matches(|c: char| "*_~`#()[]{}\"'.,:;!?-<>/\\".contains(c));
    let upper = word.to_uppercase();
    if ["PASS", "FAIL", "FINDINGS", "BLOCKED"].contains(&upper.as_str()) {
        return Some(upper);
    }
    let trimmed = tok.trim_matches(|c: char| !c.is_alphanumeric());
    let word = trimmed.to_uppercase();
    if word == "FAIL" || word == "FINDINGS" || word == "BLOCKED" {
        return Some(word);
    }
    if word == "PASS" {
        // Everything outside the trimmed core must be ASCII punctuation, a control, or a variation
        // selector — the gate's own condition, on the token's leading and trailing runs.
        let lead_end = tok.find(trimmed).unwrap_or(0);
        let trail_start = lead_end + trimmed.len();
        let ok = |c: char| {
            c < '\u{20}'
                || "*_~`#()[]{}\"'.,:;!?-<>/\\".contains(c)
                || ('\u{FE00}'..='\u{FE0F}').contains(&c)
                || ('\u{E0100}'..='\u{E01EF}').contains(&c)
        };
        if tok[..lead_end].chars().all(ok) && tok[trail_start..].chars().all(ok) {
            return Some("PASS".to_owned());
        }
    }
    None
}

/// The verdict word of the lane whose transcript is at `path`: `verdict_word` of
/// `reviewer_verdict_line`. `None` when the transcript cannot be read or holds no verdict line.
pub fn transcript_verdict_word(path: &Path) -> Option<String> {
    reviewer_verdict_line(path).and_then(|line| verdict_word(&line))
}
