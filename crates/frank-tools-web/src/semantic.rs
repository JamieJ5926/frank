//! The `find` tool's semantic pass: a plain-language `query` becomes keywords, the keywords rank
//! every file by a lexical pre-filter, the strongest files are cut into line ranges, and one cheap
//! model call scores each range against the query. The result is ranked `path:start-end` ranges.
//!
//! Carried from the earlier tree at cd5a1377ec8. Its lexical keyword, window and sketch helpers come
//! from an upstream donor (the licence attribution is in docs/credits.md), cut to one judgment wave:
//! the separate filename-ranking and full-passage verification waves are not carried.
//!
//! It also owns the `decision_calls` row of a decision model call: `call_row` and `mask_question`
//! build it for `frank-runtime`'s `DecisionBackend` and for `RecordedJudge`, which records the
//! direct decision-judge calls.
//!
//! Source: crates/frank-runtime/src/runtime/decision_backend.rs (`mask_question`, `question_of`,
//! `probability_of` and `label_of`, moved here).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use frank_ai::catalog::{self, ModelRow};
use frank_ai::provider::Endpoint;
use frank_ai::stream::{StreamOptions, stream};
use frank_archive::session_archive::{
    decision_calls::{self, DecisionCallRecord, DecisionWriter},
};
use frank_judge::{Answer, Judge as _, Question};
use frank_types::{
    AssistantContent, Context, Ledger, Message, Purpose, StopReason, ThinkingLevel, UserMessage,
    UserMessageContent,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use frank_archive::accounts;
use frank_judge::Mask;
use frank_settings::judge::{JudgeSettings, decision_judge};
use frank_settings::tool_tuning::FindToolSettings;

/// The most keyword-dense lines one sketch carries, and the width of a sketched line.
const SKETCH_LINES: usize = 8;
const SKETCH_WIDTH: usize = 200;
const READ_CHUNK_BYTES: usize = 65536;

const JUDGE_SYSTEM: &str = "You score code passages against a plain-language search query. Reply with a JSON array only, one object per candidate: {\"i\": <candidate number>, \"p\": <probability from 0 to 1 that the passage is part of what the query describes>}. Include every candidate. No prose, no code fences.";

/// Words a query carries that say nothing about the code.
const STOPWORDS: &[&str] = &[
    "am",
    "an",
    "as",
    "at",
    "be",
    "by",
    "do",
    "he",
    "if",
    "in",
    "is",
    "it",
    "me",
    "my",
    "no",
    "of",
    "on",
    "or",
    "so",
    "to",
    "up",
    "us",
    "we",
    "the",
    "and",
    "for",
    "are",
    "but",
    "not",
    "you",
    "all",
    "any",
    "can",
    "had",
    "has",
    "have",
    "her",
    "his",
    "how",
    "its",
    "may",
    "our",
    "out",
    "own",
    "she",
    "too",
    "use",
    "was",
    "way",
    "who",
    "why",
    "will",
    "with",
    "what",
    "when",
    "where",
    "which",
    "this",
    "that",
    "these",
    "those",
    "from",
    "into",
    "over",
    "under",
    "then",
    "than",
    "them",
    "they",
    "there",
    "here",
    "does",
    "doing",
    "done",
    "should",
    "would",
    "could",
    "about",
    "after",
    "before",
    "while",
    "code",
    "file",
    "files",
    "find",
    "located",
    "location",
    "implement",
    "implements",
    "implemented",
    "implementation",
    "handle",
    "handles",
    "handled",
    "used",
    "using",
    "make",
    "makes",
    "thing",
    "things",
    "part",
    "parts",
];

/// What a semantic `query` needs to open its judge. `find.judgeModel` names a catalog row; an empty
/// one selects the decision judge that `[judge]` configures.
pub struct JudgeModel<'a> {
    settings: &'a FindToolSettings,
    agent_dir: &'a Path,
    archive_path: Option<&'a str>,
    options: StreamOptions,
    disabled: &'a [String],
    judge: &'a JudgeSettings,
    credentials: &'a JudgeSettings,
    mask: Option<&'a Mask>,
}

impl<'a> JudgeModel<'a> {
    pub fn new(
        settings: &'a FindToolSettings,
        agent_dir: &'a Path,
        archive_path: Option<&'a str>,
        options: StreamOptions,
        disabled: &'a [String],
        judge: &'a JudgeSettings,
        credentials: &'a JudgeSettings,
        mask: Option<&'a Mask>,
    ) -> Self {
        Self {
            settings,
            agent_dir,
            archive_path,
            options,
            disabled,
            judge,
            credentials,
            mask,
        }
    }
}

