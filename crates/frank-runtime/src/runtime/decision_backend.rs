use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use frank_ai::accounts::{AccountRow, route_step};
use frank_ai::cache::{CacheOptions, CacheRetention};
use frank_ai::catalog::{self, ModelRow};
use frank_ai::credentials::api_key_for;
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_ai::stream::{StreamOptions, ThinkingBudgets, stream};
use frank_archive::session_archive::{
    self,
    decision_calls::{self, DecisionCallRecord},
};
use frank_decision::{parse_answers_map, questions_to_api_map};
use frank_judge::{Answer, Judge, Question};
use frank_tools_web::semantic::{call_row, mask_question};
use frank_agent::secrets::Secrets;
use frank_settings::decision::DecisionSettings;
use frank_settings::secrets::SecretsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_types::{AssistantContent, FailureCode, Ledger, Message, Purpose, StopReason, ThinkingLevel, UserMessage, UserMessageContent, now_ms};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

/// What a decision call streams to. Both routes take the catalog row `decision.model` names and
/// its account: `model` streams to the row, and `decisions` posts to `{baseUrl}/decisions`.
enum Route {
    Catalog {
        row: ModelRow,
        accounts: Vec<AccountRow>,
        thinking: ThinkingLevel,
    },
    Decisions {
        row: ModelRow,
        accounts: Vec<AccountRow>,
    },
}

/// One decision backend. Every call goes through `route`, and each call is recorded as one
/// `decision_calls` row in the session archive at `archive`.
///
/// Source: crates/frank-tools-lanes/src/judge.rs (`CatalogCheck`: the thread and runtime, the
/// `StreamOptions`, the stop-reason check and the reply text), and crates/frank-archive/src/probe.rs
/// (the `catalog::find` and `stream` call) for the `model` route. The prompt, the answer parse and
/// the `decisions` route are new (Source: none (new code)).
pub struct DecisionBackend {
    secrets: Option<Secrets>,
    route: Route,
    timeout: Duration,
    stream_event_max_bytes: usize,
    writer: decision_calls::DecisionWriter,
    /// The id of the row `judge` wrote last, so the caller can write what it did with the answer
    /// (`record_effect`) once it knows. 0 before the first call.
    last_call: AtomicI64,
}

/// A failed call: the stage that failed, for the `decision_calls.error_class` column.
struct CallFailure {
    class: &'static str,
    error: anyhow::Error,
}

impl CallFailure {
    fn new(class: &'static str, error: anyhow::Error) -> Self {
        Self { class, error }
    }
}

/// The system prompt of the model decision backend: the questions arrive as a JSON map, and the
/// reply is one JSON object of answers keyed the same way.
const DECISION_SYSTEM: &str = "You answer the questions about the state. Each question is a JSON value keyed by its id: type noul asks for a yes/no probability; type choice asks for one of its criteria; type score asks for a value. Reply with a JSON object only, {\"answers\": {<id>: <answer>}}, with one answer per id. A noul answer is {\"type\": \"noul\", \"noul\": <probability that the answer is yes>}. A choice answer is {\"type\": \"choice\", \"choice\": <one criterion>, \"probabilities\": {<criterion>: <probability>}, \"confidence\": <probability>}. A score answer is {\"type\": \"score\", \"score\": <value>, \"probabilities\": {<criterion>: <probability>}, \"confidence\": <probability>}. Probabilities are from 0 to 1. No prose, no code fences.";

/// The reply of `POST {baseUrl}/decisions`: one answer per question sent.
#[derive(Deserialize)]
struct DecisionsReply {
    answers: Vec<DecisionsAnswer>,
}

#[derive(Deserialize)]
struct DecisionsAnswer {
    choice: String,
    confidence: f32,
    probabilities: Vec<DecisionsProbability>,
}

#[derive(Deserialize)]
struct DecisionsProbability {
    value: String,
    probability: f32,
}

