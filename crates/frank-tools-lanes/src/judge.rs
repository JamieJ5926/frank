//! The acceptance judge: scores a report against its brief's `# Acceptance` bullets. `frank judge`
//! prints the verdicts; the settle judge records them as flag rows. The lexical check is code and
//! only chooses the question: a bullet whose command the report quotes with its output gets the
//! Decision question over the report excerpt around the quote, every other bullet gets the section
//! question over the whole report. A bullet passes when the judge's p_yes reaches
//! `judge.threshold`. Nothing here blocks or changes a lane.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use frank_ai::cache::{CacheOptions, CacheRetention};
use frank_ai::catalog::ModelRow;
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_ai::stream::{StreamOptions, ThinkingBudgets, stream};
use frank_judge::{Answer, Judge, Question};
use frank_types::{
    AssistantContent, Context as Prompt, Ledger, Message, Purpose, StopReason, ThinkingLevel,
    UserMessage, UserMessageContent,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// The bullet lines under the brief's `# Acceptance` heading, up to the next `#` heading, with the
/// bullet marker (`- `, `* ` or `N. `) stripped. Other lines in the section are not acceptance lines.
pub fn parse_acceptance(brief: &str) -> Vec<String> {
    let mut in_section = false;
    let mut in_fence = false;
    let mut lines = Vec::new();
    for line in brief.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }
        if line.starts_with('#') && !in_fence {
            in_section = trimmed == "# Acceptance";
            continue;
        }
        if !in_section {
            continue;
        }
        let bullet = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| numbered(trimmed));
        if let Some(text) = bullet.map(str::trim).filter(|text| !text.is_empty()) {
            lines.push(text.to_owned());
        }
    }
    lines
}

/// The text after an `N. ` marker, or `None` when the line does not start with one.
fn numbered(line: &str) -> Option<&str> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    (digits > 0)
        .then(|| line[digits..].strip_prefix(". "))
        .flatten()
}

/// The question for one acceptance line whose command the lexical check found in the report: the
/// judge reads the excerpt around the quote. Its id is `a1`, the only question each judge call asks.
fn question(line: &str) -> Question {
    Question::Noul {
        id: question_id(),
        text: format!("Does the quoted output satisfy this acceptance line? Line: {line}"),
    }
}

/// The question for one acceptance line the lexical check did not find: the judge reads the whole
/// report and asks for evidence, not a claim.
fn section_question(line: &str) -> Question {
    Question::Noul {
        id: question_id(),
        text: format!(
            "Does this report quote evidence (a command with its output or result) that shows this line's outcome as satisfied, not just a claim that it is? Line: {line}"
        ),
    }
}

fn question_id() -> String {
    "a1".to_owned()
}

/// The texts an acceptance line quotes: every non-empty backticked span in order, else its first
/// double-quoted span.
fn anchors(line: &str) -> Vec<&str> {
    let spans = |delim: char| -> Vec<&str> {
        let parts: Vec<&str> = line.split(delim).collect();
        parts
            .iter()
            .enumerate()
            .filter(|(index, text)| index % 2 == 1 && index + 1 < parts.len() && !text.is_empty())
            .map(|(_, text)| *text)
            .collect()
    };
    let ticked = spans('`');
    if ticked.is_empty() {
        spans('"').into_iter().take(1).collect()
    } else {
        ticked
    }
}

/// Whether `text` shows output: the whole word `output`, or the whole word `exit` followed by
/// optional spaces, an optional `code` or `status`, an optional `=` or `:`, and a digit.
fn has_marker(text: &str) -> bool {
    let text = text.to_lowercase();
    let whole = |at: usize, len: usize| {
        let bounded = |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        bounded(text[..at].chars().next_back()) && bounded(text[at + len..].chars().next())
    };
    text.match_indices("output")
        .any(|(at, word)| whole(at, word.len()))
        || text
            .match_indices("exit")
            .any(|(at, word)| whole(at, word.len()) && exit_code_follows(&text[at + word.len()..]))
}