/// The resolved judge a semantic `query` runs through.
pub struct Judge {
    backend: Backend,
    threshold: f64,
    candidate_files: usize,
    ranges_per_file: usize,
    max_file_bytes: usize,
    max_rank_bytes: usize,
    window_lines: usize,
    read_concurrency: usize,
    max_state_chars: usize,
}

enum Backend {
    Catalog(Box<CatalogJudge>),
    /// The decision judge is built inside each query's blocking call, not when the tool surface is built,
    /// so a `find` that never runs a query never reads the key.
    Decision(Box<DecisionSource>),
}

/// What the decision judge is built from: `[judge]` and its credentials, the HTTP timeout, and
/// the mask that scrubs the state and questions before they are sent; and the agent directory
/// whose archive records the call.
#[derive(Clone)]
struct DecisionSource {
    agent_dir: PathBuf,
    archive_path: Option<String>,
    judge: JudgeSettings,
    credentials: JudgeSettings,
    http_timeout: Duration,
    mask: Option<Mask>,
}

/// A catalog row as the judge: one streamed call per search.
struct CatalogJudge {
    row: ModelRow,
    options: StreamOptions,
    timeout: Duration,
    mask: Option<Mask>,
}

impl Judge {
    pub fn open(model: &JudgeModel<'_>) -> Result<Self> {
        let settings = model.settings;
        let timeout = Duration::from_secs(settings.timeout_secs.max(1));
        let backend = if settings.judge_model.is_empty() {
            Backend::Decision(Box::new(DecisionSource {
                agent_dir: model.agent_dir.to_path_buf(),
                archive_path: model.archive_path.map(str::to_owned),
                judge: model.judge.clone(),
                credentials: model.credentials.clone(),
                http_timeout: timeout,
                mask: model.mask.cloned(),
            }))
        } else {
            let row =
                catalog::find(&settings.judge_model, model.agent_dir).context("find.judgeModel")?;
            accounts::refuse_if_off(&row, model.disabled)?;
            if row.credential_command.is_empty() {
                bail!(
                    "find.judgeModel '{}' draws its key from accounts; the judge needs a catalog row with its own credentialCommand",
                    settings.judge_model
                );
            }
            Backend::Catalog(Box::new(CatalogJudge {
                row,
                options: model.options,
                timeout,
                mask: model.mask.cloned(),
            }))
        };
        Ok(Self {
            backend,
            threshold: settings.threshold,
            candidate_files: settings.candidate_files.max(1),
            ranges_per_file: settings.ranges_per_file.max(1),
            max_file_bytes: settings.max_file_bytes,
            max_rank_bytes: settings.max_rank_bytes.max(1),
            window_lines: settings.window_lines,
            read_concurrency: settings.read_concurrency.max(1),
            max_state_chars: model.judge.max_state_chars,
        })
    }

