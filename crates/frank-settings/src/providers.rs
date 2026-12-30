use super::*;

use crate::loop_settings::LoopSettings;

mod accounts;
pub use accounts::AccountsSettings;

/// The token budget per thinking level, for a request that carries one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThinkingBudgets {
    pub minimal: u32,
    pub low: u32,
    pub medium: u32,
    pub high: u32,
}

impl Group for ThinkingBudgets {
    type Doc = Settings;
    const KEY: &'static str = "thinkingBudgets";
    const ROWS: &'static [SettingMeta] = THINKING_BUDGETS_ROWS;
    /// The token budget sent per thinking level on a row whose request carries a budget.
    const DEFAULTS: &'static str = r#"# Token budget per thinking level, on rows whose request carries a budget (anthropic-messages reasoning rows).
minimal = 1024
low = 2048
medium = 8192
high = 16384
"#;
}

impl Group for LoopSettings {
    type Doc = Settings;
    const KEY: &'static str = "loop";
    const ROWS: &'static [SettingMeta] = LOOP_ROWS;
    const DEFAULTS: &'static str = r#"# Agent-loop tool-call limits. maxParallelToolCalls mirrors the agent-loop default of 10 in
# packages/core/agent-loop/src/index.ts; toolTimeoutSecs is off by default; the repeat
# thresholds and preview length come from packages/guard/repeat-tool-reminder.
maxParallelToolCalls = 10
toolTimeoutSecs = 0.0
toolStopGraceSecs = 2.0
repeatToolCallThresholds = [3, 5, 8]
repeatCallPreviewChars = 500
# Milliseconds between the loop's looks at the steering queue while a tool call runs.
steerPollMs = 250
# The stream loop guard: how much of a reply it watches for a model repeating itself, and how
# many attempts a looped turn gets. Which guard a model runs is the row's `loopGuard`, `off` on Claude rows.
guardTailWindow = 4096
guardMaxUnit = 1024
guardCheckStride = 128
guardShortMaxUnit = 60
guardShortMinRepeatedChars = 180
guardLongMinRepeatedChars = 1024
guardSegmentCharCap = 700
guardSegmentMinNormChars = 60
guardSegmentWindow = 16
guardSegmentSimilarity = 0.8
guardSegmentMinCount = 8
guardSegmentMinCluster = 4
guardLexNoveltyWindow = 8
guardLexStallNoveltyFloor = 0.2
guardLexStallMinRun = 8
guardMaxAttempts = 3
"#;
}