/// Whether the text after the word `exit` gives its status: `code` or `status` may come first,
/// then an optional `=` or `:`, then a digit.
fn exit_code_follows(rest: &str) -> bool {
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = ["code", "status"]
        .iter()
        .find_map(|word| {
            rest.strip_prefix(word)
                .filter(|after| !after.starts_with(char::is_alphanumeric))
        })
        .unwrap_or(rest)
        .trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix(['=', ':']).unwrap_or(rest);
    rest.trim_start_matches([' ', '\t'])
        .starts_with(|c: char| c.is_ascii_digit())
}

/// Whether the report shows output after `end`. Inside a fenced block the output must come before
/// the block's closing fence; elsewhere it must lie on the candidate's line or the next two,
/// stopping at a line that starts with a fence. Only the first `max_chars` characters count.
fn marker_after(report: &str, end: usize, max_chars: usize) -> bool {
    let in_fence = report[..end]
        .lines()
        .filter(|line| line.trim().starts_with("```"))
        .count()
        % 2
        == 1;
    let mut stop = end;
    for (index, line) in report[end..].split_inclusive('\n').enumerate() {
        if line.trim_start().starts_with("```") || (!in_fence && index > 2) {
            break;
        }
        stop += line.len();
    }
    let window: String = report[end..stop].chars().take(max_chars).collect();
    has_marker(&window)
}

/// The byte range of the report text that matches the line's command and shows its output, or
/// `None`. The first anchor (see `anchors`) that matches wins. An anchor matches verbatim when it
/// occurs in the report with output after it. Otherwise a report candidate (a backticked span, a
/// line in a fenced block, or a `$ ` line) matches when it has every flag token of the anchor, at
/// least `coverage` of its other tokens, and output after it.
pub fn lexical_match(
    line: &str,
    report: &str,
    max_chars: usize,
    coverage: f32,
) -> Option<(usize, usize)> {
    anchors(line)
        .into_iter()
        .find_map(|anchor| match_anchor(anchor, report, max_chars, coverage))
}

fn match_anchor(
    anchor: &str,
    report: &str,
    max_chars: usize,
    coverage: f32,
) -> Option<(usize, usize)> {
    if let Some(at) = report.find(anchor)
        && marker_after(report, at + anchor.len(), max_chars)
    {
        return Some((at, at + anchor.len()));
    }
    let want = normalise(anchor);
    if want.is_empty() {
        return None;
    }
    let (flags, plain): (Vec<&str>, Vec<&str>) =
        want.into_iter().partition(|token| token.starts_with('-'));
    candidates(report)
        .into_iter()
        .find_map(|(text, start, end)| {
            let got = normalise(text);
            let flags_ok = flags.iter().all(|flag| got.contains(flag));
            let shared = plain.iter().filter(|token| got.contains(*token)).count();
            let covered = plain.is_empty() || shared as f32 / plain.len() as f32 >= coverage;
            (flags_ok && covered && marker_after(report, end, max_chars)).then_some((start, end))
        })
}

/// The report's candidate command texts, each with the byte offsets where it starts and ends in
/// `report`: every backticked span, every line inside a fenced code block, and every `$ ` line.
fn candidates(report: &str) -> Vec<(&str, usize, usize)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut offset = 0;
    for line in report.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let body = line.trim_end_matches(['\n', '\r']);
        let trimmed = body.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push((body, start, start + body.len()));
            continue;
        }
        if trimmed.starts_with("$ ") {
            let at = start + (body.len() - body.trim_start().len());
            out.push((trimmed, at, start + body.len()));
        }
        let mut from = 0;
        while let Some(open) = body[from..].find('`') {
            let text_start = from + open + 1;
            let Some(len) = body[text_start..].find('`') else {
                break;
            };
            let text_end = text_start + len;
            out.push((
                &body[text_start..text_end],
                start + text_start,
                start + text_end,
            ));
            from = text_end + 1;
        }
    }
    out
}

