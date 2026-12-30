//! The scripted provider (dev-only): answers each model request with the next reply of a script, so
//! a run can drive the real agent loop with no network. It is not a shipped provider. A test calls
//! `install` before its first request. A scripted build of `frank-cli` installs `ENTRY` through
//! `providers::install` before its first request, and the `scripted` api and its
//! `scripted/scripted-1` catalog row exist from then on.
//!
//! `FRANK_SCRIPTED_REPLIES` is either a JSON array of `AssistantMessage` or an object from a model
//! id to such an array, where a key of the form `lane:<name>` instead names a lane-keyed array:
//! a request whose `Context.conversation_key` matches that lane draws from it, whatever its model.
//! Mixed with a model key, the lane reel wins for a matching request and the model reel serves the
//! rest; a lane-only object has no fallback model reel, so an unmatched request fails naming its
//! model. For example, `{"lane:lane-a": [A1], "lane:lane-b": [B1], "scripted-1": [F]}` (each letter an
//! `AssistantMessage`) gives every request from lane-a A1 and from lane-b B1, and any other request
//! of model `scripted-1` F. The lane name is matched against the request's conversation key either
//! as its decimal (`lane:12345` for key 12345) or as a name the caller hashed into that key
//! (`prompt_cache_key(Some(name))`), so a session or lane name callers already pass to
//! `prompt_cache_key` names its script directly. A request with no key, or a key no `lane:` entry
//! names, draws from its model's reel exactly as an unkeyed fixture does. An object may mix model
//! and `lane:` keys, or carry only `lane:` keys. `examples/prove.rs` drives both shapes against the
//! public provider API: `prove keyed` interleaves two lanes on one model, `prove unkeyed` checks
//! the plain sequence. `FRANK_SCRIPTED_REPLIES_FILE`, when set, names a file holding that same JSON
//! and wins over `FRANK_SCRIPTED_REPLIES`: a script larger than one environment string (Linux caps a
//! string at 128 KiB) goes there. The script is read once per process, from the variable that is set.
//! Every shape is read once per process: an array is one script every model draws from; an
//! object gives each model its own counter, so a parent and its children can be scripted apart in
//! one process, and each `lane:` key its own counter apart from them. Live request `n` of a script
//! gets reply `n`; a request cancelled before its reply takes none. The catalog row is always present in a scripted build, so a daemon started without
//! either variable still serves it; a request with both unset fails and names them. The chat's model
//! list leaves the rows out of a process with both unset.
//! `FRANK_SCRIPTED_REPLY_PAUSE_MS`, read once per process, is a whole number of milliseconds each
//! reply waits before it returns, so a scratch test can send steers while a reply is in flight. A
//! cancelled request ends the wait and takes no reply. Unset or 0 means no pause.
//! `FRANK_SCRIPTED_DELTA_PAUSE_MS`, read once per process, is a whole number of milliseconds each
//! text or thinking block waits after every `TextDelta` or `ThinkingDelta`, so a long reply streams
//! over seconds the way a network provider's does and a client can sample it while it grows. Unset or 0 means no wait.
//! A reel entry of `{"hang": true}` in place of an `AssistantMessage` is a model call that never
//! answers: the request takes that entry, opens its inflight meter (`ledger.inflight`, as a network
//! provider does when it sends), and then waits until the caller cancels it. A cancelled hung request
//! ends as an aborted reply, as a cancelled pause does: the error event is streamed and the call is
//! recorded as aborted. A `lane:` reel keeps its counter across calls, so a lane restarted under
//! the same name (same conversation key) takes the entry after the hung one. Example:
//! `{"lane:lane-a": [{"hang": true}, A2]}` hangs lane-a's first request and answers its second with A2.
//! `FRANK_SCRIPTED_LOG`, when set, names a file that gets one JSON line per
//! request: the row's model id, the tool names the request carries, and each message's role.
//!
//! A text block streams the way a provider sends one: `TextStart`, a `TextDelta` per chunk, then
//! `TextEnd`, so a stream rule can match the text as it arrives and cut it. A thinking block streams
//! as `ThinkingStart`, a `ThinkingDelta` per chunk, then `ThinkingEnd`. A tool call streams the
//! same way: `ToolcallStart`, then `ToolcallDelta` per chunk of its arguments with a short pause
//! between them, then `ToolcallEnd`, so a client that draws a call while its arguments arrive has
//! something to draw.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use frank_ai::call;
use frank_ai::provider::{BoxFuture, Endpoint, Provider};
use frank_ai::registry::{self, ProviderEntry};
use frank_ai::stream::StreamOptions;
use frank_types::now_ms;
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Call, Context, Ledger, Message,
    Outcome, StopReason, ThinkingLevel, Usage, prompt_cache_key,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