impl Judge for DecisionBackend {
    fn judge(&self, state: &str, questions: &[Question]) -> anyhow::Result<Vec<Answer>> {
        // Judge input is scrubbed before it is sent anywhere: the state and every question text
        // are masked once here, and the masked texts are the ones `judge_async` sends and
        // `call_row` records.
        let masked_state;
        let masked_questions;
        let (state, questions) = match &self.secrets {
            Some(secrets) => {
                masked_state = secrets.obfuscate(state);
                let mask = |text: &str| secrets.obfuscate(text);
                masked_questions = questions
                    .iter()
                    .map(|question| mask_question(&mask, question))
                    .collect::<Vec<_>>();
                (masked_state.as_str(), masked_questions.as_slice())
            }
            None => (state, questions),
        };
        let timestamp_ms = i64::try_from(now_ms()).unwrap_or(i64::MAX);
        let started = Instant::now();
        // The sync trait works whether or not the caller is inside a Tokio runtime, so the call
        // runs on a thread of its own with a runtime built there.
        let outcome = std::thread::scope(|scope| {
            scope
                .spawn(move || -> Result<(Vec<Answer>, Option<i64>), CallFailure> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| CallFailure::new("request", error.into()))?;
                    runtime.block_on(self.judge_async(state, questions))
                })
                .join()
                .unwrap_or_else(|_| {
                    Err(CallFailure::new("request", anyhow!("the decision thread panicked")))
                })
        });
        let latency_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let answers = outcome.as_ref().ok().map(|(answers, _)| answers.as_slice());
        let row = call_row(state, questions, answers);
        let model = self.model_label();
        let call = DecisionCallRecord {
            timestamp_ms,
            question: Some(&row.question),
            excerpt: Some(&row.excerpt),
            label: row.label.as_deref(),
            probability: row.probability,
            latency_ms,
            cost_nano: outcome.as_ref().ok().and_then(|(_, cost)| *cost),
            ok: outcome.is_ok(),
            error_class: outcome.as_ref().err().map(|failure| failure.class),
            model: &model,
            effect: None,
        };
        match self.record(&call) {
            Ok(id) => self.last_call.store(id, Ordering::Relaxed),
            Err(error) => eprintln!("frank: warning: the decision call was not recorded: {error:#}"),
        }
        outcome
            .map(|(answers, _)| answers)
            .map_err(|failure| failure.error)
    }
}

impl DecisionBackend {
    /// The model a call names, as `decision_calls.model` records it.
    fn model_label(&self) -> String {
        match &self.route {
            Route::Catalog { row, .. } | Route::Decisions { row, .. } => row.model.key().to_string(),
        }
    }

    /// Writes one call's row to the archive through the backend's kept connection. Returns the row's id.
    fn record(&self, call: &DecisionCallRecord) -> anyhow::Result<i64> {
        self.writer.write_call(call)
    }

    /// The id of the row the last `judge` call wrote, or 0 when it wrote none.
    pub fn last_call_id(&self) -> i64 {
        self.last_call.load(Ordering::Relaxed)
    }

    /// Writes what this caller did with the answer of the last call, so the row says what changed
    /// and not only what was asked. A call that wrote no row, or a caller that names no effect,
    /// writes nothing.
    pub fn record_effect(&self, effect: &str) -> anyhow::Result<()> {
        let id = self.last_call_id();
        if id == 0 || effect.is_empty() {
            return Ok(());
        }
        self.writer.write_effect(id, effect)
    }

    async fn judge_async(
        &self,
        state: &str,
        questions: &[Question],
    ) -> Result<(Vec<Answer>, Option<i64>), CallFailure> {
        match &self.route {
            Route::Catalog {
                row,
                accounts,
                thinking,
            } => {
                let account = settled_account(row, accounts).await?;
                self.stream_catalog(row, account, *thinking, state, questions).await
            }
            Route::Decisions { row, accounts } => {
                let account = settled_account(row, accounts).await?;
                let mut answers = Vec::with_capacity(questions.len());
                for question in questions {
                    answers.push(self.decide_one(row, account, state, question).await?);
                }
                Ok((answers, None))
            }
        }
    }


