use super::*;

/// The `[metrics]` table: the derived session index behind `frank usage`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetricsSettings {
    pub enabled: bool,
    pub db_path: Option<String>,
    pub retention_days: u64,
    #[serde(default = "default_max_db_bytes")]
    pub max_db_bytes: u64,
    #[serde(default = "default_vacuum_free_percent")]
    pub vacuum_free_percent: u64,
    pub prune_batch_rows: u64,
    pub busy_timeout_ms: u64,
    pub slow_index_call_ms: u64,
    pub cache_min_prefix: u64,
    #[serde(default = "default_error_text_max_bytes")]
    pub error_text_max_bytes: u64,
    pub cli_proxy_db: Option<String>,
}

fn default_max_db_bytes() -> u64 {
    8_589_934_592
}

fn default_error_text_max_bytes() -> u64 {
    1024
}

fn default_vacuum_free_percent() -> u64 {
    25
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "metrics.enabled",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the derived sqlite index over the session journal is built and read. `false` makes `frank usage` print that the index is disabled and leaves the journal and the db untouched.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.dbPath",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Path of the session index sqlite file, which holds both the metrics tables behind `frank usage` and the search tables behind `frank sessions search --transcripts`. Unset means `<agent_dir>/metrics.sqlite`. A relative path resolves against the agent directory, and `~` expands. Global layer only: the index is machine-local.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.retentionDays",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "30",
        doc: "Days of derived rows to keep, cut at a UTC day boundary. `0` keeps every row. The daemon prunes once per UTC day from its session archive pass (`sessionSearch.archiveSecs`), and `frank usage --prune` prunes now. The prune covers call, tool_call and rollup rows, plus event, prompt_block, pending_call and account quota snapshot rows older than the window, and transcript search hit rows (with their hit_fts rows) whose `ts_ms` is older than the window. Rows older than the window also drop out of all-time totals: `frank usage` with no `--since` and the Models tab's per-model token counts. The journal is never pruned by metrics.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.maxDbBytes",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "8589934592",
        doc: "Byte size the session index file is pruned down to. After the retention delete, the prune deletes the oldest rows a UTC day at a time and returns the freed pages with PRAGMA incremental_vacuum, until the file is at or under this size (the size compared leaves out free pages, because the vacuum returns them); every delete sub-window, FTS merge step and vacuum step is one short write transaction. Before each day the pass reads the rows it may still delete and, when their values total less than two database pages, deletes none of them and stops; it also stops at the first day whose delete freed no page, so the index stays bounded even where retentionDays is 0. Ledger tables (call, tool_call, rollup, event, prompt_block, pending_call, quota snapshots) stop at the newest retention window; transcript search hit rows, which are derived, then keep going one UTC day at a time down to the newest UTC day alone, so a file over this size made of rows inside the window still shrinks through its hits. `retentionDays` rows are never deleted by the cap, and a hit-only shrink never advances the stored cutoff. A file still in default vacuum mode is converted once (full VACUUM, which rewrites the file) before the cap runs: `frank usage --prune` runs it, and the daemon's archive pass runs it when the file is over this size; when that VACUUM fails, the cap stops with the error and the prune still stores its cutoff. `0` never prunes for size.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.vacuumFreePercent",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "25",
        doc: "Percent of database pages that must be free before the file is shrunk. A file with `auto_vacuum=incremental` (every new index file) shrinks with `PRAGMA incremental_vacuum` in steps of at most `metrics.pruneBatchRows` pages (each step's size adapts to hold the write lock about 500 ms), from the daemon too. An existing file in default vacuum mode converts once, by a full VACUUM: `frank usage --prune` converts it at or under the byte cap when free pages meet this percent, and the daemon's archive pass converts it when the file is over `metrics.maxDbBytes`. `0` never shrinks a file at or under the cap.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.pruneBatchRows",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "5000",
        doc: "Upper limit of rows a prune deletes per write transaction, and of the pages one incremental shrink step or FTS merge step writes. Each step's size adapts to hold the index's write lock about 500 ms, starting at 100 rows or pages, or this value if smaller. The prune finds the row windows that hold rows to delete with plain reads before it takes the write lock, and takes the lock only for their sub-windows. The byte cap (`metrics.maxDbBytes`) also uses this value as the page cap of one FTS merge step. Read by the daemon's prune pass and by `frank usage --prune`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.busyTimeoutMs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "5000",
        doc: "Milliseconds a reader's write to the session index waits for another Frank process's lock before it fails. The call index's own writer thread does not use it and waits index::WRITER_BUSY_TIMEOUT_MS (35_000 ms) instead. Raise it when several processes write the index at once. Global layer only: the index is machine-local.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.slowIndexCallMs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds one call's write to the session index may take, retries and the wait for another process's lock included, before the writer thread logs it: `frank: slow index call ms=<n> session=<id>`. Global layer only: the index is machine-local.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.cacheMinPrefix",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "20000",
        doc: "Smallest shared prompt prefix, in tokens, that two consecutive Anthropic calls must have before `frank usage --group-by cause` counts a miss between them. A pair below it is not counted. A counted pair is a miss when the call left at least the provider's miss tolerance of the previous prefix unread from cache: 1024 tokens by default, 2048 for OpenAI, 3072 for Gemini. Read by `frank usage` only.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.errorTextMaxBytes",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "1024",
        doc: "Bytes kept of the first line of a failed tool call's result, stored in `tool_call.error_text`. The line is cut on a character boundary at this size. Read when the session index ingests a session.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "metrics.cliProxyDb",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Path of the cli-proxy usage sqlite whose usage_events table `frank usage --source cli-proxy` copies into the metrics index. Unset means the FRANK_CPAMP_DB environment variable when set, else the newest file at `~/cpa-manager-plus/*/data/usage.sqlite`. A set relative path resolves against the agent directory and `~` expands. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

impl Group for MetricsSettings {
    type Doc = Settings;
    const KEY: &'static str = "metrics";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The metrics index is derived and rebuildable; the session journal stays the source of truth.
enabled = true
retentionDays = 30
maxDbBytes = 8589934592
vacuumFreePercent = 25
pruneBatchRows = 5000
busyTimeoutMs = 5000
slowIndexCallMs = 250
cacheMinPrefix = 20000
errorTextMaxBytes = 1024
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let metrics = settings.get::<MetricsSettings>();
    Some(match id {
        "metrics.enabled" => metrics.enabled.to_string(),
        "metrics.dbPath" => text_or_unset(&metrics.db_path),
        "metrics.retentionDays" => metrics.retention_days.to_string(),
        "metrics.maxDbBytes" => metrics.max_db_bytes.to_string(),
        "metrics.vacuumFreePercent" => metrics.vacuum_free_percent.to_string(),
        "metrics.pruneBatchRows" => metrics.prune_batch_rows.to_string(),
        "metrics.busyTimeoutMs" => metrics.busy_timeout_ms.to_string(),
        "metrics.slowIndexCallMs" => metrics.slow_index_call_ms.to_string(),
        "metrics.cacheMinPrefix" => metrics.cache_min_prefix.to_string(),
        "metrics.errorTextMaxBytes" => metrics.error_text_max_bytes.to_string(),
        "metrics.cliProxyDb" => text_or_unset(&metrics.cli_proxy_db),
        _ => return None,
    })
}