/// The `accounts.*` rows: the first twenty-three of `ROWS`.
const ACCOUNTS_ROWS: &[SettingMeta] = ROWS.split_at(23).0;
/// The `thinkingBudgets.*` rows: the four after the accounts rows.
const THINKING_BUDGETS_ROWS: &[SettingMeta] = ROWS.split_at(23).1.split_at(4).0;
/// The `loop.*` rows: the rows after the thinking budget rows.
const LOOP_ROWS: &[SettingMeta] = ROWS.split_at(27).1;

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "accounts.cooldownBaseMs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds an account cools after a quota error that names no wait. Repeated such errors on the same account back off from this value, up to `accounts.cooldownMaxMs`. A quota error that names when it resets is timed by `accounts.quotaCooldownMaxMs` instead. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.cooldownMaxMs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "1800000",
        doc: "Ceiling in milliseconds on the back-off of quota errors that name no wait, and on the wait a 429 with a `Retry-After` header cools its account for. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.quotaCooldownMaxMs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "21600000",
        doc: "Longest, in milliseconds, an account stays out after a quota error that names when it resets; the window lasts the named wait up to this, so an account topped up early is noticed within it. A quota error that names no wait doubles from `accounts.cooldownBaseMs` up to `accounts.cooldownMaxMs`. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.transientCooldownMs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "60000",
        doc: "Milliseconds an account cools after a transient failure that is not a quota error and carries no `Retry-After` wait; a dropped connection retried on the same chain step holds nothing. When dropped connections make the route leave a chain step (after `accounts.fallbackAfter` in a row, or the retries spent), that model's step is held this long, not the account, so the next calls start on the fallback; with `accounts.retryPrimaryEachRequest` on, this hold does not keep the route off step 0. It is also the interval between the probe requests a provider outage sends to see the credit is back. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.retryPrimaryEachRequest",
        category: Category::Keys,
        ty: SettingTy::Bool,
        default: "false",
        doc: "A route that fell back to a later chain step returns to step 0 at every request, instead of only after step 0's cooldown ends. A 429 with a `Retry-After` hold on step 0 still blocks the return until the hold ends. Applies to chains with `revert = \"cooldown-expiry\"`. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.fallbackAfter",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "2",
        doc: "Consecutive 5xx, transport or timeout failures on one chain step before a call moves to the next step. 0 turns the early hop off: the call moves only after retry.maxRetries is spent. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.usageBaseUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://api.anthropic.com/api/oauth",
        doc: "Base URL of the Anthropic usage endpoint the subscription quota poll reads for each OAuth account. The poll appends `/usage`. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.usagePollSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds between polls of the Anthropic usage endpoint for each OAuth account's subscription quota windows. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.usageMaxAgeSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "900",
        doc: "Seconds after which a stored subscription usage snapshot counts as stale. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.usageTimeoutSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "20",
        doc: "Seconds one subscription usage GET may take before that account's poll fails and the poll continues with the next account. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.balanceRefreshSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "900",
        doc: "Seconds between balance polls of accounts with `balance = true`. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.balanceTimeoutSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "20",
        doc: "Seconds one balance GET may take before the poll fails and the account's reading stays as it was. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.modelFetchTimeoutSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "15",
        doc: "Seconds one model-list GET may take when a provider is added or `frank provider models` runs. A timeout leaves the provider's model rows unwritten and prints the no-list notice. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.usageBeta",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "oauth-2025-04-20",
        doc: "The anthropic-beta token sent on the subscription usage GET. Default is the OAuth beta the usage endpoint requires. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.chatgptUsageUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://chatgpt.com/backend-api/wham/usage",
        doc: "The ChatGPT usage endpoint the subscription quota poll reads for each ChatGPT OAuth account's rate-limit windows. The poll sends the login's access token and account id. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.opencodeUsageUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://opencode.ai/inference/go/v1/usage",
        doc: "The OpenCode Go usage endpoint the subscription quota poll reads for each `opencode` account's rolling, weekly and monthly windows. The poll sends the account key as a bearer token. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.xaiUsageCreditsUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
        doc: "The xAI billing URL the subscription usage poll reads for a SuperGrok login's weekly credits (`creditUsagePercent`). The poll sends the login's access token as a Bearer token. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.xaiUsageMonthlyUrl",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "https://cli-chat-proxy.grok.com/v1/billing",
        doc: "The xAI billing URL the usage poll reads for a unified-billing login's monthly included quota (`monthlyLimit` and `used`), used when the credits URL has no weekly percent. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.xaiUsageTokenAuth",
        category: Category::Keys,
        ty: SettingTy::Str,
        default: "xai-grok-cli",
        doc: "The X-XAI-Token-Auth header value the xAI usage GET sends, the grok CLI's token-auth name. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.credentialTimeoutSecs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds a catalog or account credentialCommand may run before it is killed. Dropping the wait kills it too. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.lowBalanceUsd",
        category: Category::Keys,
        ty: SettingTy::Float,
        default: "5",
        doc: "USD balance under which `frank accounts` warns when the newest USD balance reading is under it. Default 5; `0` turns the warning off. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.lowUsagePercent",
        category: Category::Keys,
        ty: SettingTy::Float,
        default: "15",
        doc: "Percent of usage left under which `frank accounts` warns when an account's usage left is under it. Default 15; `0` turns the warning off. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.forecastLookbackMins",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "360",
        doc: "Minutes of stored history the runs-out forecast in `frank usage`, `frank accounts` and the Costs page reads for its rate. Default 360. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "accounts.homeAccounts",
        category: Category::Keys,
        ty: SettingTy::List("str"),
        default: r#"["anthropic", "chatgpt"]"#,
        doc: "Which accounts the Home tab's ACCOUNTS block lists. Each entry is a provider id, which lists all of that provider's accounts, or one account name as `frank accounts` prints it. The default lists the subscription accounts, Anthropic and ChatGPT; `[]` lists none. The Usage tab always lists every account. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "thinkingBudgets.minimal",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "1024",
        doc: "Token budget sent for the `minimal` thinking level on a row whose request carries a budget: an `anthropic-messages` reasoning row. The reply's output cap still bounds it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "thinkingBudgets.low",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "2048",
        doc: "Token budget sent for the `low` thinking level on a row whose request carries a budget. The reply's output cap still bounds it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "thinkingBudgets.medium",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "8192",
        doc: "Token budget sent for the `medium` thinking level on a row whose request carries a budget. The reply's output cap still bounds it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "thinkingBudgets.high",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "16384",
        doc: "Token budget sent for the `high` thinking level on a row whose request carries a budget. `xhigh` and `max` take this value too. The reply's output cap still bounds it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.maxParallelToolCalls",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most tool calls the agent loop runs at once. A call its tool marks not safe to run beside others, or any call when this is 1, runs alone after the calls before it finish. Must be at least 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.toolTimeoutSecs",
        category: Category::Models,
        ty: SettingTy::Float,
        default: "0",
        doc: "Seconds one tool call may run before the loop stops it and answers with an error. `0` leaves the tool's own deadline, if it sets one, or no deadline. A cancel of the run races every call against the cancel token whether or not it has a deadline. A job already handed over to the model (its job id returned), or one started with `async: true`, keeps running; a foreground `bash` command whose job id has not been returned yet is stopped, by a user cancel and by the tool timeout alike.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.toolStopGraceSecs",
        category: Category::Models,
        ty: SettingTy::Float,
        default: "2",
        doc: "Seconds a timed-out or cancelled tool call gets to stop after the loop cancels it. A call that returns within this time answers with its own result, such as a bash command's output and abort notice; a call still running then is dropped and answers the aborted or timeout error. `0` answers at once. Used when `loop.toolTimeoutSecs` or the tool's own deadline fires, and when the run is cancelled.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.repeatToolCallThresholds",
        category: Category::Models,
        ty: SettingTy::List("int"),
        default: "[3, 5, 8]",
        doc: "Counts of one identical tool call (same name, arguments and result, key order ignored, and the injected `intent` left out unless the tool declares its own) at which the loop tells the model it is repeating itself. A call whose result changed does not count. The first count gets a gentle note, later ones name the count. Integers of 2 or more, no repeats. `[]` turns the reminder off. The same numbers count full rounds of a cycle of calls (`tools.repeatCycleLongest`).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.repeatCallPreviewChars",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "500",
        doc: "Characters of a repeated call's arguments the reminder quotes back. Longer arguments are cut and the reminder says how many characters were left out.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.steerPollMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds between the loop's looks at the steering queue while a tool call runs, which is how soon a queued message ends a pure wait or tells a foreground shell to background itself. `0` looks once, when the batch starts.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardTailWindow",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "4096",
        doc: "Characters of the newest streamed text the stream loop guard keeps while it looks for a repeating cycle. A cycle longer than this cannot match.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardMaxUnit",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "1024",
        doc: "Longest repeated unit, in characters, the stream loop guard calls a cycle. A longer unit is not looked for.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardCheckStride",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "128",
        doc: "Characters that arrive between two looks at the tail. A smaller stride finds a loop sooner and costs more.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardShortMaxUnit",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "60",
        doc: "Largest repeated unit, in characters, that counts as a short cycle and takes `loop.guardShortMinRepeatedChars` to trip the guard.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardShortMinRepeatedChars",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "180",
        doc: "Repeated characters a short cycle needs before the guard cuts the stream. Low enough to catch a runaway, high enough to leave a short deliberate repeat alone.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardLongMinRepeatedChars",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "1024",
        doc: "Repeated characters a cycle longer than `loop.guardShortMaxUnit` needs before the guard cuts the stream.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardSegmentCharCap",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "700",
        doc: "Characters of one paragraph the near-duplicate check reads. Only a row on the `semantic` guard level runs it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardSegmentMinNormChars",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "60",
        doc: "Shortest paragraph, in characters after whitespace is collapsed, the near-duplicate check looks at.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardSegmentWindow",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "16",
        doc: "Paragraphs the near-duplicate check keeps to compare a new one against.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardSegmentSimilarity",
        category: Category::Models,
        ty: SettingTy::Float,
        default: "0.8",
        doc: "Word-trigram similarity, from 0 to 1, at which two paragraphs count as near-duplicates.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardSegmentMinCount",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "8",
        doc: "Paragraphs the reply must reach before the near-duplicate check starts comparing them.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardSegmentMinCluster",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "4",
        doc: "Near-identical paragraphs in one run that trip the guard.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardLexNoveltyWindow",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "8",
        doc: "Paragraphs the progress check keeps to decide whether a new one says anything new.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardLexStallNoveltyFloor",
        category: Category::Models,
        ty: SettingTy::Float,
        default: "0.2",
        doc: "Share of new words, from 0 to 1, below which a paragraph counts as a stalled one.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardLexStallMinRun",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "8",
        doc: "Stalled paragraphs in a row that trip the guard.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "loop.guardMaxAttempts",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "3",
        doc: "Attempts one turn gets when the stream loop guard keeps cutting it off, the first try counted, before the turn fails with `Thinking loop detected`. `0` fails the first trip.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