    /// One `decisions` call: one choice question sent to `{baseUrl}/decisions` of the row's
    /// provider, under the row's account. The first answer's choice becomes the option's index, and
    /// its probabilities are kept in option order.
    async fn decide_one(
        &self,
        row: &ModelRow,
        account: Option<&AccountRow>,
        state: &str,
        question: &Question,
    ) -> Result<Answer, CallFailure> {
        let Question::Choice { id, text, options } = question else {
            return Err(CallFailure::new(
                "request",
                anyhow!("decision.backend `decisions` answers choice questions only"),
            ));
        };
        let model = row.model.key();
        let key = api_key_for(row, account)
            .await
            .map_err(|error| CallFailure::new("request", error))?;
        let body = serde_json::json!({
            "model": row.model.id,
            "input": state,
            "questions": [{
                "name": "q",
                "type": "choice",
                "instructions": text,
                "choices": options.iter().map(|option| serde_json::json!({ "value": option })).collect::<Vec<_>>(),
            }],
        });
        let url = format!("{}/decisions", row.model.base_url.trim_end_matches('/'));
        let response = frank_ai::endpoint::client()
            .post(&url)
            .bearer_auth(&key)
            .timeout(self.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                let class = if error.is_timeout() { "timeout" } else { "request" };
                CallFailure::new(class, anyhow!("decision model {model}: {error}"))
            })?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| CallFailure::new("request", anyhow!("decision model {model}: {error}")))?;
        if !status.is_success() {
            return Err(CallFailure::new(
                "request",
                anyhow!("decision model {model}: http {status}: {text}"),
            ));
        }
        let reply: DecisionsReply = serde_json::from_str(&text).map_err(|error| {
            CallFailure::new(
                "reply",
                anyhow!(error).context(format!("decision model {model} did not answer with a decisions JSON object")),
            )
        })?;
        let answer = reply.answers.into_iter().next().ok_or_else(|| {
            CallFailure::new("reply", anyhow!("decision model {model} gave no answer"))
        })?;
        if let Some(out) = answer
            .probabilities
            .iter()
            .find(|probability| !(0.0..=1.0).contains(&probability.probability))
        {
            return Err(CallFailure::new(
                "reply",
                anyhow!(
                    "decision model {model} gave option `{}` the probability {}, which is outside 0 to 1",
                    out.value,
                    out.probability
                ),
            ));
        }
        let choice = options.iter().position(|option| *option == answer.choice).ok_or_else(|| {
            CallFailure::new(
                "reply",
                anyhow!("decision model {model} chose `{}`, which is not an option", answer.choice),
            )
        })?;
        let probs = options
            .iter()
            .map(|option| {
                answer
                    .probabilities
                    .iter()
                    .find(|probability| probability.value == *option)
                    .map_or(0.0, |probability| probability.probability)
            })
            .collect();
        Ok(Answer::Choice {
            id: id.clone(),
            choice,
            probs,
            confidence: answer.confidence,
        })
    }

    /// One `model` call: the questions as a JSON map, streamed to the catalog row.
    async fn stream_catalog(
        &self,
        row: &ModelRow,
        account: Option<&AccountRow>,
        thinking: ThinkingLevel,
        state: &str,
        questions: &[Question],
    ) -> Result<(Vec<Answer>, Option<i64>), CallFailure> {
        let questions_json = serde_json::to_string(&questions_to_api_map(questions))
            .map_err(|error| CallFailure::new("request", error.into()))?;
        let context = frank_types::Context {
            system_prompt: Some(DECISION_SYSTEM.to_owned()),
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text(format!(
                    "State:\n{state}\n\nQuestions:\n{questions_json}"
                )),
                timestamp: frank_types::now_ms(),
            })],
            tools: None,
            ..Default::default()
        };
        let mut calls = Vec::new();
        let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
        let key = row.model.key();
        let options = StreamOptions {
            cache: CacheOptions {
                retention: Some(CacheRetention::None),
                message_window: 0,
            },
            // The timeout below bounds the call; the idle deadline is off.
            idle: IdleTimeout::from_millis(0),
            stream_event_max_bytes: self.stream_event_max_bytes,
            thinking: ThinkingBudgets::default(),
            json_object: true,
            fast_mode: false,
        };
        let reply = tokio::time::timeout(
            self.timeout,
            stream(
                Endpoint { row, account },
                options,
                &context,
                thinking,
                &CancellationToken::new(),
                &mut ledger,
                &mut |_| {},
            ),
        )
        .await
        .map_err(|_| {
            CallFailure::new(
                "timeout",
                anyhow!("decision model {key} took longer than the configured timeout"),
            )
        })?
        .map_err(|error| CallFailure::new("stream", anyhow!("decision model {key}: {error}")))?;
        match reply.stop_reason {
            StopReason::Error | StopReason::Aborted => {
                return Err(CallFailure::new(
                    "stop",
                    anyhow!(
                        "decision model {key}: {}",
                        reply.error_message.as_deref().unwrap_or("Unknown error")
                    ),
                ));
            }
            StopReason::Length => {
                return Err(CallFailure::new(
                    "stop",
                    anyhow!("decision model {key}: generation hit the token cap"),
                ));
            }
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
        let raw: serde_json::Value = serde_json::from_str(text.trim()).map_err(|error| {
            CallFailure::new(
                "reply",
                anyhow!(error).context(format!("decision model {key} did not answer with a JSON object")),
            )
        })?;
        let answers = parse_answers_map(questions, &raw).map_err(|error| {
            CallFailure::new(
                "reply",
                anyhow!("decision model {key} gave an unusable answer: {error}"),
            )
        })?;
        // The provider reports one `Call` per send; the row keeps the charge they add up to. A
        // provider that reports no charge leaves it unknown rather than zero.
        let cost_nano = calls
            .iter()
            .filter_map(|call| call.cost)
            .reduce(|total, cost| frank_types::Cost(total.0 + cost.0))
            .map(|cost| cost.0);
        Ok((answers, cost_nano))
    }
}

