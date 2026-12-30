//! Decision backend: transport, wire mapping, and `Judge` adapter.
//!
//! Question/Answer enums are owned by `frank_judge`. This crate does not
//! redeclare them.

mod decisions;
pub mod tasks;

use frank_judge::{Answer, Judge, Question};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Every value that names the hosted decision backend. The crate has no default of its own;
/// the caller builds one and passes it in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionSettings {
    pub endpoint: String,
    pub model: String,
    pub max_state: usize,
    pub http_timeout: Duration,
}

#[derive(Clone, PartialEq, Eq)]
pub enum KeySource {
    Explicit(String),
    None,
}

impl std::fmt::Debug for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Explicit(_) => f.write_str("KeySource::Explicit([redacted])"),
            Self::None => f.write_str("KeySource::None"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct DecisionConfig {
    pub base_url: String,
    pub key_source: KeySource,
    pub settings: DecisionSettings,
}

impl std::fmt::Debug for DecisionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionConfig")
            .field("base_url", &self.base_url)
            .field("key_source", &self.key_source)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryAfter {
    Seconds(u64),
    Absent,
    Unparseable(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRequest {
    pub endpoint: String,
    pub model: String,
    pub state: String,
    pub questions: Vec<Question>,
}

impl DecisionRequest {
    pub fn new(
        state: impl Into<String>,
        questions: Vec<Question>,
        settings: &DecisionSettings,
    ) -> Result<Self, DecisionError> {
        let state = clamp_state(state.into(), settings.max_state)?;
        Ok(Self {
            endpoint: settings.endpoint.clone(),
            model: settings.model.clone(),
            state,
            questions,
        })
    }
}

pub fn clamp_state(state: String, max_state: usize) -> Result<String, DecisionError> {
    let chars = state.chars().count();
    if chars > max_state {
        return Err(DecisionError::StateTooLarge {
            got: chars,
            max: max_state,
        });
    }
    Ok(state)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QuestionId(String);

impl QuestionId {
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, DecisionError> {
        let s = raw.as_ref().trim();
        if s.is_empty() {
            return Err(DecisionError::InvalidQuestionId);
        }
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResponse {
    pub answers: Vec<Answer>,
    pub usage: Option<DecisionUsage>,
}

#[derive(Debug)]
pub struct DecisionJudgeCallError {
    pub error: anyhow::Error,
    pub metric: JudgeCallMetric,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JudgeCallMetric {
    pub model: String,
    /// True only when the vendor response carried a usage block. `metric_for`
    /// seeds `input_tokens` from the ((chars+3)/4) character estimate and
    /// `output_tokens` from 0, and the caller overwrites them only when
    /// `parse_usage` returned `Some`, so without this flag a 200 answer body
    /// with no usage block is indistinguishable from a measured one and the
    /// estimate is reported as if the vendor had supplied it.
    pub usage_present: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub state_tokens: u64,
    pub question_count: usize,
    pub kinds: Vec<String>,
    pub batch_ordinal: u32,
    pub latency: Duration,
    pub error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    #[error("invalid question id")]
    InvalidQuestionId,
    #[error("malformed decision payload")]
    Malformed,
    #[error("malformed decision payload; body at {0}")]
    MalformedBody(String),
    #[error("unknown answer id {0}")]
    UnknownId(String),
    #[error("duplicate answer id {0}")]
    Duplicate(String),
    #[error("missing answer id {0}")]
    MissingId(String),
    #[error("state length {got} exceeds judge.maxStateChars {max}")]
    StateTooLarge { got: usize, max: usize },
    #[error("http {status}: {excerpt}")]
    HttpStatus { status: u16, excerpt: String },
    #[error("invalid request {status}: {excerpt}")]
    InvalidRequest { status: u16, excerpt: String },
    #[error("request too large {status}: {excerpt}")]
    RequestTooLarge { status: u16, excerpt: String },
    #[error("overloaded {status}: {excerpt}")]
    Overloaded {
        status: u16,
        excerpt: String,
        retry_after: RetryAfter,
    },
    #[error("backend timeout {status}: {excerpt}")]
    BackendTimeout { status: u16, excerpt: String },
    #[error("the decisions endpoint takes only yes/no and choice questions")]
    UnsupportedQuestion,
    #[error("auth missing")]
    AuthMissing,
    #[error("transport: {0}")]
    Transport(String),
}

impl DecisionError {
    pub fn http(status: u16, body: &str) -> Self {
        Self::from_http(status, body, None)
    }

    pub fn from_http(status: u16, body: &str, retry_after: Option<&str>) -> Self {
        let excerpt = excerpt_without_secrets(body);
        match status {
            422 => Self::InvalidRequest { status, excerpt },
            413 => Self::RequestTooLarge { status, excerpt },
            529 => Self::Overloaded {
                status,
                excerpt,
                retry_after: parse_retry_after(retry_after),
            },
            504 => Self::BackendTimeout { status, excerpt },
            _ => Self::HttpStatus { status, excerpt },
        }
    }
}

fn excerpt_without_secrets(body: &str) -> String {
    const MAX: usize = 240;
    let mut s = body.replace('\n', " ");
    const MASK: &str = "[redacted]";
    // A mask runs on to whitespace because compact JSON packs further secrets behind a value, and
    // every span is read before masking so that one mask cannot swallow a later needle.
    // A tail with no letter or digit holds no secret, so a quoted value's mask stops at its end.
    let lower = s.to_ascii_lowercase();
    let mut spans = Vec::new();
    for needle in ["api_key", "authorization", "bearer ", "sk-"] {
        let keyed = matches!(needle, "api_key" | "authorization");
        for (idx, _) in lower.match_indices(needle) {
            let after = idx + needle.len();
            let value = if keyed { secret_value(&s, after) } else { None };
            spans.push(match value {
                Some(value) => {
                    let end = secret_token_end(&s, value.end);
                    let end = if s[value.end..end].contains(char::is_alphanumeric) {
                        end
                    } else {
                        value.end
                    };
                    if value.start == end {
                        continue;
                    }
                    value.start..end
                }
                None => {
                    let token_start = if needle.ends_with(' ') { after } else { idx };
                    idx..secret_token_end(&s, token_start)
                }
            });
        }
    }
    spans.sort_by_key(|span| span.start);
    spans.dedup_by(|next, prev| {
        let joined = next.start <= prev.end;
        if joined {
            prev.end = prev.end.max(next.end);
        }
        joined
    });
    for span in spans.into_iter().rev() {
        s.replace_range(span, MASK);
    }
    if s.chars().count() > MAX {
        s = s.chars().take(MAX).collect();
    }
    s
}

fn secret_value(s: &str, after_key: usize) -> Option<std::ops::Range<usize>> {
    let value = s[after_key..]
        .trim_start_matches(['\\', '"', '\'', ' '])
        .strip_prefix([':', '='])?
        .trim_start();
    let start = s.len() - value.len();
    let opened = value.trim_start_matches('\\');
    let depth = value.len() - opened.len();
    if let Some(quote) = opened.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let start = start + depth + 1;
        let mut slashes = 0;
        for (offset, c) in s[start..].char_indices() {
            if c == quote && slashes % (2 * depth + 2) == depth {
                return Some(start..start + offset - depth);
            }
            slashes = if c == '\\' { slashes + 1 } else { 0 };
        }
        return Some(start..s.len());
    }
    let mut end = secret_token_end(s, start);
    let scheme = &s[start..end];
    if ["basic", "bearer", "digest", "token", "apikey"]
        .iter()
        .any(|name| scheme.eq_ignore_ascii_case(name))
    {
        let rest = s[end..].trim_start();
        if !rest.is_empty() {
            end = secret_token_end(s, s.len() - rest.len());
        }
    }
    Some(start..end)
}

fn secret_token_end(s: &str, start: usize) -> usize {
    s[start..]
        .find(char::is_whitespace)
        .map_or(s.len(), |offset| start + offset)
}

pub fn parse_retry_after(raw: Option<&str>) -> RetryAfter {
    match raw {
        None => RetryAfter::Absent,
        Some(s) => {
            let t = s.trim();
            if t.is_empty() {
                RetryAfter::Unparseable(s.to_string())
            } else if let Ok(n) = t.parse::<u64>() {
                RetryAfter::Seconds(n)
            } else {
                RetryAfter::Unparseable(s.to_string())
            }
        }
    }
}

pub fn question_id(q: &Question) -> &str {
    match q {
        Question::Noul { id, .. } | Question::Choice { id, .. } | Question::Score { id, .. } => {
            id.as_str()
        }
    }
}

pub fn kind_name(q: &Question) -> &'static str {
    match q {
        Question::Noul { .. } => "Noul",
        Question::Choice { .. } => "Choice",
        Question::Score { .. } => "Score",
    }
}

pub fn questions_to_api_map(questions: &[Question]) -> Map<String, Value> {
    let mut map = Map::new();
    for q in questions {
        let id = question_id(q);
        let entry = match q {
            Question::Noul { text, .. } => serde_json::json!({
                "type": "noul",
                "instructions": text,
            }),
            Question::Choice { text, options, .. } => {
                let criteria: Map<String, Value> = options
                    .iter()
                    .map(|option| (option.clone(), Value::Null))
                    .collect();
                serde_json::json!({
                    "type": "choice",
                    "instructions": text,
                    "criteria": criteria,
                })
            }
            Question::Score { text, criteria, .. } => serde_json::json!({
                "type": "score",
                "instructions": text,
                "criteria": criteria,
            }),
        };
        map.insert(id.to_string(), entry);
    }
    map
}
fn f32_field(v: &Value, key: &str) -> Result<f32, DecisionError> {
    match v.get(key) {
        Some(Value::Number(n)) => {
            let value = n.as_f64().ok_or(DecisionError::Malformed)? as f32;
            if value.is_finite() {
                Ok(value)
            } else {
                Err(DecisionError::Malformed)
            }
        }
        _ => Err(DecisionError::Malformed),
    }
}

fn probability_field(v: &Value, key: &str) -> Result<f32, DecisionError> {
    let value = f32_field(v, key)?;
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err(DecisionError::Malformed)
    }
}

fn string_field<'a>(v: &'a Value, key: &str) -> Result<&'a str, DecisionError> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(DecisionError::Malformed)
}

fn f32_vec(v: &Value, key: &str) -> Result<Vec<f32>, DecisionError> {
    v.get(key)
        .and_then(|x| x.as_object())
        .ok_or(DecisionError::Malformed)?
        .values()
        .map(|x| {
            let value = x.as_f64().ok_or(DecisionError::Malformed)? as f32;
            if value.is_finite() && (0.0..=1.0).contains(&value) {
                Ok(value)
            } else {
                Err(DecisionError::Malformed)
            }
        })
        .collect()
}

fn f32_vec_for_options(
    v: &Value,
    key: &str,
    options: &[String],
) -> Result<Vec<f32>, DecisionError> {
    let values = v
        .get(key)
        .and_then(Value::as_object)
        .ok_or(DecisionError::Malformed)?;
    options
        .iter()
        .map(|option| {
            let value = values
                .get(option)
                .and_then(Value::as_f64)
                .ok_or(DecisionError::Malformed)? as f32;
            if value.is_finite() && (0.0..=1.0).contains(&value) {
                Ok(value)
            } else {
                Err(DecisionError::Malformed)
            }
        })
        .collect()
}

pub fn parse_answers_map(
    questions: &[Question],
    raw: &Value,
) -> Result<Vec<Answer>, DecisionError> {
    let obj = raw
        .get("answers")
        .and_then(|v| v.as_object())
        .ok_or(DecisionError::Malformed)?;
    let expected: HashSet<&str> = questions.iter().map(question_id).collect();
    for key in obj.keys() {
        if !expected.contains(key.as_str()) {
            return Err(DecisionError::UnknownId(key.clone()));
        }
    }
    let mut out = Vec::with_capacity(questions.len());
    let mut seen = HashSet::new();
    for q in questions {
        let id = question_id(q);
        if !seen.insert(id) {
            return Err(DecisionError::Duplicate(id.to_string()));
        }
        let body = obj
            .get(id)
            .ok_or_else(|| DecisionError::MissingId(id.to_string()))?;
        let ans = match q {
            Question::Noul { .. } => {
                if body.get("type").and_then(Value::as_str) != Some("noul") {
                    return Err(DecisionError::Malformed);
                }
                Answer::Noul {
                    id: id.to_string(),
                    p_yes: probability_field(body, "noul")?,
                }
            }
            Question::Choice { options, .. } => {
                if body.get("type").and_then(Value::as_str) != Some("choice") {
                    return Err(DecisionError::Malformed);
                }
                let choice_name = string_field(body, "choice")?;
                let choice = options
                    .iter()
                    .position(|option| option == choice_name)
                    .ok_or(DecisionError::Malformed)?;
                let probs = f32_vec_for_options(body, "probabilities", options)?;
                Answer::Choice {
                    id: id.to_string(),
                    choice,
                    probs,
                    confidence: probability_field(body, "confidence")?,
                }
            }
            Question::Score { .. } => {
                if body.get("type").and_then(Value::as_str) != Some("score") {
                    return Err(DecisionError::Malformed);
                }
                let _probabilities = f32_vec(body, "probabilities")?;
                Answer::Score {
                    id: id.to_string(),
                    value: f32_field(body, "score")?,
                    confidence: probability_field(body, "confidence")?,
                }
            }
        };
        out.push(ans);
    }
    Ok(out)
}

pub fn parse_usage(raw: &Value) -> Option<DecisionUsage> {
    let u = raw.get("usage")?;
    let input = u.get("input_tokens").and_then(|v| v.as_u64())?;
    let output = u.get("output_tokens").and_then(|v| v.as_u64())?;
    Some(DecisionUsage {
        input_tokens: input,
        output_tokens: output,
    })
}

pub fn metric_for(
    request: &DecisionRequest,
    batch_ordinal: u32,
    latency: Duration,
    error: Option<String>,
    state_tokens: u64,
) -> JudgeCallMetric {
    JudgeCallMetric {
        model: request.model.clone(),
        // Seeded from the character estimate; `usage_present` is false until a
        // real usage block overwrites both counts.
        usage_present: false,
        input_tokens: state_tokens,
        output_tokens: 0,
        state_tokens,
        question_count: request.questions.len(),
        kinds: request
            .questions
            .iter()
            .map(|q| kind_name(q).to_string())
            .collect(),
        batch_ordinal,
        latency,
        error,
    }
}

pub trait DecisionTransport: Send + Sync {
    fn post(&self, request: &DecisionRequest) -> Result<DecisionResponse, DecisionError>;
}

pub fn resolve_auth_from(source: &KeySource) -> Result<Option<AuthToken>, DecisionError> {
    match source {
        KeySource::None => Ok(None),
        KeySource::Explicit(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Err(DecisionError::AuthMissing);
            }
            Ok(Some(AuthToken(trimmed.to_string())))
        }
    }
}

pub struct AuthToken(String);

impl AuthToken {
    pub fn as_header_value(&self) -> String {
        format!("Bearer {}", self.0)
    }
}
impl std::fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthToken([redacted])")
    }
}