/// The normalised tokens of a command text: a leading `cd <path> &&` dropped, the list cut at the
/// first pipe or chain token, `env` and `NAME=value` assignments dropped, paths reduced to their
/// basename, surrounding quotes and trailing punctuation stripped, and placeholders dropped.
fn normalise(text: &str) -> HashSet<&str> {
    let mut tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() >= 3 && tokens[0] == "cd" && tokens[2] == "&&" {
        tokens.drain(..3);
    }
    let cut = tokens
        .iter()
        .position(|t| {
            matches!(*t, "|" | "&&" | ";" | "2>&1") || t.starts_with('|') || t.starts_with('>')
        })
        .unwrap_or(tokens.len());
    tokens[..cut]
        .iter()
        .filter(|t| **t != "env" && !is_assignment(t))
        .filter_map(|t| {
            let base = t.rsplit('/').next().unwrap_or(t);
            let token = base
                .trim_matches(|c| matches!(c, '`' | '"' | '\''))
                .trim_end_matches([':', ',', '.', ')']);
            let placeholder = token.is_empty()
                || token.starts_with('$')
                || (token.starts_with('<') && token.ends_with('>'))
                || token == "...";
            (!placeholder).then_some(token)
        })
        .collect()
}

/// Whether a token is a shell assignment, `NAME=value`.
fn is_assignment(token: &str) -> bool {
    token.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The report text around a lexically matched span `(at, end)`: `max_chars / 2` characters before
/// it and `max_chars` after it, the same window `has_marker` searches for the output.
fn excerpt(report: &str, (at, end): (usize, usize), max_chars: usize) -> String {
    let before = report[..at].chars().count();
    let start = before.saturating_sub(max_chars / 2);
    let stop = report[..end].chars().count() + max_chars;
    report.chars().skip(start).take(stop - start).collect()
}

/// One acceptance line's verdict. `lexical` records the question the line got: true when the
/// lexical check found its command with output, so the judge read the excerpt around it. It does
/// not decide the pass: a line passes when `p_yes` reaches the threshold.
pub struct Verdict {
    pub line: String,
    pub p_yes: f32,
    pub lexical: bool,
}

impl Verdict {
    pub fn pass(&self, threshold: f32) -> bool {
        self.p_yes >= threshold
    }
}

/// An acceptance line whose judge call errored. It has no verdict and counts as neither pass nor
/// fail.
pub struct Unjudged {
    pub line: String,
    pub error: String,
}

/// Pairs an acceptance line with the judge's answer to its question. A missing answer is an error.
fn verdict(line: &str, lexical: bool, answers: &[Answer]) -> Result<Verdict> {
    let id = question_id();
    let p_yes = answers
        .iter()
        .find_map(|answer| match answer {
            Answer::Noul {
                id: answered,
                p_yes,
            } if *answered == id => Some(*p_yes),
            _ => None,
        })
        .with_context(|| format!("the judge gave no answer for {id}"))?;
    Ok(Verdict {
        line: line.to_owned(),
        p_yes,
        lexical,
    })
}

/// The system prompt of the yield report check: one yes/no question about the report, one JSON object.
const CHECK_SYSTEM: &str = "You answer one yes/no question about a lane's report. Reply with a JSON object only: {\"p\": <probability from 0 to 1 that the answer is yes>}. No prose, no code fences.";

/// The catalog row `judge.checkModel` names, which the yield report check asks. One streamed call
/// per question.
pub struct CatalogCheck {
    pub row: ModelRow,
    pub timeout: Duration,
    /// Masks the question and state before they are sent to the judge model, or `None` when
    /// secret masking is off.
    pub secrets: Option<frank_agent::secrets::Secrets>,
}

impl Judge for CatalogCheck {
    fn judge(&self, state: &str, questions: &[Question]) -> Result<Vec<Answer>> {
        questions
            .iter()
            .map(|question| {
                let Question::Noul { id, text } = question else {
                    bail!("the report check asks only yes/no questions");
                };
                Ok(Answer::Noul {
                    id: id.clone(),
                    p_yes: self.ask(state, text)?,
                })
            })
            .collect()
    }
}

impl CatalogCheck {
    /// Runs one question on a thread of its own, with a runtime built there, so the sync trait
    /// works whether or not the caller is inside a Tokio runtime.
    fn ask(&self, state: &str, question: &str) -> Result<f32> {
        std::thread::scope(|scope| {
            scope
                .spawn(move || -> Result<f32> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("build the report check runtime")?;
                    runtime.block_on(self.ask_async(state, question))
                })
                .join()
                .unwrap_or_else(|_| bail!("the report check thread panicked"))
        })
    }

    async fn ask_async(&self, state: &str, question: &str) -> Result<f32> {
        let masked_state;
        let masked_question;
        let (state, question) = match &self.secrets {
            Some(secrets) => {
                masked_state = secrets.obfuscate(state);
                masked_question = secrets.obfuscate(question);
                (masked_state.as_str(), masked_question.as_str())
            }
            None => (state, question),
        };
        let context = Prompt {
            system_prompt: Some(CHECK_SYSTEM.to_owned()),
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text(format!(
                    "Question: {question}\n\nState:\n{state}"
                )),
                timestamp: frank_types::now_ms(),
            })],
            tools: None,
            ..Default::default()
        };
        let mut calls = Vec::new();
        let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
        let key = self.row.model.key();
        let options = StreamOptions {
            cache: CacheOptions {
                retention: Some(CacheRetention::None),
                message_window: 0,
            },
            // The timeout below bounds the call; the idle deadline is off.
            idle: IdleTimeout::from_millis(0),
            // The httpStreamEventMaxBytes default: this constructor takes no settings to read it from.
            stream_event_max_bytes: 16_777_216,
            thinking: ThinkingBudgets::default(),
            json_object: true,
            fast_mode: false,
        };
        let reply = tokio::time::timeout(
            self.timeout,
            stream(
                Endpoint {
                    row: &self.row,
                    account: None,
                },
                options,
                &context,
                ThinkingLevel::Off,
                &CancellationToken::new(),
                &mut ledger,
                &mut |_| {},
            ),
        )
        .await
        .with_context(|| format!("report check on {key} took longer than the configured timeout"))?
        .map_err(|error| anyhow!("report check on {key}: {error}"))?;
        match reply.stop_reason {
            StopReason::Error | StopReason::Aborted => bail!(
                "report check on {key}: {}",
                reply.error_message.as_deref().unwrap_or("Unknown error")
            ),
            StopReason::Length => bail!("report check on {key}: generation hit the token cap"),
            _ => {}
        }
        let text = reply
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        parse_p(&text).with_context(|| format!("report check on {key} did not answer with a p"))
    }
}