mod stream;
use stream::stream_blocks;

const REPLIES_VAR: &str = "FRANK_SCRIPTED_REPLIES";
/// A file that holds the same script. It has no size limit of the environment's, so a run of many
/// held lanes names it instead; when set, it wins over `REPLIES_VAR`.
const REPLIES_FILE_VAR: &str = "FRANK_SCRIPTED_REPLIES_FILE";
const LOG_VAR: &str = "FRANK_SCRIPTED_LOG";
const REPLY_PAUSE_VAR: &str = "FRANK_SCRIPTED_REPLY_PAUSE_MS";
const DELTA_PAUSE_VAR: &str = "FRANK_SCRIPTED_DELTA_PAUSE_MS";

/// The rows the `scripted` api offers. A run picks between them by model id, so `scripted-1`
/// can hold a parent's script, `scripted-2` its children's and `scripted-3` a grandchild's. `scripted-4`
/// reasons (`reasoning = true`), so a magic keyword such as `ultrathink` can raise its level in a probe.
/// `baseUrl` is empty: this provider answers from its script and opens no connection, so a row names no endpoint.
const SCRIPTED_ROW: &str = r#"[[models]]
id = "scripted-1"
name = "Scripted"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-2"
name = "Scripted 2"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-3"
name = "Scripted 3"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-4"
name = "Scripted 4"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = true
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-5"
name = "Scripted 5"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-6"
name = "Scripted 6"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-7"
name = "Scripted 7"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-8"
name = "Scripted 8"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-9"
name = "Scripted 9"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-10"
name = "Scripted 10"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-11"
name = "Scripted 11"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-12"
name = "Scripted 12"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-13"
name = "Scripted 13"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]

[[models]]
id = "scripted-14"
name = "Scripted 14"
api = "scripted"
provider = "scripted"
baseUrl = ""
reasoning = false
input = ["text"]
cost = { input = 0.0, output = 0.0 }
contextWindow = 100000
maxTokens = 4096
credentialCommand = ["printf", "unused"]
"#;

/// The entry `install` registers: the `scripted` api.
pub static ENTRY: ProviderEntry = ProviderEntry {
    api: "scripted",
    provider: &Scripted,
    catalog_rows,
    listed,
};

/// Always the row. The catalog is read once per process, so a row gated on the variable would be
/// missing from any daemon started without it; the first request reads the variable instead.
fn catalog_rows() -> Option<&'static str> {
    Some(SCRIPTED_ROW)
}

/// The test models are offered in the model list only to a process that was given a script.
fn listed() -> bool {
    std::env::var_os(REPLIES_VAR).is_some() || std::env::var_os(REPLIES_FILE_VAR).is_some()
}

/// Installs the shipped providers and the scripted one, once per process. A second call returns
/// the first call's outcome, so every test of a binary can call it.
pub fn install() -> Result<()> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    INSTALLED
        .get_or_init(|| registry::install(&[&ENTRY]).map_err(|err| format!("{err:#}")))
        .clone()
        .map_err(|reason| anyhow!(reason))
}

/// The script, parsed on first use. A failed parse is kept, so every request reports it.
static SCRIPT: LazyLock<Result<Script, String>> = LazyLock::new(load_script);

/// The reply pause, read on first use. A malformed value is kept, so every request reports it.
static REPLY_PAUSE: LazyLock<Result<Duration, String>> =
    LazyLock::new(|| match std::env::var(REPLY_PAUSE_VAR) {
        Err(std::env::VarError::NotPresent) => Ok(Duration::ZERO),
        Err(err) => Err(format!("{REPLY_PAUSE_VAR}: {err}")),
        Ok(raw) => raw
            .parse::<u64>()
            .map(Duration::from_millis)
            .map_err(|err| format!("{REPLY_PAUSE_VAR} is not a whole number of ms: {err}")),
    });

