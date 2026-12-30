//! The `web_search` tool: one one-shot call to a catalog row that searches the web, by itself or through its `hostedTools`, then the
//! https sources its reply names. The call is one `stream`
//! and the ledger is discarded. The reply is cut to https citations here. A row whose `hostedTools` is empty fails the run before any request, and an anthropic-messages hosted row whose reply carries no `web_sources` refuses the call: without a search the citations would be model recall.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use frank_ai::accounts::{AccountsFile, CooldownPolicy};
use frank_ai::cache::{CacheOptions, CacheRetention};
use frank_ai::catalog::{self, ModelRow};
use frank_ai::provider::Endpoint;
use frank_ai::stream::{StreamOptions, ThinkingBudgets, stream};
use frank_archive::accounts;
use frank_settings::Settings;
use frank_settings::providers::AccountsSettings;
use frank_settings::web::WebSearchSettings;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{
    AssistantContent, Context, JsonObject, Ledger, Message, ModelKey, Purpose, StopReason,
    ThinkingLevel, Tool, UserMessage, UserMessageContent, WebSource,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use frank_tool_api::output::text_result;
use frank_tool_api::untrusted;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("web_search");

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn entry<C: AsRef<WebSearchSettings> + AsRef<Settings>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<WebSearchSettings> + AsRef<Settings>, H>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let settings: &WebSearchSettings = env.config.as_ref();
    if !settings.offered() {
        return Ok(None);
    }
    let global: &Settings = env.config.as_ref();
    let loaded = accounts::load(
        env.agent_dir,
        accounts::auth_dir(global.auth_dir.as_deref()),
    )?;
    let cooldown = global.get::<AccountsSettings>().cooldown_policy();
    let Some(model) = SearchModel::new(
        settings,
        env.agent_dir,
        stream_options(global),
        &global.disabled_providers,
        Arc::new(loaded.file),
        cooldown,
    ) else {
        return Ok(None);
    };
    Ok(WebSearchTool::new(&model)?.map(|tool| ToolDefinition {
        tool: Box::new(tool),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

/// The provider settings one search call streams with, read from the settings a run loaded.
fn stream_options(settings: &Settings) -> StreamOptions {
    let budgets = settings.get::<frank_settings::providers::ThinkingBudgets>();
    StreamOptions {
        json_object: false,
        fast_mode: false,
        cache: CacheOptions {
            retention: settings.cache_retention,
            message_window: settings.cache_message_window,
        },
        idle: settings.idle_timeout(),
        stream_event_max_bytes: settings.http_stream_event_max_bytes,
        thinking: ThinkingBudgets {
            minimal: budgets.minimal,
            low: budgets.low,
            medium: budgets.medium,
            high: budgets.high,
            progress_updates: false,
        },
    }
}

pub(crate) const PROMPT_SNIPPET: &str = "Search the web and list cited https sources";

const TOOL_NAME: &str = "web_search";

const SEARCH_SYSTEM: &str = "Search the web for the user's query. Reply with only the sources you found, one per line: the page title, one space, then the page's full https URL. Write nothing else.";

const TRAILING: &[char] = &['.', ',', ';', ':', ')', '>', ']', '}', '"', '\''];

const RECENCY_ERROR: &str = "web_search recency must be day, week, month or year";

#[derive(Clone, Copy)]
enum Recency {
    Day,
    Week,
    Month,
    Year,
}

impl Recency {
    const ALL: [Recency; 4] = [Recency::Day, Recency::Week, Recency::Month, Recency::Year];

    fn word(self) -> &'static str {
        match self {
            Recency::Day => "day",
            Recency::Week => "week",
            Recency::Month => "month",
            Recency::Year => "year",
        }
    }
}

/// The search row and the options its one-shot calls share. `None` unless `WebSearchSettings::offered`
/// holds: the only rule that keeps the tool out of the offer.
pub(crate) struct SearchModel<'a> {
    settings: &'a WebSearchSettings,
    agent_dir: &'a Path,
    options: StreamOptions,
    disabled: &'a [String],
    accounts: Arc<AccountsFile>,
    cooldown: CooldownPolicy,
}

impl<'a> SearchModel<'a> {
    pub(crate) fn new(
        settings: &'a WebSearchSettings,
        agent_dir: &'a Path,
        options: StreamOptions,
        disabled: &'a [String],
        accounts: Arc<AccountsFile>,
        cooldown: CooldownPolicy,
    ) -> Option<Self> {
        if !settings.offered() {
            return None;
        }
        Some(Self {
            settings,
            agent_dir,
            accounts,
            cooldown,
            options: StreamOptions {
                json_object: false,
                fast_mode: false,
                cache: CacheOptions {
                    retention: Some(CacheRetention::None),
                    message_window: 0,
                },
                ..options
            },
            disabled,
        })
    }
}

/// One configured search row, in the order `webSearch.model` named it. A source that cannot
/// search is kept as `Skipped` so its reason is still reported if every source fails, without
/// dropping the remaining entries from the order.
enum SearchSource {
    Ready(ModelRow),
    Skipped { key: String, reason: String },
}

pub(crate) struct WebSearchTool {
    sources: Vec<SearchSource>,
    configured: Vec<String>,
    options: StreamOptions,
    limit: u64,
    timeout: Duration,
    definition: Tool,
    accounts: Arc<AccountsFile>,
    agent_dir: PathBuf,
    cooldown: CooldownPolicy,
    disabled: Vec<String>,
}

impl WebSearchTool {
    /// A switched-off provider closes the tool, it does not fail the lane.
    pub(crate) fn new(model: &SearchModel<'_>) -> Result<Option<Self>> {
        let settings = model.settings;
        let limit = settings.limit.max(1);
        let configured: Vec<String> = settings.model.clone();
        let sources = if let [id] = configured.as_slice() {
            // The one-entry path keeps the exact scalar construction behavior.
            let row = catalog::find(id, model.agent_dir).context("webSearch.model")?;
            let key = row.model.key();
            if accounts::is_off(&row, model.disabled) {
                return Ok(None);
            }
            if row.model.hosted_tools.is_empty() {
                bail!(
                    "web_search cannot search on {key}: the row declares no hostedTools. Set webSearch.model to a row that declares hostedTools ({})",
                    searchable_rows(model.agent_dir)
                );
            }
            vec![SearchSource::Ready(row)]
        } else {
            // Multiple (or no) entries: resolve in order, skipping unusable rows so later ones
            // still get tried and every configured entry is named if nothing succeeds.
            configured
                .iter()
                .map(|id| match catalog::find(id, model.agent_dir) {
                    Err(error) => SearchSource::Skipped {
                        key: id.clone(),
                        reason: format!("{error:#}"),
                    },
                    Ok(row) => {
                        let key = row.model.key();
                        if accounts::is_off(&row, model.disabled) {
                            SearchSource::Skipped {
                                key: id.clone(),
                                reason: format!("{key} is switched off in disabledProviders"),
                            }
                        } else if row.model.hosted_tools.is_empty() {
                            SearchSource::Skipped {
                                key: id.clone(),
                                reason: format!(
                                    "{key} declares no hostedTools; set webSearch.model to a row that declares hostedTools ({})",
                                    searchable_rows(model.agent_dir)
                                ),
                            }
                        } else {
                            SearchSource::Ready(row)
                        }
                    }
                })
                .collect()
        };
        Ok(Some(Self {
            sources,
            configured,
            options: model.options,
            accounts: Arc::clone(&model.accounts),
            agent_dir: model.agent_dir.to_path_buf(),
            cooldown: model.cooldown,
            disabled: model.disabled.to_vec(),
            limit,
            timeout: Duration::from_secs(settings.timeout_secs.max(1)),
            definition: definition(limit),
        }))
    }

    /// A list of sources takes its own timeout per attempt instead of one outer tool timeout.
    fn multiple(&self) -> bool {
        self.configured.len() != 1
    }

    async fn run(&self, args: &JsonObject, cancel: &CancellationToken) -> Result<AgentToolResult> {
        let query = parse_query(args)?;
        let recency = parse_recency(args)?;
        let limit = parse_limit(args, self.limit)?;
        if !self.multiple()
            && let [SearchSource::Ready(row)] = self.sources.as_slice()
        {
            let found = self.attempt(row, &query, recency, limit, cancel).await?;
            return Ok(text_result(untrusted::wrap(
                "web search results",
                &render(&found),
            )));
        }
        let mut failures: Vec<String> = Vec::with_capacity(self.configured.len());
        for (key, source) in self.configured.iter().zip(&self.sources) {
            if cancel.is_cancelled() {
                bail!("web_search cancelled");
            }
            match source {
                SearchSource::Skipped { key, reason } => {
                    failures.push(format!("{key}: {reason}"));
                }
                SearchSource::Ready(row) => {
                    let attempt_cancel = cancel.child_token();
                    let work = self.attempt(row, &query, recency, limit, &attempt_cancel);
                    let outcome = match tokio::time::timeout(self.timeout, work).await {
                        Ok(result) => result,
                        Err(_) => {
                            // Cancel the hung attempt so it cannot hold accounts or block the next one.
                            attempt_cancel.cancel();
                            Err(anyhow!("timed out after {}s", self.timeout.as_secs()))
                        }
                    };
                    if cancel.is_cancelled() {
                        bail!("web_search cancelled");
                    }
                    match outcome {
                        Ok(found) => {
                            return Ok(text_result(format!(
                                "Searched with {}\n{}",
                                row.model.key(),
                                untrusted::wrap("web search results", &render(&found))
                            )));
                        }
                        Err(error) => {
                            failures
                                .push(format!("{key}: {}", source_reason(&error, &row.model.key())));
                        }
                    }
                }
            }
        }
        bail!("web_search failed on every source: {}", failures.join("; "));
    }

    /// One source's full path: the one-shot call, the hosted-search guard, and the citation cut.
    async fn attempt(
        &self,
        row: &ModelRow,
        query: &str,
        recency: Option<Recency>,
        limit: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<Citation>> {
        let key = row.model.key();
        let (text, sources) = self.ask(row, query, recency, cancel).await?;
        // web_sources arrive only from an anthropic-messages hosted search; on other apis an empty
        // list says nothing, and the declared hosted tool decides.
        if sources.is_empty() && row.model.api == "anthropic-messages" {
            bail!(
                "web_search on {key}: the hosted search returned no web_sources, so no search ran; its citations would be model recall",
            );
        }
        let found = citations(&text, &sources, limit);
        if found.is_empty() {
            bail!("web_search returned no https citations");
        }
        Ok(found)
    }

    async fn ask(
        &self,
        row: &ModelRow,
        query: &str,
        recency: Option<Recency>,
        cancel: &CancellationToken,
    ) -> Result<(String, Vec<WebSource>)> {
        let mut route = accounts::route_for_row(
            row,
            &self.accounts,
            &self.agent_dir,
            None,
            self.cooldown,
            &self.disabled,
        )?;
        route.repick();
        route.settle_credential().await.map_err(|error| anyhow!("web_search on {}: {error}", row.model.key()))?;
        let (row, account) = route.current();
        let key = row.model.key();
        let text = match recency {
            Some(recency) => format!("{query} recency:{}", recency.word()),
            None => query.to_owned(),
        };
        let context = Context {
            system_prompt: Some(SEARCH_SYSTEM.to_owned()),
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text(text),
                timestamp: frank_types::now_ms(),
            })],
            tools: None,
            ..Default::default()
        };
        let mut calls = Vec::new();
        let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
        let reply = stream(
            Endpoint { row, account },
            self.options,
            &context,
            ThinkingLevel::Off,
            cancel,
            &mut ledger,
            &mut |_| {},
        )
        .await
        .map_err(|error| anyhow!("web_search on {key}: {error}"))?;

        match reply.stop_reason {
            StopReason::Error | StopReason::Aborted => bail!(
                "web_search on {key}: {}",
                reply.error_message.as_deref().unwrap_or("Unknown error")
            ),
            StopReason::Length => bail!("web_search on {key}: generation hit the token cap"),
            _ => {}
        }
        if reply
            .content
            .iter()
            .any(|block| matches!(block, AssistantContent::ToolCall(_)))
        {
            bail!("web_search on {key}: the search row called a tool");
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
        Ok((text, reply.web_sources))
    }
}

/// The reason to name next to a failed source, without repeating `web_search on key:`.
fn source_reason(error: &anyhow::Error, key: &ModelKey) -> String {
    let text = format!("{error:#}");
    let prefix = format!("web_search on {key}: ");
    text.strip_prefix(&prefix).unwrap_or(&text).to_owned()
}

impl AgentTool for WebSearchTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn timeout(&self) -> Option<Duration> {
        if self.multiple() {
            None
        } else {
            Some(self.timeout)
        }
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, cancel))
    }
}

