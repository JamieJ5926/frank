use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub summary_tokens: u64,
    pub threshold_percent: i64,
    pub length_stop_percent: i64,
    pub threshold_tokens: i64,
    pub lane_threshold_tokens: i64,
    pub keep_recent_tokens: u64,
    pub summary: String,
    pub summary_model: String,
    pub lane_summary_model: String,
    pub summary_thinking: String,
    pub user_excerpt_chars: usize,
    pub assistant_excerpt_chars: usize,
    pub tool_args_excerpt_chars: usize,
    pub result_excerpt_chars: usize,
    pub counter_reserve_chars: usize,
    pub prune_tool_results: bool,
    pub prune_keep_chars: usize,
    pub prune_before_turns: usize,
    pub prune_min_percent: u64,
    pub idle_secs: u64,
    pub idle_threshold_tokens: u64,
}

impl Group for CompactionSettings {
    type Doc = Settings;
    const KEY: &'static str = "compaction";
    const ROWS: &'static [SettingMeta] = COMPACTION_ROWS;
    /// Compaction defaults. `summary` is `extractive` or `llm`; any other value fails the settings load.
    const DEFAULTS: &'static str = r#"enabled = true
reserveTokens = 16384
summaryTokens = 0
thresholdPercent = -1
lengthStopPercent = 99
thresholdTokens = -1
laneThresholdTokens = -1
keepRecentTokens = 20000
# How a compaction summary is written: `extractive` lists each turn's opening text with no model
# call, `llm` asks the model to write it. Any other value fails the settings load.
summary = "extractive"
# The model an `llm` summary runs on, as `provider/id` or `@alias`. Empty runs it on the session's model.
summaryModel = ""
laneSummaryModel = ""
# The thinking level an `llm` summary runs at: off, minimal, low, medium, high, xhigh or max. Empty runs it at the session's own level.
summaryThinking = ""
# Characters of each user message kept in an `extractive` summary.
userExcerptChars = 240
# Characters of each assistant message kept in an `extractive` summary.
assistantExcerptChars = 240
# Characters of each tool call's arguments kept in an `extractive` summary.
toolArgsExcerptChars = 240
# Characters of each tool result kept in an `extractive` summary.
resultExcerptChars = 200
# Characters an `extractive` summary holds back for its message counter and file lists.
counterReserveChars = 384
# Shorten old tool results in the live context before compaction. The session file keeps the full text.
pruneToolResults = false
# Characters of each pruned tool result kept in the live context.
pruneKeepChars = 2000
# Tool results from turns older than this many turns are pruned from the live context.
pruneBeforeTurns = 10
# The share of the prompt, in percent, a prune must free to stand in for a compaction.
pruneMinPercent = 10
# Seconds a loaded chat must sit idle before the daemon compacts it with nobody waiting. 0 turns this off; 300 is the suggested value.
idleSecs = 0
# The context size, in tokens, an idle chat must reach before its idle compaction runs.
idleThresholdTokens = 200000
"#;
}

/// The `/tree` branch summary, from the `[branchSummary]` settings table. Pi `settings-defaults.ts`
/// `branchSummary` (`packages/coding-agent/src/core/settings-defaults.ts:13-16`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BranchSummarySettings {
    pub skip_prompt: bool,
    pub reserve_tokens: u64,
    pub max_tokens: u64,
}

impl Group for BranchSummarySettings {
    type Doc = Settings;
    const KEY: &'static str = "branchSummary";
    const ROWS: &'static [SettingMeta] = BRANCH_SUMMARY_ROWS;
    /// The `/tree` branch summary defaults. Pi `settings-defaults.ts` `branchSummary`
    /// (packages/coding-agent/src/core/settings-defaults.ts:13-16@746d995). `reserveTokens` is the
    /// room kept for the reply when the abandoned messages are fitted to the window; zero keeps them all.
    /// `maxTokens` zero uses the model row's maxTokens.
    const DEFAULTS: &'static str = r#"skipPrompt = false
reserveTokens = 16384
maxTokens = 0
"#;
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub max_episode_retries: u32,
    pub base_delay_ms: u64,
    pub max_agent_delay_ms: u64,
    pub jitter_percent: u32,
    pub outage_wait_secs: u64,
    pub outage_probe_ms: u64,
}

impl Group for RetrySettings {
    type Doc = Settings;
    const KEY: &'static str = "retry";
    const ROWS: &'static [SettingMeta] = BACKOFF_ROWS;
    /// Retry defaults. The cap on one wait is pi's DEFAULT_MAX_AGENT_RETRY_DELAY_MS (60_000) in
    /// settings-defaults.ts@746d995.
    const DEFAULTS: &'static str = r#"enabled = true
maxRetries = 3
maxEpisodeRetries = 8
baseDelayMs = 2000
maxAgentDelayMs = 60000
jitterPercent = 20
# Seconds one model call waits for its provider to answer a probe once the retries are spent on a dropped network.
outageWaitSecs = 1800
# Milliseconds between the daemon's probes of a provider that lanes wait on.
outageProbeMs = 10000
"#;
}