    /// The ranked ranges `query` names in the workspace. The pre-filter looks for the query's own
    /// keywords and `extra`, the caller's identifiers.
    pub async fn search(
        &self,
        query: &str,
        extra: &[String],
        files: Vec<(String, std::path::PathBuf)>,
        cancel: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<String> {
        let keywords = keywords(query, extra);
        let (ranked, report) = rank_files(
            files,
            &keywords,
            self.max_file_bytes,
            self.max_rank_bytes,
            self.read_concurrency,
            deadline,
            cancel,
        )
        .await?;
        let partial = match report.cut {
            Some(RankCut::Bytes) => format!(
                "\npartial: scanned {} files / {} bytes in {} ms (find.maxRankBytes reached), so semantic ranking covers only the files read so far",
                report.scanned_files,
                report.scanned_bytes,
                report.elapsed.as_millis()
            ),
            Some(RankCut::Deadline) => format!(
                "\npartial: scanned {} files / {} bytes in {} ms (tools.walkDeadlineSecs reached), so semantic ranking covers only the files read so far",
                report.scanned_files,
                report.scanned_bytes,
                report.elapsed.as_millis()
            ),
            None => String::new(),
        };
        if ranked.is_empty() {
            return Ok(format!(
                "no hits for {query:?} (threshold {:.2}){partial}",
                self.threshold
            ));
        }
        let (limit, ranges, lines) = (
            self.candidate_files,
            self.ranges_per_file,
            self.window_lines,
        );
        // Cutting windows lowercases every line of the kept files, so it runs off the async threads.
        let candidates = tokio::task::spawn_blocking(move || {
            ranked
                .iter()
                .take(limit)
                .flat_map(|file| windows(file, &keywords, ranges, lines))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| anyhow!("find window task failed: {error}"))?;
        if candidates.is_empty() {
            return Ok(format!(
                "no hits for {query:?} (threshold {:.2}){partial}",
                self.threshold
            ));
        }
        let hits: Vec<Hit> = match &self.backend {
            Backend::Catalog(catalog) => {
                let scores = catalog.judge(query, &candidates, cancel).await?;
                candidates
                    .iter()
                    .zip(scores)
                    .filter(|(_, score)| *score >= self.threshold)
                    .map(|(candidate, score)| Hit {
                        candidate: candidate.clone(),
                        score,
                    })
                    .collect()
            }
            Backend::Decision(source) => {
                self.judge_decision(source, query, &candidates, cancel)
                    .await?
            }
        };
        Ok(format!("{}{partial}", render(query, self.threshold, &hits)))
    }

    /// The decision judge scores the candidates that fit `[judge] maxStateChars`, best lexical score
    /// first. A candidate that does not fit is dropped with every lower-ranked one behind it, so the
    /// state is never cut mid-sketch and a long state never fails the call.
    async fn judge_decision(
        &self,
        source: &DecisionSource,
        query: &str,
        candidates: &[Candidate],
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        let mut ordered: Vec<&Candidate> = candidates.iter().collect();
        ordered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut state = String::new();
        let mut kept: Vec<(usize, &Candidate)> = Vec::new();
        for (index, candidate) in ordered.into_iter().enumerate() {
            let number = index + 1;
            let block = state_block(number, candidate);
            if state.chars().count() + block.chars().count() > self.max_state_chars {
                break;
            }
            state.push_str(&block);
            kept.push((number, candidate));
        }
        if kept.is_empty() {
            return Ok(Vec::new());
        }
        let questions: Vec<Question> = kept
            .iter()
            .map(|(number, _)| Question::Noul {
                id: format!("s{number}"),
                text: format!("Does sketch [{number}] show code that implements: {query}?"),
            })
            .collect();
        // The HTTP transport blocks, so the call runs off the async threads.
        let source = source.clone();
        let call = tokio::task::spawn_blocking(move || {
            let jev = decision_judge(
                &source.judge,
                &source.credentials,
                source.http_timeout,
                source.mask.clone(),
            )?;
            RecordedJudge {
                agent_dir: &source.agent_dir,
                archive_path: source.archive_path.as_deref(),
                model: &source.judge.model,
                mask: source.mask.as_ref(),
                judge: &jev,
            }
            .judge(&state, &questions)
        });
        tokio::pin!(call);
        let answers = tokio::select! {
            biased;
            joined = &mut call => joined.map_err(|error| anyhow!("find judge task failed: {error}"))??,
            () = cancel.cancelled() => bail!("find cancelled"),
        };
        let mut hits = Vec::new();
        for answer in answers {
            let Answer::Noul { id, p_yes } = answer else {
                continue;
            };
            let Some((_, candidate)) = kept.iter().find(|(number, _)| format!("s{number}") == id)
            else {
                continue;
            };
            let score = f64::from(p_yes);
            if score >= self.threshold {
                hits.push(Hit {
                    candidate: Candidate::clone(candidate),
                    score,
                });
            }
        }
        Ok(hits)
    }
}

impl CatalogJudge {
    /// One judgment call over every candidate sketch. A reply the parser cannot read is an error:
    /// a silently empty ranking would read as "nothing matches".
    async fn judge(
        &self,
        query: &str,
        candidates: &[Candidate],
        cancel: &CancellationToken,
    ) -> Result<Vec<f64>> {
        let raw_prompt = prompt(query, candidates);
        let prompt_text = match &self.mask {
            Some(mask) => mask(&raw_prompt),
            None => raw_prompt,
        };
        let context = Context {
            system_prompt: Some(JUDGE_SYSTEM.to_owned()),
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text(prompt_text),
                timestamp: frank_types::now_ms(),
            })],
            tools: None,
            ..Default::default()
        };
        let mut calls = Vec::new();
        let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
        let key = self.row.model.key();
        let reply = tokio::time::timeout(
            self.timeout,
            stream(
                Endpoint {
                    row: &self.row,
                    account: None,
                },
                self.options,
                &context,
                ThinkingLevel::Off,
                cancel,
                &mut ledger,
                &mut |_| {},
            ),
        )
        .await
        .with_context(|| format!("find judge on {key} took longer than the configured timeout"))?
        .map_err(|error| anyhow!("find judge on {key}: {error}"))?;
        match reply.stop_reason {
            StopReason::Error | StopReason::Aborted => bail!(
                "find judge on {key}: {}",
                reply.error_message.as_deref().unwrap_or("Unknown error")
            ),
            StopReason::Length => bail!("find judge on {key}: generation hit the token cap"),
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
        parse_scores(&text, candidates.len())
            .with_context(|| format!("find judge on {key} did not answer with scores"))
    }
}