/// The `p` of a reply's JSON object, clamped to 0 through 1.
fn parse_p(reply: &str) -> Result<f32> {
    let start = reply.find('{').context("no JSON object in the reply")?;
    let end = reply
        .rfind('}')
        .filter(|end| *end > start)
        .context("no closing `}` in the reply")?;
    let parsed: Value = serde_json::from_str(&reply[start..=end])?;
    let p = parsed
        .get("p")
        .and_then(Value::as_f64)
        .context("the reply has no numeric `p`")?;
    Ok(p.clamp(0.0, 1.0) as f32)
}

/// One judge call per line: the excerpt question when the lexical check found the command, the
/// section question over the whole report when it did not. A line whose call errors is returned
/// as unjudged; the other lines still score.
pub fn score_lines(
    judge: &dyn Judge,
    lines: &[String],
    report: &str,
    max_chars: usize,
    lexical_coverage: f32,
) -> (Vec<Verdict>, Vec<Unjudged>) {
    let mut verdicts = Vec::new();
    let mut unjudged = Vec::new();
    for line in lines {
        match judge_line(judge, line, report, max_chars, lexical_coverage) {
            Ok(verdict) => verdicts.push(verdict),
            Err(error) => unjudged.push(Unjudged {
                line: line.clone(),
                error: format!("{error:#}"),
            }),
        }
    }
    (verdicts, unjudged)
}

fn judge_line(
    judge: &dyn Judge,
    line: &str,
    report: &str,
    max_chars: usize,
    lexical_coverage: f32,
) -> Result<Verdict> {
    let matched = lexical_match(line, report, max_chars, lexical_coverage);
    let lexical = matched.is_some();
    let answers = match matched {
        Some(span) => judge.judge(&excerpt(report, span, max_chars), &[question(line)])?,
        None => judge.judge(report, &[section_question(line)])?,
    };
    verdict(line, lexical, &answers)
}

/// The last `max_chars` characters of `report`, and whether the front was cut off.
pub fn cut_from_front(report: &str, max_chars: usize) -> (&str, bool) {
    let count = report.chars().count();
    if count <= max_chars {
        return (report, false);
    }
    let start = report
        .char_indices()
        .nth(count - max_chars)
        .map_or(report.len(), |(index, _)| index);
    (&report[start..], true)
}