/// The catalog rows that declare `hostedTools`, as `provider/id`, for the refusal line.
fn searchable_rows(agent_dir: &Path) -> String {
    let names = catalog::load_merged(agent_dir)
        .map(|rows| {
            rows.iter()
                .filter(|row| !row.model.hosted_tools.is_empty())
                .map(|row| row.model.key().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if names.is_empty() {
        "none in the catalog".to_owned()
    } else {
        names.join(", ")
    }
}

fn definition(limit: u64) -> Tool {
    let words = Recency::ALL.map(Recency::word);
    let limit_help = format!("Most sources to return. A larger value is clamped to {limit}.");
    Tool {
        name: TOOL_NAME.to_owned(),
        description: format!(
            "Search the web for a query. Returns at most {limit} sources, one per line as `TITLE https://...`. Only https sources are kept, so no page text comes back. Use webfetch to read one."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "minLength": 1,
                    "description": "What to search for.",
                },
                "recency": {
                    "type": "string",
                    "enum": words,
                    "description": "Only sources from within this period.",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": limit_help,
                },
            },
            "required": ["query"],
        }),
    }
}

fn parse_query(args: &JsonObject) -> Result<String> {
    args.get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("web_search needs a query"))
}

fn parse_recency(args: &JsonObject) -> Result<Option<Recency>> {
    let Some(value) = args.get("recency").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    value
        .as_str()
        .and_then(|word| {
            Recency::ALL
                .into_iter()
                .find(|recency| recency.word() == word)
        })
        .map(Some)
        .ok_or_else(|| anyhow!(RECENCY_ERROR))
}