/// What a `decision_calls` row says about one call's input and answer.
pub struct CallRow {
    pub question: String,
    pub excerpt: String,
    /// `None` when the call failed.
    pub label: Option<String>,
    pub probability: Option<f64>,
}

/// The row of one call. `state` and `questions` must already be masked; `answers` is `None` when
/// the call failed.
pub fn call_row(state: &str, questions: &[Question], answers: Option<&[Answer]>) -> CallRow {
    CallRow {
        question: question_of(questions),
        excerpt: decision_calls::excerpt(state),
        label: answers.map(|answers| label_of(questions, answers)),
        probability: answers.and_then(probability_of),
    }
}

/// One question with its text, options and criteria masked, so the judge never reads a secret
/// in any of them. Option and criteria order is unchanged, so an answer's index still names the
/// caller's original option; the archive label is taken from the masked questions, never the
/// raw option text.
pub fn mask_question(mask: &dyn Fn(&str) -> String, question: &Question) -> Question {
    match question {
        Question::Noul { id, text } => Question::Noul {
            id: id.clone(),
            text: mask(text),
        },
        Question::Choice { id, text, options } => Question::Choice {
            id: id.clone(),
            text: mask(text),
            options: options.iter().map(|option| mask(option)).collect(),
        },
        Question::Score { id, text, criteria } => Question::Score {
            id: id.clone(),
            text: mask(text),
            criteria: criteria.iter().map(|criterion| mask(criterion)).collect(),
        },
    }
}