impl RetrySettings {
    /// The retry policy the agent loop runs with, built from the retry keys the loop reads.
    pub fn policy(&self) -> RetryPolicy {
        RetryPolicy {
            enabled: self.enabled,
            max_retries: self.max_retries,
            max_episode_retries: self.max_episode_retries,
            base_delay_ms: self.base_delay_ms,
            max_delay_ms: self.max_agent_delay_ms,
            jitter_percent: self.jitter_percent,
            outage_wait_secs: self.outage_wait_secs,
        }
    }
}

/// The `[session]` settings table: how session titles are cut.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSettings {
    pub title_max_chars: usize,
    pub record_request_context: bool,
    pub max_consecutive_bad_replies: usize,
    pub bad_reply_nudge: bool,
    pub max_pause_continuations: usize,
    pub parse_min_bytes: usize,
    pub parse_max_workers: std::num::NonZeroUsize,
    pub claim_lease_wait_secs: u64,
}

impl Group for SessionSettings {
    type Doc = Settings;
    const KEY: &'static str = "session";
    const ROWS: &'static [SettingMeta] = SESSION_ROWS;
    /// Session titles: `/name`, `/title` and `--name` cut the text to this many characters.
    const DEFAULTS: &'static str = r#"titleMaxChars = 120
recordRequestContext = false
maxConsecutiveBadReplies = 4
badReplyNudge = false
maxPauseContinuations = 8
# Session files at least this many bytes parse their body lines on several threads.
parseMinBytes = 1048576
# Most threads one session file parse uses. Zero is refused at load.
parseMaxWorkers = 8
# Seconds a session's first write waits for another holder's write lease on the file of its id.
claimLeaseWaitSecs = 2
"#;
}

/// The `[history]` settings table: how many matches the history search returns.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistorySettings {
    pub max_results: usize,
}