/// The `[providers.<name>]` tables: one row per provider id. `maxConcurrentLanes` caps the lanes
/// that run a model of that provider at once; a lane over the cap waits in the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct ProviderLanesSettings(pub BTreeMap<String, ProviderLaneSettings>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderLaneSettings {
    pub max_concurrent_lanes: Option<std::num::NonZeroUsize>,
}

impl Group for ProviderLanesSettings {
    type Doc = Settings;
    const KEY: &'static str = "providers";
    const ROWS: &'static [SettingMeta] = LANE_ROWS;
    const DEFAULTS: &'static str = "";
}

/// The `providers` row: one `providers.<name>.maxConcurrentLanes` per capped provider.
pub const LANE_ROWS: &[SettingMeta] = &[SettingMeta {
    id: "providers",
    category: Category::Lanes,
    ty: SettingTy::Table("provider"),
    default: "{}",
    doc: "Per-provider lane caps, one `[providers.<name>]` table per provider id with `maxConcurrentLanes`, a positive integer. A lane whose model runs on that provider waits in the daemon, shown in `frank lane list` with its action reading `queued: <provider> is at its maxConcurrentLanes cap`, until one of the provider's running lanes settles. Absent means no cap. Read when the daemon starts. Global layer only.",
    project_settable: false,
    apply: Apply::NewProcess,
    scope: Scope::Machine,
}];