/// The question ids the call asked, joined by `, `: what was decided, on the row.
fn question_of(questions: &[Question]) -> String {
    questions
        .iter()
        .map(|question| match question {
            Question::Noul { id, .. } | Question::Choice { id, .. } | Question::Score { id, .. } => {
                id.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// How sure the answer was: a noul's `p_yes`, a choice's confidence or a score's value, from the
/// first answer.
fn probability_of(answers: &[Answer]) -> Option<f64> {
    match answers.first()? {
        Answer::Noul { p_yes, .. } => Some(f64::from(*p_yes)),
        Answer::Choice { confidence, .. } => Some(f64::from(*confidence)),
        Answer::Score { value, .. } => Some(f64::from(*value)),
    }
}

/// The answers as text for `decision_calls.label`: a choice's option, a noul's probability or a
/// score's value, joined in question order.
fn label_of(questions: &[Question], answers: &[Answer]) -> String {
    questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| match (question, answer) {
            (Question::Choice { options, .. }, Answer::Choice { choice, .. }) => {
                options.get(*choice).cloned().unwrap_or_default()
            }
            (_, Answer::Noul { p_yes, .. }) => format!("p_yes {p_yes:.2}"),
            (_, Answer::Score { value, .. }) => format!("{value:.2}"),
            (_, Answer::Choice { choice, .. }) => format!("choice {choice}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A built decision judge whose every call leaves one `decision_calls` row in the sessions archive:
/// the caller's layered `sessionSearch.archivePath`, else the default under `agent_dir`. `judge`
/// gets the original inputs and masks what it sends itself; the row is built from the inputs masked
/// with the same `mask`. The provider's charge is not read, so `cost_nano` is NULL. A
/// `DecisionBackend` records its own calls and is never wrapped in this.
pub struct RecordedJudge<'a> {
    pub agent_dir: &'a Path,
    pub archive_path: Option<&'a str>,
    /// The `[judge]` model the call asks.
    pub model: &'a str,
    pub mask: Option<&'a Mask>,
    pub judge: &'a dyn frank_judge::Judge,
}

impl frank_judge::Judge for RecordedJudge<'_> {
    fn judge(&self, state: &str, questions: &[Question]) -> Result<Vec<Answer>> {
        let timestamp_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
        let started = Instant::now();
        let outcome = self.judge.judge(state, questions);
        let latency_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let answers = outcome.as_ref().ok().map(Vec::as_slice);
        let row = match self.mask {
            Some(mask) => {
                let questions: Vec<Question> = questions
                    .iter()
                    .map(|question| mask_question(&**mask, question))
                    .collect();
                call_row(&mask(state), &questions, answers)
            }
            None => call_row(state, questions, answers),
        };
        let call = DecisionCallRecord {
            timestamp_ms,
            question: Some(&row.question),
            excerpt: Some(&row.excerpt),
            label: row.label.as_deref(),
            probability: row.probability,
            latency_ms,
            cost_nano: None,
            ok: outcome.is_ok(),
            error_class: outcome.is_err().then_some("request"),
            model: self.model,
            effect: None,
        };
        let written =
            frank_archive::session_archive::archive_path(self.agent_dir, self.archive_path)
                .and_then(|path| DecisionWriter::new(&path).write_call(&call));
        if let Err(error) = written {
            eprintln!("frank: warning: the decision call was not recorded: {error:#}");
        }
        outcome
    }
}

/// One file with its lexical score.
#[derive(Debug, Clone, PartialEq)]
pub struct Ranked {
    pub display: String,
    pub path: std::path::PathBuf,
    pub text: String,
    pub score: f64,
}

/// One window of a file: the range judged and the lines that make up its sketch.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub display: String,
    pub start: usize,
    pub end: usize,
    pub sketch: Vec<(usize, String)>,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub candidate: Candidate,
    pub score: f64,
}

/// The query's keywords: quoted phrases whole, then lowercase words of two or more characters
/// with stopwords and pure numbers dropped, `-ing`/`-ed`/`-es`/`-s` stemmed when four characters
/// survive. A quote with no closer is an ordinary separator, and an apostrophe between letters does
/// not quote. `extra` are the caller's own identifiers, taken as given. When all of that leaves
/// nothing, every word of the query is a keyword, so only a query with no word at all has none.
pub fn keywords(query: &str, extra: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = String::with_capacity(query.len());
    let mut consumed = 0;
    for (at, ch) in query.char_indices() {
        if at < consumed {
            continue;
        }
        let opens = ch == '"' || (ch == '\'' && !query[..at].ends_with(char::is_alphanumeric));
        if opens && let Some(len) = closing_quote(&query[at + 1..], ch) {
            let taken = query[at + 1..at + 1 + len].trim().to_lowercase();
            if !taken.is_empty() {
                found.push(taken);
            }
            consumed = at + len + 2;
            rest.push(' ');
            continue;
        }
        rest.push(ch);
    }
    let words = || {
        rest.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .map(str::to_lowercase)
    };
    for word in words() {
        if word.chars().nth(1).is_none() || word.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        if STOPWORDS.contains(&word.as_str()) {
            continue;
        }
        found.push(stem(&word));
    }
    for word in extra {
        let word = word.trim().to_lowercase();
        if !word.is_empty() && !found.contains(&word) {
            found.push(word);
        }
    }
    if found.is_empty() {
        found.extend(words());
    }
    found.dedup();
    found
}

/// The byte offset in `body` of the first `quote` that can close: any `"`, or a `'` not followed by
/// an alphanumeric character.
fn closing_quote(body: &str, quote: char) -> Option<usize> {
    body.match_indices(quote)
        .map(|(at, _)| at)
        .find(|&at| quote == '"' || !body[at + 1..].starts_with(char::is_alphanumeric))
}

/// How often `keyword` occurs in `haystack`, both lowercase. A keyword of one or two bytes counts
/// only where it is not glued to more letters or digits: `db` hits `db_path`, not `feedback`.
fn occurrences(haystack: &str, keyword: &str) -> usize {
    let glued = |outer: Option<char>, inner: Option<char>| {
        outer.is_some_and(|ch| ch.is_ascii_alphanumeric())
            && inner.is_some_and(|ch| ch.is_ascii_alphanumeric())
    };
    haystack
        .match_indices(keyword)
        .filter(|&(at, _)| {
            keyword.len() > 2
                || !glued(haystack[..at].chars().next_back(), keyword.chars().next())
                    && !glued(
                        haystack[at + keyword.len()..].chars().next(),
                        keyword.chars().next_back(),
                    )
        })
        .count()
}

fn stem(word: &str) -> String {
    for suffix in ["ing", "ed", "es", "s"] {
        if let Some(stem) = word.strip_suffix(suffix)
            && stem.len() >= 4
        {
            return stem.to_owned();
        }
    }
    word.to_owned()
}

/// Why a lexical pre-filter pass stopped reading candidates early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankCut {
    /// The total byte budget `find.maxRankBytes` ran out.
    Bytes,
    /// The walk deadline `tools.walkDeadlineSecs` expired.
    Deadline,
}

/// How much reading the lexical pre-filter did, and whether it stopped early.
pub struct ScanReport {
    /// Candidate files whose reads ran to completion, kept or dropped.
    pub scanned_files: usize,
    /// Bytes actually read from candidate files.
    pub scanned_bytes: u64,
    /// Time from the start of ranking until reading stopped.
    pub elapsed: Duration,
    /// The budget or deadline that cut the pass short, if any.
    pub cut: Option<RankCut>,
}

struct FileRead {
    result: Option<(Ranked, Vec<(usize, bool)>)>,
    bytes_read: u64,
    completed: bool,
}

fn mark_cut(cut: &Mutex<Option<RankCut>>, reason: RankCut) {
    let mut guard = cut.lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_none() {
        *guard = Some(reason);
    }
}

/// Rank every file by the keyword pre-filter: an IDF weight per keyword, weighted log frequency,
/// and a bonus for a keyword in the path. Files with no keyword hit are dropped. Reading stops once
/// `max_rank_bytes` bytes have been read or `deadline` expires, reported in the returned `ScanReport`.
pub async fn rank_files(
    files: Vec<(String, std::path::PathBuf)>,
    keywords: &[String],
    max_file_bytes: usize,
    max_rank_bytes: usize,
    read_concurrency: usize,
    deadline: Option<Instant>,
    cancel: &CancellationToken,
) -> Result<(Vec<Ranked>, ScanReport)> {
    if keywords.is_empty() {
        bail!("a semantic query needs at least one keyword: describe the code in words");
    }
    let start = Instant::now();
    let keywords: Arc<[String]> = Arc::from(keywords);
    let remaining = Arc::new(AtomicU64::new(max_rank_bytes as u64));
    let cut: Arc<Mutex<Option<RankCut>>> = Arc::new(Mutex::new(None));
    let mut counts = Vec::with_capacity(files.len());
    let mut documents = vec![0usize; keywords.len()];
    let mut scanned_files = 0usize;
    let mut scanned_bytes = 0u64;
    let mut files = files.into_iter();
    let batch = read_concurrency.max(1);
    loop {
        if cancel.is_cancelled() {
            bail!("find cancelled");
        }
        if cut.lock().unwrap_or_else(|error| error.into_inner()).is_some() {
            break;
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            mark_cut(&cut, RankCut::Deadline);
            break;
        }
        let chunk: Vec<(String, std::path::PathBuf)> = files.by_ref().take(batch).collect();
        if chunk.is_empty() {
            break;
        }
        let mut reads = Vec::with_capacity(chunk.len());
        for (display, path) in chunk {
            if cancel.is_cancelled() {
                bail!("find cancelled");
            }
            if cut.lock().unwrap_or_else(|error| error.into_inner()).is_some() {
                break;
            }
            let keywords = Arc::clone(&keywords);
            let remaining = Arc::clone(&remaining);
            let cut = Arc::clone(&cut);
            let cancel_token = cancel.clone();
            reads.push(tokio::task::spawn_blocking(move || {
                count_file(
                    display,
                    path,
                    &keywords,
                    max_file_bytes,
                    &remaining,
                    &cut,
                    deadline,
                    &cancel_token,
                )
            }));
        }
        for read in reads {
            let outcome = read
                .await
                .map_err(|error| anyhow!("find read task failed: {error}"))?;
            scanned_bytes += outcome.bytes_read;
            if outcome.completed {
                scanned_files += 1;
            }
            if let Some((file, hits)) = outcome.result {
                for (document, (count, _)) in documents.iter_mut().zip(&hits) {
                    *document += usize::from(*count > 0);
                }
                counts.push((file, hits));
            }
        }
        if cancel.is_cancelled() {
            bail!("find cancelled");
        }
    }
    let elapsed = start.elapsed();
    let cut = *cut.lock().unwrap_or_else(|error| error.into_inner());
    let report = ScanReport {
        scanned_files,
        scanned_bytes,
        elapsed,
        cut,
    };
    let total = counts.len().max(1) as f64;
    let idf: Vec<f64> = documents
        .iter()
        .map(|df| match df {
            0 => 0.0,
            df => (total / *df as f64).ln().clamp(0.5, 6.0),
        })
        .collect();

    let mut ranked: Vec<Ranked> = counts
        .into_iter()
        .map(|(mut file, hits)| {
            for (index, (count, in_path)) in hits.into_iter().enumerate() {
                if count > 0 {
                    file.score += idf[index] * (1.0 + (count as f64).ln());
                }
                if in_path {
                    file.score += 2.0;
                }
            }
            file
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.display.cmp(&b.display))
    });
    Ok((ranked, report))
}

/// Read one file and count each keyword in its text, and note which ones its path holds. A `None`
/// result drops the file: unreadable, binary, blank or with no keyword in its text. It blocks and
/// lowercases the whole file, so it runs on the blocking pool. The score is left at 0 for
/// `rank_files`, which needs every file's counts to weigh a keyword.
fn count_file(
    display: String,
    path: PathBuf,
    keywords: &[String],
    max_file_bytes: usize,
    remaining: &AtomicU64,
    cut: &Mutex<Option<RankCut>>,
    deadline: Option<Instant>,
    cancel: &CancellationToken,
) -> FileRead {
    let (text, bytes_read, completed) =
        read_capped(&path, max_file_bytes, remaining, cut, deadline, cancel);
    let result = text.and_then(|text| {
        if text.trim().is_empty() {
            return None;
        }
        let haystack = text.to_lowercase();
        let counts: Vec<usize> = keywords
            .iter()
            .map(|keyword| occurrences(&haystack, keyword))
            .collect();
        if counts.iter().all(|count| *count == 0) {
            return None;
        }
        let lower_path = display.to_lowercase();
        let hits = counts
            .into_iter()
            .zip(keywords)
            .map(|(count, keyword)| (count, occurrences(&lower_path, keyword) > 0))
            .collect();
        let file = Ranked {
            display,
            path,
            text,
            score: 0.0,
        };
        Some((file, hits))
    });
    FileRead {
        result,
        bytes_read,
        completed,
    }
}

fn read_capped(
    path: &Path,
    max_file_bytes: usize,
    remaining: &AtomicU64,
    cut: &Mutex<Option<RankCut>>,
    deadline: Option<Instant>,
    cancel: &CancellationToken,
) -> (Option<String>, u64, bool) {
    // The `+1` byte tells "exactly at the cap" from "over the cap" without reading past the bound.
    let limit = (max_file_bytes as u64).saturating_add(1);
    let Ok(mut file) = std::fs::File::open(path) else {
        return (None, 0, true);
    };
    let mut bytes = Vec::new();
    let mut bytes_read = 0u64;
    let mut buf = [0u8; READ_CHUNK_BYTES];
    loop {
        if cancel.is_cancelled() {
            return (None, bytes_read, false);
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            mark_cut(cut, RankCut::Deadline);
            return (None, bytes_read, false);
        }
        if bytes.len() as u64 >= limit {
            break;
        }
        let want = (READ_CHUNK_BYTES as u64).min(limit - bytes.len() as u64);
        let mut available = remaining.load(Ordering::Relaxed);
        let reserved = loop {
            if available == 0 {
                mark_cut(cut, RankCut::Bytes);
                return (None, bytes_read, false);
            }
            let take = available.min(want);
            match remaining.compare_exchange_weak(
                available,
                available - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(next) => available = next,
            }
        };
        let read = file.read(&mut buf[..reserved as usize]);
        let n = match read {
            Ok(n) => n,
            Err(_) => {
                remaining.fetch_add(reserved, Ordering::Relaxed);
                return (None, bytes_read, true);
            }
        };
        remaining.fetch_add(reserved - n as u64, Ordering::Relaxed);
        bytes_read += n as u64;
        bytes.extend_from_slice(&buf[..n]);
        // A binary file is not code: stop at the first NUL chunk rather than read the rest.
        if buf[..n].contains(&0) {
            return (None, bytes_read, true);
        }
        let finished = n < reserved as usize || bytes.len() as u64 >= limit;
        if finished {
            break;
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            mark_cut(cut, RankCut::Deadline);
            return (None, bytes_read, false);
        }
    }
    let text = if bytes.len() > max_file_bytes {
        let end = bytes[..max_file_bytes]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap_or(max_file_bytes);
        String::from_utf8(bytes[..end].to_vec()).ok()
    } else {
        String::from_utf8(bytes).ok()
    };
    (text, bytes_read, true)
}

/// The `limit` best-scoring windows of one file, each with the keyword-dense lines that sketch it.
pub fn windows(
    file: &Ranked,
    keywords: &[String],
    limit: usize,
    window_lines: usize,
) -> Vec<Candidate> {
    let lines: Vec<&str> = file.text.split('\n').collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let mut windows: Vec<Candidate> = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let end = (start + window_lines).min(lines.len());
        let window = &lines[start..end];
        let mut score = 0.0;
        for keyword in keywords {
            let count: usize = window
                .iter()
                .filter(|line| occurrences(&line.to_lowercase(), keyword) > 0)
                .count();
            if count > 0 {
                score += count as f64;
            }
        }
        let sketch = sketch(window, start, keywords);
        windows.push(Candidate {
            display: file.display.clone(),
            start: start + 1,
            end,
            sketch,
            score,
        });
        if end == lines.len() {
            break;
        }
        start = end;
    }
    let mut ordered: Vec<Candidate> = windows
        .into_iter()
        .filter(|window| window.score > 0.0)
        .collect();
    ordered.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.start.cmp(&b.start))
    });
    ordered.truncate(limit);
    ordered.sort_by_key(|window| window.start);
    ordered
}