impl Group for HistorySettings {
    type Doc = Settings;
    const KEY: &'static str = "history";
    const ROWS: &'static [SettingMeta] = HISTORY_ROWS;
    /// `history_search`: the rows one call returns when it names no `limit`.
    const DEFAULTS: &'static str = r#"maxResults = 10
"#;
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "compaction.enabled",
        category: Category::Context,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Compact a long session automatically when it nears the model's context window.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.reserveTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "16384",
        doc: "Decides when compaction starts: the context window minus this many tokens, where the reserve is at most half the window. It also sizes the extractive summary and the carried-context block; an llm summary's reply is capped by compaction.summaryTokens.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.summaryTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "0",
        doc: "Largest reply, in tokens, the summary call may write, thinking included. 0 uses the model row's maxTokens.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.thresholdPercent",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "-1",
        doc: "Percentage of the context window that lowers the compaction trigger, but never below `compaction.keepRecentTokens` plus twice the reserve. -1 disables this threshold.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.lengthStopPercent",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "99",
        doc: "Percentage of the context window that a length-stopped reply must fill, with its output below maxTokens, before the reply is compacted and sent again. 1 to 100.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.thresholdTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "-1",
        doc: "Absolute token threshold for compaction. -1 disables this threshold.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.laneThresholdTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "-1",
        doc: "Absolute token threshold a lane compacts at. A seat's compactionThresholdTokens, when set, replaces it for that seat; the catalog row's compaction_threshold_tokens and the context window minus compaction.reserveTokens still cap it, and compaction.thresholdTokens still caps every session. A seat with no value keeps the lane-wide line. -1 disables this threshold.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.keepRecentTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "20000",
        doc: "Recent tokens kept without summarizing, capped at half the trigger so the kept tail stays under it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.summary",
        category: Category::Context,
        ty: SettingTy::Enum(&["extractive", "llm"]),
        default: "extractive",
        doc: "How a compaction summary is written. `extractive` lists each turn's opening text with no model call. `llm` asks the model to write the summary.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.summaryModel",
        category: Category::Context,
        ty: SettingTy::Str,
        default: "",
        doc: "The model an `llm` compaction summary runs on, as a catalog row (`provider/id`) or a `@alias`. Empty runs it on the session's model. A set selector that cannot take effect is refused instead of serving another model: a row that cannot route fails naming this key, the selector and the reason, and a non-empty value with `compaction.summary` not `llm` is refused the same way.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.laneSummaryModel",
        category: Category::Context,
        ty: SettingTy::Str,
        default: "",
        doc: "The model a lane's `llm` compaction summary runs on, as a catalog row (`provider/id`) or a `@alias`. Empty runs it on the lane's own model. A set selector that cannot take effect — `compaction.summary` not `llm`, or a row that cannot route — is refused with an error naming this key, the selector and the reason, rather than leaving the lane on its own model; a lane's handoff (the `new_context` tool) keeps the lane's own model too.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.summaryThinking",
        category: Category::Context,
        ty: SettingTy::Str,
        default: "",
        doc: "The thinking level an `llm` compaction summary runs at. Empty runs it at the session's own thinking level.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.userExcerptChars",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "240",
        doc: "Characters of each user message kept in an `extractive` summary.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.assistantExcerptChars",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "240",
        doc: "Characters of each assistant message kept in an `extractive` summary.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.toolArgsExcerptChars",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "240",
        doc: "Characters of each tool call's arguments kept in an `extractive` summary.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.resultExcerptChars",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "200",
        doc: "Characters of each tool result kept in an `extractive` summary.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.counterReserveChars",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "384",
        doc: "Characters an `extractive` summary holds back for its message counter and file lists.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.pruneToolResults",
        category: Category::Context,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Shorten old tool results in the live context before compaction runs. Pruning changes only the live context; the session file keeps the full text.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.pruneKeepChars",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Characters of each pruned tool result kept in the live context. The session file keeps the full result.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.pruneBeforeTurns",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "10",
        doc: "Tool results from turns older than this many turns are pruned from the live context. The session file keeps the full text.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.pruneMinPercent",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "10",
        doc: "The share of the prompt, in percent, a prune of old tool results must free to stand in for an automatic compaction. A prune that frees less is dropped and the compaction runs.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.idleSecs",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "0",
        doc: "Seconds a loaded chat must sit idle before the daemon compacts it with nobody waiting on it: no turn running or queued, no wake owed, and its context at or over `compaction.idleThresholdTokens`. Lanes are never compacted this way. A chat compacts once per new entry, and a failed attempt is not repeated until a new entry comes; that mark is in memory, so a reloaded session is tried once more. Needs the chat loaded, so set it below `daemon.sessionIdleEvictSecs` or an evicted chat is never compacted. 0 turns this off; 300 is the suggested value.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "compaction.idleThresholdTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "200000",
        doc: "The context size, in tokens, an idle chat must be at or over before `compaction.idleSecs` compacts it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "branchSummary.skipPrompt",
        category: Category::Context,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Leave a `/tree` branch without asking whether to summarize the branch it abandons.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "branchSummary.reserveTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "16384",
        doc: "Tokens reserved for the reply when a `/tree` branch summary fits the abandoned messages to the context window. Zero keeps every message.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "branchSummary.maxTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "0",
        doc: "Largest reply, in tokens, the model may write for a `/tree` branch summary, thinking included. 0 uses the model row's maxTokens.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.enabled",
        category: Category::Models,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Retry a request after a transient provider failure (a transport error, a response-header timeout, \
        HTTP 408, 424, 425 or 429, or any status from 500 to 599) that happens before the reply shows any content: a transport failure, a non-2xx status, a response-header timeout, or an in-stream error frame such as Anthropic's `overloaded_error` that arrives before the first content block. `false` turns retries off, so the failure is the error.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.maxRetries",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "3",
        doc: "Maximum retry attempts.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.maxEpisodeRetries",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "8",
        doc: "Most backoff retries one model call makes across every route it moves through. A move to another route is not a retry. An answered outage probe (retry.outageWaitSecs) starts the count again. Once it is spent, a failure takes the path an exhausted retry.maxRetries takes: a move to the next route, the outage wait on a dropped network, or the error. 0 leaves the ceiling off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.baseDelayMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Delay before the first retry, in milliseconds.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.maxAgentDelayMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "60000",
        doc: "Cap, in milliseconds, on the wait before one retry. It applies to the exponential backoff and to a provider's `retry-after` header.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.jitterPercent",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "20",
        doc: "Spread of each backoff wait, in percent: a wait is drawn uniformly within this percent of the exponential backoff, then capped at retry.maxAgentDelayMs. A provider's retry-after wait is not jittered. 0 waits the exact backoff. 0 to 100.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.outageWaitSecs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "1800",
        doc: "Longest, in seconds, that one lane's model call waits for its provider to answer a probe, after the retries (`retry.maxRetries`) were spent on a dropped network: a connection that could not be made or a stream the network cut. The wait runs in the daemon's provider outage, and the call is sent again when a probe answers. It is counted from the first time the call's retries ran out, so a provider that answers the probe but keeps dropping the call ends it at this limit too. The call then fails with its transport error, behind the prefix `the provider stayed unreachable past retry.outageWaitSecs (<n> s): `. 0 waits not at all, as before. Lanes only.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "retry.outageProbeMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "10000",
        doc: "Milliseconds between the probe requests the daemon sends a provider that lanes wait on after a dropped network (`retry.outageWaitSecs`). Each probe is one minimal model call, sent at most once per daemon idle tick (`daemon.idleTickMs`), so 0 probes on every tick. While lanes wait on a provider that is also down for credit, it is probed at the shorter of this and `accounts.transientCooldownMs`. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "session.titleMaxChars",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "120",
        doc: "Most characters a session title keeps. A longer title is cut to this length.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "session.recordRequestContext",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Save the full model request context for replay. Session files may become much larger and contain sensitive prompts.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "session.maxConsecutiveBadReplies",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "4",
        doc: "Consecutive replies with no valid tool call that stop a run. A reply counts when it makes no call or every call it makes fails to prepare (an unknown tool or arguments that break the schema); a valid call resets the count. The run stops with the error `consecutive_bad_replies` once the count reaches this number. 0 turns the cap off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "session.badReplyNudge",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "false",
        doc: "When a reply makes no tool call, the model gets one short reminder to make a call and the run goes on, until `session.maxConsecutiveBadReplies` stops it. A final text answer counts as a reply with no call, so with this on a run that ends in text stops at the cap. It needs the cap: with `session.maxConsecutiveBadReplies` at 0 the nudge is off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "session.maxPauseContinuations",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "8",
        doc: "Times in a row a reply the provider paused is sent back for the model to go on. A reply that is not paused resets the count. When the provider pauses again at this number, the turn ends with a notice. 0 sends none back.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "session.parseMinBytes",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "1048576",
        doc: "Session files at least this many bytes parse their body lines on several threads; smaller files parse on the calling thread. Read once at process start.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "session.parseMaxWorkers",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "8",
        doc: "Most threads one session file parse uses, capped by the cores the machine has. Must be at least 1. Read once at process start.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "session.claimLeaseWaitSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "2",
        doc: "Longest, in seconds, a session's first write waits for another holder's write lease on the file of its id before it fails. Read once at process start.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "history.maxResults",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most matches the history search returns in one call.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

const COMPACTION_ROWS: &[SettingMeta] = ROWS.split_at(22).0;
const BRANCH_SUMMARY_ROWS: &[SettingMeta] = ROWS.split_at(22).1.split_at(3).0;
const BACKOFF_ROWS: &[SettingMeta] = ROWS.split_at(25).1.split_at(8).0;
const SESSION_ROWS: &[SettingMeta] = ROWS.split_at(33).1.split_at(8).0;
const HISTORY_ROWS: &[SettingMeta] = ROWS.split_at(41).1;

static PARSE_MIN_BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
static PARSE_MAX_WORKERS: std::sync::OnceLock<std::num::NonZeroUsize> = std::sync::OnceLock::new();

/// Publishes the loaded `session.parseMinBytes` and `session.parseMaxWorkers`. The first publish
/// wins: a running process parses with the limits it started with.
pub fn publish_parse_limits(min_bytes: usize, max_workers: std::num::NonZeroUsize) {
    let _ = PARSE_MIN_BYTES.set(min_bytes);
    let _ = PARSE_MAX_WORKERS.set(max_workers);
}

/// The parse limits the process published, or the row defaults when none was published.
pub fn parse_limits() -> (usize, std::num::NonZeroUsize) {
    let min_bytes = PARSE_MIN_BYTES
        .get()
        .copied()
        .unwrap_or_else(|| row_default("session.parseMinBytes"));
    let max_workers = PARSE_MAX_WORKERS
        .get()
        .copied()
        .unwrap_or_else(|| row_default("session.parseMaxWorkers"));
    (min_bytes, max_workers)
}

static CLAIM_WAIT_SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// Publishes the loaded `session.claimLeaseWaitSecs`. The first publish wins.
pub fn publish_claim_lease_wait_secs(secs: u64) {
    let _ = CLAIM_WAIT_SECS.set(secs);
}

/// The claim lease wait the process published, or the row default when none was published.
pub fn claim_lease_wait_secs() -> u64 {
    CLAIM_WAIT_SECS
        .get()
        .copied()
        .unwrap_or_else(|| row_default("session.claimLeaseWaitSecs"))
}

fn row_default<T: std::str::FromStr>(id: &str) -> T {
    let row = ROWS
        .iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("{id} has a row"));
    row.default
        .parse()
        .unwrap_or_else(|_| panic!("the {id} row default parses"))
}
mod values;
pub use values::value;