/// The reasoning level `decision.thinking` names.
fn thinking_level(name: &str) -> anyhow::Result<ThinkingLevel> {
    match name {
        "off" => Ok(ThinkingLevel::Off),
        "minimal" => Ok(ThinkingLevel::Minimal),
        "low" => Ok(ThinkingLevel::Low),
        other => bail!("decision.thinking `{other}` names no reasoning level: use off, minimal or low"),
    }
}

/// Opens the backend `decision.backend` names. `model` streams to the catalog row `decision.model`
/// names, read from `agent_dir`. `decisions` sends each choice question to `{baseUrl}/decisions` of
/// that same row's provider, under its account, with the row's id as the model. Responses are capped at
/// `stream_event_max_bytes`, and each call waits at most `http_timeout`. Each call's row goes to the
/// session archive `search` names.
pub fn open_backend(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    agent_dir: &Path,
    cwd: &Path,
    stream_event_max_bytes: usize,
    http_timeout: Duration,
) -> anyhow::Result<DecisionBackend> {
    if !decision.enabled {
        bail!(
            "decision.enabled is false: the decision model is disabled, so no decision call was made"
        );
    }
    let route = match decision.backend.as_str() {
        "model" => {
            let row = catalog::find(&decision.model, agent_dir)?;
            let accounts = decision_accounts(&row, agent_dir)?;
            Route::Catalog {
                row,
                accounts,
                thinking: thinking_level(&decision.thinking)?,
            }
        }
        "decisions" => {
            let row = catalog::find(&decision.model, agent_dir)?;
            let accounts = decision_accounts(&row, agent_dir)?;
            Route::Decisions { row, accounts }
        }
        other => bail!("decision.backend `{other}` names no decision backend"),
    };
    Ok(DecisionBackend {
        secrets: crate::secrets::for_session(secrets, agent_dir, cwd)?,
        route,
        timeout: http_timeout,
        stream_event_max_bytes,
        writer: decision_calls::DecisionWriter::new(&session_archive::archive_path(
            agent_dir,
            search.archive_path.as_deref(),
        )?),
        last_call: AtomicI64::new(0),
    })
}