fn parse_limit(args: &JsonObject, cap: u64) -> Result<u64> {
    let Some(value) = args.get("limit").filter(|value| !value.is_null()) else {
        return Ok(cap);
    };
    let requested = value
        .as_i64()
        .ok_or_else(|| anyhow!("web_search limit must be a whole number"))?;
    Ok(requested.max(1).unsigned_abs().min(cap))
}

/// One https source: the candidate text as the reply wrote it, and its host.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpsUrl {
    text: String,
    host: String,
}

impl HttpsUrl {
    fn parse(text: &str) -> Option<Self> {
        let url = Url::parse(text).ok()?;
        if url.scheme() != "https" {
            return None;
        }
        let host = url.host_str().filter(|host| !host.is_empty())?.to_owned();
        Some(Self {
            text: text.to_owned(),
            host,
        })
    }
}

/// A source's page title, as one line of text that holds no URL.
struct Title(String);

impl Title {
    fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text.contains(['\r', '\n']) || has_scheme(text) {
            return None;
        }
        Some(Self(text.to_owned()))
    }
}

struct Citation {
    title: Title,
    url: HttpsUrl,
}

/// Up to `limit` citations: the reply's own https sources first, in the order it gave them, then one
/// per line of `text` that holds an https URL. The sources come first because the search returned
/// them as structured data, while the prose may repeat them or add none. A repeated URL keeps its
/// first entry.
fn citations(text: &str, sources: &[WebSource], limit: u64) -> Vec<Citation> {
    let mut found: Vec<Citation> = Vec::new();
    for source in sources {
        if found.len() as u64 >= limit {
            break;
        }
        let Some(url) = HttpsUrl::parse(&source.url) else {
            continue;
        };
        let Some(title) = Title::parse(&source.title).or_else(|| Title::parse(&url.host)) else {
            continue;
        };
        if !found.iter().any(|kept| kept.url == url) {
            found.push(Citation { title, url });
        }
    }
    for line in text.lines() {
        if found.len() as u64 >= limit {
            break;
        }
        let Some(citation) = citation(line) else {
            continue;
        };
        if !found.iter().any(|kept| kept.url == citation.url) {
            found.push(citation);
        }
    }
    found
}