/// The pause between two `TextDelta`s of a text block, read on first use. A malformed value is kept,
/// so every request reports it.
static DELTA_PAUSE: LazyLock<Result<Duration, String>> =
    LazyLock::new(|| match std::env::var(DELTA_PAUSE_VAR) {
        Err(std::env::VarError::NotPresent) => Ok(Duration::ZERO),
        Err(err) => Err(format!("{DELTA_PAUSE_VAR}: {err}")),
        Ok(raw) => raw
            .parse::<u64>()
            .map(Duration::from_millis)
            .map_err(|err| format!("{DELTA_PAUSE_VAR} is not a whole number of ms: {err}")),
    });

/// Every script the variable names, each with its own counters, so two models in one process cannot
/// take each other's replies.
struct Script {
    by_model: HashMap<String, Reel>,
    /// One reel per lane, from `lane:<name>` object keys, keyed by the name after `lane:`.
    by_lane: HashMap<String, Reel>,
    /// The one script every model draws from, from an array in the variable.
    shared: Option<Reel>,
}

/// One reel entry: a reply, or a request that never answers (`{"hang": true}`).
#[derive(Clone)]
enum Reply {
    Message(AssistantMessage),
    Hang,
}

#[derive(Default)]
struct Reel {
    replies: Vec<Reply>,
    /// Requests seen and replies handed out, counted whether or not a reply was left for them.
    counts: Mutex<(usize, usize)>,
}

impl Reel {
    /// Counts a request, cancelled or not, and answers with its number from one.
    fn request(&self) -> usize {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        counts.0 += 1;
        counts.0
    }

    /// The next reply. A cancelled request takes none, so the next live request still gets the next
    /// reply.
    fn take(&self) -> Result<Reply, String> {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let turn = counts.1;
        counts.1 += 1;
        let request = counts.0;
        self.replies.get(turn).cloned().ok_or_else(|| {
            format!(
                "scripted: {} replies for {request} requests",
                self.replies.len()
            )
        })
    }
}

struct Scripted;

impl Provider for Scripted {
    fn stream<'a>(
        &'a self,
        endpoint: Endpoint<'a>,
        _options: StreamOptions,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        Box::pin(async move { answer(endpoint, context, level, cancel, ledger, on_event).await })
    }
}

/// One reel entry: `{"hang": true}` is a request that never answers, anything else an assistant message.
fn parse_reply(entry: &Value) -> Result<Reply, serde_json::Error> {
    if entry
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.get("hang") == Some(&Value::Bool(true)))
    {
        return Ok(Reply::Hang);
    }
    serde_json::from_value(entry.clone()).map(Reply::Message)
}

/// The variable's shapes: an array of assistant messages every model draws from, or an object
/// from a model id to that model's own array and from `lane:<name>` to that lane's own array.
fn load_script() -> Result<Script, String> {
    let (var, raw) = match std::env::var_os(REPLIES_FILE_VAR) {
        Some(path) => (
            REPLIES_FILE_VAR,
            std::fs::read_to_string(&path).map_err(|err| {
                format!("{REPLIES_FILE_VAR} {}: {err}", Path::new(&path).display())
            })?,
        ),
        None => (
            REPLIES_VAR,
            std::env::var(REPLIES_VAR).map_err(|err| {
                format!("{REPLIES_VAR} or {REPLIES_FILE_VAR}: {err}")
            })?,
        ),
    };
    let value: Value =
        serde_json::from_str(&raw).map_err(|err| format!("{var} is not JSON: {err}"))?;
    let reel = |value: &Value, name: &str| -> Result<Reel, String> {
        let entries = value
            .as_array()
            .ok_or_else(|| format!("{var}{name} is not an array of assistant messages"))?;
        let replies = entries
            .iter()
            .map(parse_reply)
            .collect::<Result<Vec<Reply>, serde_json::Error>>()
            .map_err(|err| format!("{var}{name} is not an array of assistant messages: {err}"))?;
        Ok(Reel {
            replies,
            counts: Mutex::new((0, 0)),
        })
    };
    match &value {
        Value::Array(_) => Ok(Script {
            by_model: HashMap::new(),
            by_lane: HashMap::new(),
            shared: Some(reel(&value, "")?),
        }),
        Value::Object(models) => {
            let mut by_model = HashMap::new();
            let mut by_lane = HashMap::new();
            for (key, replies) in models {
                match key.strip_prefix("lane:") {
                    Some(lane) => {
                        by_lane.insert(lane.to_owned(), reel(replies, &format!(" {key}"))?);
                    }
                    None => {
                        by_model.insert(key.clone(), reel(replies, &format!(" {key}"))?);
                    }
                }
            }
            Ok(Script {
                by_model,
                by_lane,
                shared: None,
            })
        }
        _ => Err(format!(
            "{var} is an array of assistant messages, or an object from a model id to one"
        )),
    }
}