/// `open_backend` as the boxed trait object a host hands a caller that names no concrete backend,
/// such as the archive pass's `open_judge`. The row and its effect go through the same backend.
pub fn open_judge(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    agent_dir: &Path,
    cwd: &Path,
    stream_event_max_bytes: usize,
    http_timeout: Duration,
) -> anyhow::Result<Box<dyn Judge>> {
    Ok(Box::new(open_backend(
        decision,
        secrets,
        search,
        agent_dir,
        cwd,
        stream_event_max_bytes,
        http_timeout,
    )?))
}

/// `open_judge` for the principles task: it runs on `decision.principles_backend` and
/// `decision.principles_model`, whatever `decision.backend` and `decision.model` say.
pub fn open_principles_judge(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    agent_dir: &Path,
    cwd: &Path,
    stream_event_max_bytes: usize,
    http_timeout: Duration,
) -> anyhow::Result<Box<dyn Judge>> {
    let mut principles = decision.clone();
    principles.backend = decision.principles_backend.clone();
    principles.model = decision.principles_model.clone();
    open_judge(&principles, secrets, search, agent_dir, cwd, stream_event_max_bytes, http_timeout)
}

/// `open_backend` for the principles task: it runs on `decision.principles_backend` and
/// `decision.principles_model`, whatever `decision.backend` and `decision.model` say.
pub fn open_principles_backend(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    agent_dir: &Path,
    cwd: &Path,
    stream_event_max_bytes: usize,
    http_timeout: Duration,
) -> anyhow::Result<DecisionBackend> {
    let mut principles = decision.clone();
    principles.backend = decision.principles_backend.clone();
    principles.model = decision.principles_model.clone();
    open_backend(&principles, secrets, search, agent_dir, cwd, stream_event_max_bytes, http_timeout)
}

/// The accounts the decision call draws its key from: the row's accounts resolved the way a route
/// resolves them, so a ranked login comes before the saved key. A row with no accounts keeps its own
/// credential command.
fn decision_accounts(row: &ModelRow, agent_dir: &Path) -> anyhow::Result<Vec<AccountRow>> {
    let loaded = frank_archive::accounts::load(agent_dir, None)?;
    let path = frank_archive::accounts::file_path(agent_dir)?;
    let step = route_step(row, &loaded.file, &path, now_ms())?;
    Ok(step.map(|step| step.accounts).unwrap_or_default())
}

/// The account a decision call draws from: the first of `accounts` not disabled now whose credential
/// reads, so a login that cannot read (refused) gives way to the saved key behind it, as a route call
/// does. `None` when no enabled account reads, or the row has no accounts.
async fn settled_account<'a>(
    row: &ModelRow,
    accounts: &'a [AccountRow],
) -> Result<Option<&'a AccountRow>, CallFailure> {
    let now = now_ms();
    let enabled: Vec<&'a AccountRow> = accounts
        .iter()
        .filter(|account| !account.is_disabled_at(now))
        .collect();
    for (index, &account) in enabled.iter().enumerate() {
        match api_key_for(row, Some(account)).await {
            Ok(_) => return Ok(Some(account)),
            Err(error)
                if index + 1 < enabled.len()
                    && error
                        .downcast_ref::<frank_ai::retry::ProviderError>()
                        .is_some_and(|failure| failure.code == FailureCode::CredentialRefused) => {}
            Err(error) => return Err(CallFailure::new("request", error)),
        }
    }
    Ok(None)
}