pub struct HttpTransport {
    client: reqwest::blocking::Client,
    config: DecisionConfig,
    session_jsonl: Option<PathBuf>,
}

impl HttpTransport {
    pub fn with_config(config: DecisionConfig) -> Result<Self, DecisionError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(config.settings.http_timeout)
            .build()
            .map_err(|e| DecisionError::Transport(e.to_string()))?;
        Ok(Self {
            client,
            config,
            session_jsonl: None,
        })
    }

    pub fn planned_url(&self, request: &DecisionRequest) -> String {
        if request.endpoint != self.config.settings.endpoint {
            request.endpoint.clone()
        } else {
            self.config.base_url.clone()
        }
    }
    pub fn post_raw(&self, request: &DecisionRequest) -> Result<(u16, String), DecisionError> {
        let url = self.planned_url(request);
        let token = resolve_auth_from(&self.config.key_source)?;
        let mut builder = self.client.post(&url).json(&decisions::wire_body(request)?);
        if let Some(token) = token {
            builder = builder.header("Authorization", token.as_header_value());
        }
        let resp = builder
            .send()
            .map_err(|e| DecisionError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let text = resp
            .text()
            .map_err(|e| DecisionError::Transport(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(DecisionError::from_http(
                status,
                &text,
                retry_after.as_deref(),
            ));
        }
        Ok((status, text))
    }
}

pub fn capture_parse_failure(body: &str, session_jsonl: Option<&Path>) -> DecisionError {
    // The mechanism lives in frank_judge so both judges share one writer. This
    // transport keeps only its own anchor resolution, including its env
    // name.
    let anchor = session_jsonl
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("FRANK_DECISION_SESSION_JSONL").map(PathBuf::from));
    match frank_judge::body_capture::write_body_sidecar(body.as_bytes(), anchor.as_deref()) {
        Ok(path) => DecisionError::MalformedBody(path.display().to_string()),
        Err(_) => DecisionError::Malformed,
    }
}