/// The `lane:` reel a conversation key names, if any: the lane name either parses as the key in
/// decimal, or hashes to it under `prompt_cache_key`, the digest a session owner sets as
/// `Context.conversation_key` (`crates/frank-types/src/hash.rs:83`).
fn lane_reel(script: &Script, conversation_key: u64) -> Option<&Reel> {
    if let Some(reel) = script.by_lane.get(&conversation_key.to_string()) {
        return Some(reel);
    }
    script
        .by_lane
        .iter()
        .find_map(|(lane, reel)| {
            (prompt_cache_key(Some(lane)) == Some(conversation_key)).then_some(reel)
        })
}

/// Whether the turn's latest message is a lane completion notice: the daemon sends it as a custom
/// message whose text is wrapped in `<system-notice>`.
fn is_completion_notice(context: &Context) -> bool {
    matches!(
        context.messages.last(),
        Some(Message::Custom(custom))
            if matches!(&custom.content, frank_types::UserMessageContent::Text(text)
                if text.trim_start().starts_with("<system-notice>"))
    )
}

/// The text-only answer to a completion notice: no task call, so the reel is not drawn from.
fn notice_reply(endpoint: &Endpoint<'_>) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContent::Text(frank_types::TextContent {
            text: "Noted.".to_owned(),
        })],
        api: endpoint.row.model.api.clone(),
        provider: endpoint.row.model.provider.clone(),
        model: endpoint.row.model.id.clone(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: now_ms(),
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}