/// The `providers` value `frank config show` prints: each capped provider and its cap.
pub fn lane_value(settings: &Settings, id: &str) -> Option<String> {
    (id == "providers").then(|| {
        let caps: Vec<String> = settings
            .get::<ProviderLanesSettings>()
            .0
            .iter()
            .filter_map(|(name, row)| {
                row.max_concurrent_lanes
                    .map(|cap| format!("{name}.maxConcurrentLanes={cap}"))
            })
            .collect();
        if caps.is_empty() {
            "{}".to_owned()
        } else {
            caps.join(", ")
        }
    })
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let budgets = settings.get::<ThinkingBudgets>();
    let limits = settings.get::<LoopSettings>();
    let accounts = settings.get::<AccountsSettings>();
    Some(match id {
        "thinkingBudgets.minimal" => budgets.minimal.to_string(),
        "thinkingBudgets.low" => budgets.low.to_string(),
        "thinkingBudgets.medium" => budgets.medium.to_string(),
        "thinkingBudgets.high" => budgets.high.to_string(),
        "loop.maxParallelToolCalls" => limits.max_parallel_tool_calls.to_string(),
        "loop.toolTimeoutSecs" => limits.tool_timeout_secs.to_string(),
        "loop.toolStopGraceSecs" => limits.tool_stop_grace_secs.to_string(),
        "loop.repeatToolCallThresholds" => limits
            .repeat_tool_call_thresholds
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(","),
        "loop.repeatCallPreviewChars" => limits.repeat_call_preview_chars.to_string(),
        "loop.steerPollMs" => limits.steer_poll_ms.to_string(),
        "loop.guardTailWindow" => limits.guard_tail_window.to_string(),
        "loop.guardMaxUnit" => limits.guard_max_unit.to_string(),
        "loop.guardCheckStride" => limits.guard_check_stride.to_string(),
        "loop.guardShortMaxUnit" => limits.guard_short_max_unit.to_string(),
        "loop.guardShortMinRepeatedChars" => limits.guard_short_min_repeated_chars.to_string(),
        "loop.guardLongMinRepeatedChars" => limits.guard_long_min_repeated_chars.to_string(),
        "loop.guardSegmentCharCap" => limits.guard_segment_char_cap.to_string(),
        "loop.guardSegmentMinNormChars" => limits.guard_segment_min_norm_chars.to_string(),
        "loop.guardSegmentWindow" => limits.guard_segment_window.to_string(),
        "loop.guardSegmentSimilarity" => limits.guard_segment_similarity.to_string(),
        "loop.guardSegmentMinCount" => limits.guard_segment_min_count.to_string(),
        "loop.guardSegmentMinCluster" => limits.guard_segment_min_cluster.to_string(),
        "loop.guardLexNoveltyWindow" => limits.guard_lex_novelty_window.to_string(),
        "loop.guardLexStallNoveltyFloor" => limits.guard_lex_stall_novelty_floor.to_string(),
        "loop.guardLexStallMinRun" => limits.guard_lex_stall_min_run.to_string(),
        "loop.guardMaxAttempts" => limits.guard_max_attempts.to_string(),
        "accounts.cooldownBaseMs" => accounts.cooldown_base_ms.to_string(),
        "accounts.cooldownMaxMs" => accounts.cooldown_max_ms.to_string(),
        "accounts.quotaCooldownMaxMs" => accounts.quota_cooldown_max_ms.to_string(),
        "accounts.transientCooldownMs" => accounts.transient_cooldown_ms.to_string(),
        "accounts.retryPrimaryEachRequest" => accounts.retry_primary_each_request.to_string(),
        "accounts.fallbackAfter" => accounts.fallback_after.to_string(),
        "accounts.usageBaseUrl" => accounts.usage_base_url.clone(),
        "accounts.usagePollSecs" => accounts.usage_poll_secs.to_string(),
        "accounts.usageMaxAgeSecs" => accounts.usage_max_age_secs.to_string(),
        "accounts.usageTimeoutSecs" => accounts.usage_timeout_secs.to_string(),
        "accounts.balanceRefreshSecs" => accounts.balance_refresh_secs.to_string(),
        "accounts.balanceTimeoutSecs" => accounts.balance_timeout_secs.to_string(),
        "accounts.modelFetchTimeoutSecs" => accounts.model_fetch_timeout_secs.to_string(),
        "accounts.usageBeta" => accounts.usage_beta.clone(),
        "accounts.chatgptUsageUrl" => accounts.chatgpt_usage_url.clone(),
        "accounts.opencodeUsageUrl" => accounts.opencode_usage_url.clone(),
        "accounts.xaiUsageCreditsUrl" => accounts.xai_usage_credits_url.clone(),
        "accounts.xaiUsageMonthlyUrl" => accounts.xai_usage_monthly_url.clone(),
        "accounts.xaiUsageTokenAuth" => accounts.xai_usage_token_auth.clone(),
        "accounts.credentialTimeoutSecs" => accounts.credential_timeout_secs.to_string(),
        "accounts.lowBalanceUsd" => accounts.low_balance_usd.to_string(),
        "accounts.lowUsagePercent" => accounts.low_usage_percent.to_string(),
        "accounts.forecastLookbackMins" => accounts.forecast_lookback_mins.to_string(),
        // TOML array text, not comma-joined, so the Config tab's list editor accepts it back.
        "accounts.homeAccounts" => toml::Value::Array(
            accounts.home_accounts.iter().cloned().map(toml::Value::String).collect(),
        )
        .to_string(),
        _ => return None,
    })
}