/// The window's most keyword-dense lines, in file order, each with its line number.
fn sketch(window: &[&str], offset: usize, keywords: &[String]) -> Vec<(usize, String)> {
    let mut scored: Vec<(usize, usize, String)> = window
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let lower = line.to_lowercase();
            let hits = keywords
                .iter()
                .filter(|keyword| occurrences(&lower, keyword) > 0)
                .count();
            let text = line.trim_end();
            let text = if text.chars().count() > SKETCH_WIDTH {
                text.chars().take(SKETCH_WIDTH).collect::<String>() + "…"
            } else {
                text.to_owned()
            };
            (offset + index + 1, hits, text)
        })
        .filter(|(_, hits, text)| *hits > 0 && !text.trim().is_empty())
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(SKETCH_LINES);
    scored.sort_by_key(|(line, _, _)| *line);
    scored
        .into_iter()
        .map(|(line, _, text)| (line, text))
        .collect()
}

fn prompt(query: &str, candidates: &[Candidate]) -> String {
    let mut text = format!(
        "Query: {query}\n\nCandidates. Each is a line range of one file, shown with its most relevant lines as `line: text`.\n"
    );
    for (index, candidate) in candidates.iter().enumerate() {
        text.push_str(&format!(
            "\n[{}] {}:{}-{}\n",
            index + 1,
            candidate.display,
            candidate.start,
            candidate.end
        ));
        for (line, body) in &candidate.sketch {
            text.push_str(&format!("{line}: {body}\n"));
        }
    }
    text
}