fn citation(line: &str) -> Option<Citation> {
    let spans = url_spans(line);
    let url = spans
        .iter()
        .find_map(|&(start, end)| HttpsUrl::parse(line[start..end].trim_end_matches(TRAILING)))?;
    let mut rest = String::with_capacity(line.len());
    let mut cursor = 0;
    for &(start, end) in &spans {
        rest.push_str(&line[cursor..start]);
        cursor = end;
    }
    rest.push_str(&line[cursor..]);
    let words = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = Title::parse(strip_marker(&words)).or_else(|| Title::parse(&url.host))?;
    Some(Citation { title, url })
}

/// Byte ranges of every `http://` or `https://` token in `line`. A token runs to the next
/// whitespace.
fn url_spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        if scheme_len(&bytes[start..]) == 0 {
            let Some(ch) = line[start..].chars().next() else {
                break;
            };
            start += ch.len_utf8();
            continue;
        }
        let end = line[start..]
            .find(char::is_whitespace)
            .map_or(line.len(), |offset| start + offset);
        spans.push((start, end));
        start = end;
    }
    spans
}

fn scheme_len(bytes: &[u8]) -> usize {
    if bytes
        .get(..8)
        .is_some_and(|head| head.eq_ignore_ascii_case(b"https://"))
    {
        8
    } else if bytes
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case(b"http://"))
    {
        7
    } else {
        0
    }
}

fn has_scheme(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).any(|index| scheme_len(&bytes[index..]) > 0)
}

/// Drops a leading `N.`, `-` or `*` list marker.
fn strip_marker(text: &str) -> &str {
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let stripped = if digits > 0 {
        text[digits..].strip_prefix('.')
    } else {
        text.strip_prefix('-').or_else(|| text.strip_prefix('*'))
    };
    stripped.unwrap_or(text).trim_start()
}

fn render(found: &[Citation]) -> String {
    found
        .iter()
        .map(|citation| format!("{} {}", citation.title.0, citation.url.text))
        .collect::<Vec<_>>()
        .join("\n")
}