fn parse_http_response(
    text: &str,
    request: &DecisionRequest,
    session_jsonl: Option<&Path>,
) -> Result<DecisionResponse, DecisionError> {
    let raw: Value = serde_json::from_str(text)
        .map_err(|_| capture_parse_failure(text, session_jsonl))?;
    match decisions::parse_answers(&request.endpoint, &request.questions, &raw) {
        Ok(answers) => Ok(DecisionResponse {
            answers,
            usage: parse_usage(&raw),
        }),
        Err(DecisionError::Malformed) => Err(capture_parse_failure(text, session_jsonl)),
        Err(e) => Err(e),
    }
}

impl DecisionTransport for HttpTransport {
    fn post(&self, request: &DecisionRequest) -> Result<DecisionResponse, DecisionError> {
        let (_status, text) = self.post_raw(request)?;
        parse_http_response(&text, request, self.session_jsonl.as_deref())
    }
}

pub use frank_judge::Mask;

pub struct DecisionJudge<T: DecisionTransport> {
    pub transport: T,
    settings: DecisionSettings,
    batch_ordinal: std::sync::atomic::AtomicU32,
    mask: Option<Mask>,
}

impl<T: DecisionTransport> DecisionJudge<T> {
    pub fn new(transport: T, settings: DecisionSettings) -> Self {
        Self {
            transport,
            settings,
            batch_ordinal: std::sync::atomic::AtomicU32::new(0),
            mask: None,
        }
    }