/// One candidate's block of the Decision state: its number, its range, then its sketch lines.
fn state_block(number: usize, candidate: &Candidate) -> String {
    let mut block = format!(
        "[{number}] {}:{}-{}\n",
        candidate.display, candidate.start, candidate.end
    );
    for (line, body) in &candidate.sketch {
        block.push_str(&format!("{line}: {body}\n"));
    }
    block
}

/// The `p` of every candidate the reply scores. A candidate the reply skips scores 0, and an
/// object for a candidate that does not exist is ignored.
pub fn parse_scores(reply: &str, count: usize) -> Result<Vec<f64>> {
    let start = reply
        .find('[')
        .with_context(|| format!("no JSON array in the reply: {}", first_line(reply)))?;
    let end = reply
        .rfind(']')
        .filter(|end| *end > start)
        .with_context(|| format!("no closing `]` in the reply: {}", first_line(reply)))?;
    let parsed: Value = serde_json::from_str(&reply[start..=end])?;
    let entries = parsed
        .as_array()
        .context("the reply's JSON array is not an array")?;
    let mut scores = vec![0.0f64; count];
    let mut scored = 0usize;
    for entry in entries {
        let object = match entry.as_object() {
            Some(object) => object,
            None => continue,
        };
        let index = object
            .get("i")
            .or_else(|| object.get("idx"))
            .or_else(|| object.get("index"))
            .and_then(Value::as_f64);
        let p = object
            .get("p")
            .or_else(|| object.get("score"))
            .and_then(Value::as_f64);
        if let (Some(index), Some(p)) = (index, p)
            && index.fract() == 0.0
            && index >= 1.0
            && (index as usize) <= count
        {
            scores[index as usize - 1] = p.clamp(0.0, 1.0);
            scored += 1;
        }
    }
    if scored == 0 {
        bail!("the reply scored no candidate: {}", first_line(reply));
    }
    Ok(scores)
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > 120 {
        line.chars().take(120).collect::<String>() + "…"
    } else {
        line.to_owned()
    }
}

fn render(query: &str, threshold: f64, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("no hits for {query:?} (threshold {threshold:.2})");
    }
    let mut scored = hits.to_vec();
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.candidate.display.cmp(&b.candidate.display))
    });
    let mut text = format!(
        "{} hit(s) for {query:?} (threshold {threshold:.2}), strongest first",
        scored.len()
    );
    for hit in &scored {
        text.push_str(&format!(
            "\n{}  {:.2}  lines {}-{}",
            hit.candidate.display, hit.score, hit.candidate.start, hit.candidate.end
        ));
        for (line, body) in hit.candidate.sketch.iter().take(3) {
            text.push_str(&format!("\n  {}:{line}  {body}", hit.candidate.display));
        }
    }
    text
}