async fn answer(
    endpoint: Endpoint<'_>,
    context: &Context,
    level: ThinkingLevel,
    cancel: &CancellationToken,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Result<AssistantMessage> {
    let script = match &*SCRIPT {
        Ok(script) => script,
        Err(reason) => bail!("scripted: {reason}"),
    };
    let model = endpoint.row.model.id.as_str();
    let model_reel = match &script.shared {
        Some(reel) => Some(reel),
        None => script.by_model.get(model).or_else(|| {
            let full = format!("{}/{model}", endpoint.row.model.provider);
            script.by_model.get(&full)
        }),
    };
    // A lane-keyed reel replaces the model reel when the request's conversation key names it;
    // otherwise the model reel stands, exactly as an unkeyed fixture behaves.
    let reel = context
        .conversation_key
        .and_then(|key| lane_reel(script, key))
        .or(model_reel)
        .ok_or_else(|| anyhow!("scripted: no replies for model {model}"))?;
    let _request = reel.request();
    if let Some(path) = std::env::var_os(LOG_VAR) {
        log_request(Path::new(&path), model, level, context)?;
    }
    let record = call::begin(
        &endpoint.row.model,
        endpoint.account,
        ledger.purpose,
        ledger.attempt,
        context,
    );
    let pause = match &*REPLY_PAUSE {
        Ok(pause) => *pause,
        Err(reason) => bail!("scripted: {reason}"),
    };
    let cancelled = cancel.is_cancelled()
        || (!pause.is_zero()
            && cancel
                .run_until_cancelled(tokio::time::sleep(pause))
                .await
                .is_none());
    if cancelled {
        return Ok(aborted(&endpoint, record, ledger, on_event));
    }
    let delta_pause = match &*DELTA_PAUSE {
        Ok(pause) => *pause,
        Err(reason) => bail!("scripted: {reason}"),
    };
    // A lane completion notice is answered in text, and it leaves the reel for the next real turn.
    let mut reply = if is_completion_notice(context) {
        notice_reply(&endpoint)
    } else {
        match reel.take().map_err(|reason| anyhow!(reason))? {
            Reply::Message(message) => message,
            Reply::Hang => {
                // The request is sent and never answered: its meter reads open, as a real send's
                // does. It ends only when the caller cancels it, as an aborted request.
                if let Some(meter) = ledger.inflight.as_deref() {
                    meter.begin(0);
                }
                cancel.cancelled().await;
                return Ok(aborted(&endpoint, record, ledger, on_event));
            }
        }
    };
    // An `HTTP <status>: <body>` error line becomes the ProviderError a real provider returns,
    // streaming any content the reply carries first, so a script can drive the route's failover.
    // Any other error line keeps the reply's own stop reason.
    if reply.stop_reason == StopReason::Error
        && let Some(text) = &reply.error_message
        && let Some(rest) = text.strip_prefix("HTTP ")
        && let Some((status_text, body)) = rest.split_once(':')
        && let Ok(status) = status_text.trim().parse::<u16>()
    {
        let body = body.trim();
        let mut code = frank_types::classify_status(status, body);
        if code == frank_types::FailureCode::Rejected
            && let Some(transient) = frank_types::transient_code(body)
        {
            code = transient;
        }
        let error: anyhow::Error = frank_ai::retry::ProviderError {
            code,
            message: format!(
                "model '{}' request failed (HTTP {status}): {body}",
                reply.model
            ),
            retry_after: None,
            no_retry: false,
        }
        .into();
        // A reply that carries content streams it before the error, as a client shows the part
        // that arrived before the failure.
        if !reply.content.is_empty() {
            let _ = stream_blocks(&reply, cancel, delta_pause, on_event).await;
        }
        // The failed attempt is a call a real provider would record, so stamp and push it the way
        // openai_completions does for a non-2xx answer.
        let mut record = record;
        record.http_status = Some(status);
        call::failed(&mut record, cancel.is_cancelled(), &error);
        ledger.push(record);
        return Err(error);
    }
    if reply.stop_reason == StopReason::Refusal {
        let detail = reply.error_message.clone().unwrap_or_else(|| {
            "the provider stopped this turn (content_filter). Send another prompt, or start a fresh session."
                .to_owned()
        });
        reply.error_message = Some(frank_types::refusal_line(&reply.model, &detail));
    }
    if let Some(cut) = stream_blocks(&reply, cancel, delta_pause, on_event).await {
        on_event(AssistantMessageEvent::Error {
            reason: StopReason::Aborted,
            error: cut.clone(),
        });
        let mut record = record;
        call::replied(&mut record, &endpoint.row.model, &cut, 200);
        finish(record, &cut, Outcome::Aborted, ledger);
        return Ok(cut);
    }
    on_event(AssistantMessageEvent::Done {
        reason: reply.stop_reason,
        message: reply.clone(),
    });
    // A real provider stamps cost and its source through call::replied; the index reads them, so
    // a scripted cost has to reach the same fields to count against the spend ceiling.
    let mut record = record;
    call::replied(&mut record, &endpoint.row.model, &reply, 200);
    finish(record, &reply, Outcome::Ok, ledger);
    Ok(reply)
}

/// The end of a cancelled request: an aborted error event, the call recorded as aborted, and that message
/// as the reply.
fn aborted(
    endpoint: &Endpoint<'_>,
    record: Call,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> AssistantMessage {
    let message = AssistantMessage {
        content: Vec::new(),
        api: endpoint.row.model.api.clone(),
        provider: endpoint.row.model.provider.clone(),
        model: endpoint.row.model.id.clone(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Aborted,
        error_message: Some("request aborted".to_owned()),
        timestamp: now_ms(),
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    };
    on_event(AssistantMessageEvent::Error {
        reason: StopReason::Aborted,
        error: message.clone(),
    });
    finish(record, &message, Outcome::Aborted, ledger);
    message
}

fn finish(mut record: Call, message: &AssistantMessage, outcome: Outcome, ledger: &mut Ledger<'_>) {
    record.usage = message.usage.clone();
    record.stop_reason = Some(message.stop_reason);
    record.outcome = outcome;
    record.model_served = message.response_model.clone();
    record.context.used = message.usage.total_tokens;
    record.timing.done_ms = Some(now_ms());
    ledger.push(record);
}

fn log_request(path: &Path, model: &str, level: ThinkingLevel, context: &Context) -> Result<()> {
    let tools: Vec<&str> = context
        .tools
        .iter()
        .flatten()
        .map(|tool| tool.name.as_str())
        .collect();
    let roles = context
        .messages
        .iter()
        .map(role)
        .collect::<Result<Vec<String>>>()?;
    let line = json!({"model": model, "api": "scripted", "thinking": level.name(), "tools": tools, "roles": roles});
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("scripted: opening {}", path.display()))?;
    writeln!(file, "{line}").with_context(|| format!("scripted: writing {}", path.display()))?;
    Ok(())
}

/// The wire name of a message's role, read from its serde form.
fn role(message: &Message) -> Result<String> {
    let value = serde_json::to_value(message)?;
    let role = value
        .get("role")
        .and_then(Value::as_str)
        .context("scripted: message has no role tag")?;
    Ok(role.to_owned())
}