    pub fn with_mask(mut self, mask: Option<Mask>) -> Self {
        self.mask = mask;
        self
    }

    pub fn judge_with_metric(
        &self,
        state: &str,
        questions: &[Question],
    ) -> Result<(DecisionResponse, JudgeCallMetric), Box<DecisionJudgeCallError>> {
        let (masked_state, masked_questions);
        let (state, questions) = match &self.mask {
            Some(mask) => {
                masked_state = mask(state);
                masked_questions = questions
                    .iter()
                    .map(|q| mask_question(mask.as_ref(), q))
                    .collect::<Vec<_>>();
                (masked_state.as_str(), masked_questions.as_slice())
            }
            None => (state, questions),
        };
        for q in questions {
            if let Err(error) = QuestionId::parse(question_id(q)) {
                let request = DecisionRequest {
                    endpoint: self.settings.endpoint.clone(),
                    model: self.settings.model.clone(),
                    state: state.to_string(),
                    questions: questions.to_vec(),
                };
                return Err(Box::new(DecisionJudgeCallError {
                    error: anyhow::anyhow!(error.to_string()),
                    metric: metric_for(
                        &request,
                        0,
                        Duration::ZERO,
                        Some(error.to_string()),
                        state.chars().count().div_ceil(4) as u64,
                    ),
                }));
            }
        }
        let request = match DecisionRequest::new(state, questions.to_vec(), &self.settings) {
            Ok(request) => request,
            Err(error) => {
                let request = DecisionRequest {
                    endpoint: self.settings.endpoint.clone(),
                    model: self.settings.model.clone(),
                    state: state.to_string(),
                    questions: questions.to_vec(),
                };
                return Err(Box::new(DecisionJudgeCallError {
                    error: anyhow::anyhow!(error.to_string()),
                    metric: metric_for(
                        &request,
                        0,
                        Duration::ZERO,
                        Some(error.to_string()),
                        state.chars().count().div_ceil(4) as u64,
                    ),
                }));
            }
        };
        let started = Instant::now();
        let ordinal = self
            .batch_ordinal
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let state_tokens = state.chars().count().div_ceil(4) as u64;
        let result = self.transport.post(&request);
        let mut metric = metric_for(
            &request,
            ordinal,
            started.elapsed(),
            result.as_ref().err().map(ToString::to_string),
            state_tokens,
        );
        if let Some(usage) = result
            .as_ref()
            .ok()
            .and_then(|response| response.usage.as_ref())
        {
            metric.usage_present = true;
            metric.input_tokens = usage.input_tokens;
            metric.output_tokens = usage.output_tokens;
        }
        match result {
            Ok(response) => Ok((response, metric)),
            Err(error) => Err(Box::new(DecisionJudgeCallError {
                error: anyhow::anyhow!(error.to_string()),
                metric,
            })),
        }
    }
}

/// One question with its text, options and criteria masked; ids stay. Option and criteria
/// order is unchanged and parsing runs against these masked questions, so an answer's index
/// still names the caller's original option.
fn mask_question(mask: &(dyn Fn(&str) -> String + Send + Sync), q: &Question) -> Question {
    match q {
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

impl<T: DecisionTransport> Judge for DecisionJudge<T> {
    fn judge(&self, state: &str, questions: &[Question]) -> anyhow::Result<Vec<Answer>> {
        self.judge_with_metric(state, questions)
            .map(|(response, _metric)| response.answers)
            .map_err(|call| call.error)
    }
}

