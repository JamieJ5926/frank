use std::collections::BTreeMap;

use super::*;

/// The `[sessionSearch]` table: the cross-session search index.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSearchSettings {
    pub enabled: bool,
    pub db_path: Option<String>,
    pub archive_path: Option<String>,
    pub cold_dir: Option<String>,
    #[serde(default = "cold_seal_batch_rows_default")]
    pub cold_seal_batch_rows: usize,
    pub cold_seal_after_days: u64,
    pub archive_busy_timeout_ms: u64,
    /// Read-only opens' lock wait. SQLite takes it as i32 milliseconds, so the read clamps it.
    pub archive_read_busy_timeout_ms: u32,
    pub live_secs: u64,
    pub max_results: usize,
    #[serde(default)]
    pub roots: BTreeMap<String, String>,
    #[serde(default)]
    pub archive_roles: Vec<String>,
    pub archive_secs: u64,
    pub tool_row_retention_days: u64,
    /// Hours between bounded full-text index merges after the archive pass's tool-row prune. `0` turns merging off.
    pub fts_merge_hours: u64,
    pub retry_secs: u64,
    pub backfill_bytes_per_pass: u64,
    #[serde(default)]
    pub doc_roots: Vec<String>,
    #[serde(default = "recall_on")]
    pub recall: bool,
    #[serde(default = "recall_hits_default")]
    pub recall_hits: usize,
    #[serde(default = "recall_max_bytes_default")]
    pub recall_max_bytes: usize,
}

fn cold_seal_batch_rows_default() -> usize {
    500
}

fn recall_on() -> bool {
    true
}

fn recall_hits_default() -> usize {
    4
}

fn recall_max_bytes_default() -> usize {
    1500
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "sessionSearch.enabled",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the search tables of the session index database are built and read. `false` makes `frank sessions search --transcripts` print that the index is disabled and leaves the session files and the search tables untouched. The `all_roles` search of `history_search` is then left out of the run.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.dbPath",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Ignored. The search index is part of the session index database, which `metrics.dbPath` names; there is no separate search file. A run that finds this key set warns and, when the old file at this path (default `<agent_dir>/session-search.sqlite`) is a search-only index, deletes it: its rows are rebuilt in the shared database from the session files. Remove the key.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.liveSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds a session file's modification time stays recent enough to keep it out of the index. A running Frank may still append to such a file, so the search reads it directly on each query instead of trusting indexed rows.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.maxResults",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "20",
        doc: "Most matches the `history_search` tool returns in one `all_roles` call.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "sessionSearch.archivePath",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Path of the durable session archive database that `frank sessions archive` writes and `frank sessions search` reads. Unset means `<agent_dir>/data/sessions.sqlite`. A relative path resolves against the agent directory, and `~` expands. Global layer only: the archive is machine-local.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.coldDir",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Directory where the cold session archive database files live (named `messages-YYYY-MM[-n].sqlite` or `messages-YYYY-MM-DD-<hash>.sqlite`). Unset means cold storage is off. Paths in the hot `cold_segment` catalog are relative to it. Global layer only: the cold archive is machine-local.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.coldSealBatchRows",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "500",
        doc: "Rows `frank sessions cold seal` deletes from the live archive in one transaction, once their cold copy is checked and registered. A smaller number holds the archive's write lock for less time per step; `0` reads as 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.coldSealAfterDays",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "14",
        doc: "Days after its newest row that a child session's rows leave the live session archive. After a successful archive pass, at most once per 24 hours, the daemon moves the rows of older child sessions into cold files in `sessionSearch.coldDir`, as `frank sessions cold seal` does; root chats always stay live. It moves nothing while `sessionSearch.coldDir` is unset or while the backup copy of the archive is missing or older than twice `backup.sessionsSecs`. `0` turns the daemon's sealing off. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.archiveBusyTimeoutMs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "35000",
        doc: "Milliseconds a write to the session archive (`sessionSearch.archivePath`, written by `frank sessions archive`) waits for another Frank process's lock before it fails. The archive is written by the daemon and by every landing's ingest at once, and a wait shorter than another writer's transaction turns its rows into lost rows. Raise it when several lanes write the archive at once.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.archiveReadBusyTimeoutMs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "3000",
        doc: "Milliseconds a read of the session archive (the history search, the history block of a turn, `frank sessions query`) waits for another Frank process's lock before it fails. The value is a 32-bit unsigned integer, so a larger value fails the settings load; a value above 2147483647, the most SQLite's busy timeout takes, is read as 2147483647.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.archiveRoles",
        category: Category::Sessions,
        ty: SettingTy::List("role"),
        default: "[\"user\", \"assistant\", \"summary\"]",
        doc: "The transcript roles `frank sessions archive` writes, as a list of role names. The roles the session search emits are `user`, `assistant`, `tool`, `system`, `bash` and `summary`; a Custom message's role is `custom:<customType>`. `tool`, `custom:background-task`, `custom:background-job`, `custom:advisor` and `custom:rule-interrupt` are written whatever the list names, so their rows and labels reach the archive; any other custom role is archived only when the list names it. So an empty list archives no user, assistant, system, bash or summary text, but still the `tool` and those custom rows. A run given `--roles` writes exactly the roles that flag names. Rows a wider run already wrote stay; the list only controls what a run writes. An unchanged file is not re-read when the list changes, but a changed file whose checkpoint was written under another list is read in full.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.roots",
        category: Category::Sessions,
        ty: SettingTy::Table("path"),
        default: "{}",
        doc: "Extra session roots `frank sessions archive` walks beside Frank's own, one `<name> = <absolute path>` entry each under `[sessionSearch.roots]`. The name becomes the `source` value of every file and message archived from it. Unset means only Frank's own root. Paths are used as written, so give absolute paths. `frank sessions archive --root NAME=PATH` adds one for a single run.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.archiveSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "600",
        doc: "Seconds between the daemon's runs of the incremental session archive (`frank sessions archive`), which keeps the archive database current without anyone running the command. The first run comes one interval after the daemon starts. A run happens off the daemon's event loop, and each run leaves one line in `daemon.log`. `0` turns the daemon's archive runs off. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.toolRowRetentionDays",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "7",
        doc: "Days a `tool` row of the session archive is kept. Each archive pass deletes, in batches, the older `role = 'tool'` rows whose session transcript is a readable file at its recorded path; other tool rows are kept, and user, assistant and summary rows are never deleted. `0` turns the pruning off and keeps every tool row. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.ftsMergeHours",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "24",
        doc: "Hours between bounded full-text index merges run after the archive pass's tool-row prune. `0` turns merging off. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.retrySecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds a failed session-index catch-up step waits before a search starts another. The archive pass's completed run clears a failure at once, so the search retry is the backoff when the archive is on. `0` retries on the next search with no wait.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.backfillBytesPerPass",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "67108864",
        doc: "Bytes of pre-existing transcripts that one archive pass parses for their root tool-call rows. The pass takes files in path order while their sizes fit; a pass always parses at least one file, so a file larger than the bound is still parsed. A lane transcript with a `lane_runs` row is marked without a parse and is not counted. The daemon's pass and `frank sessions archive` both obey it, so a backlog takes several passes; the rest stay pending for the next. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.docRoots",
        category: Category::Sessions,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Directories whose markdown files (`*.md`, at any depth, dot-directories skipped) `frank sessions archive` stores in the archive's `doc` table beside the sessions, so `frank sessions search` finds research, handoffs, plans and the ask ledger. An entry may also name a `.tsv` file with a header row and a `path` column: each of its rows becomes searchable, there and in `frank kb search`, and a hit prints the file in the row's `path` cell. A relative path resolves against the agent directory, and `~` expands. A file whose modification time and size match its stored row is skipped. A root that does not exist is skipped without a warning. An empty list archives no document. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionSearch.recall",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether each root chat turn asks the session archive for the past user messages the new message matches and puts them in front of it (the history block, `runtime::prompt_build::recall_block`). The block reads the archive only: no model call, and a turn with no match, no archive file or an archive that cannot be opened carries no block. `false` leaves the turn exactly as it was before the block existed.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "sessionSearch.recallHits",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "4",
        doc: "Most past messages the history block carries, one per session, best match first. The block is dropped from a turn whose archive read finds nothing. Each row is a date and one line of the message, marked where the query matched.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "sessionSearch.recallMaxBytes",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "1500",
        doc: "Byte budget of the history block a turn carries. Rows are added best match first while they fit, and the last one is cut to the budget, so a long match cannot swell a turn. The block's own heading counts against it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];

impl Group for SessionSearchSettings {
    type Doc = Settings;
    const KEY: &'static str = "sessionSearch";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The cross-session search index is derived and rebuildable; the session files stay the source of truth.
# `liveSecs` keeps a session file touched within that many seconds out of the index: a running Frank
# may still append to it, so the search reads it directly instead. `maxResults` is the row count the
# history_search tool returns with `all_roles` when a call names none.
enabled = true
archiveBusyTimeoutMs = 35000
archiveReadBusyTimeoutMs = 3000
liveSecs = 60
maxResults = 20
roots = {}
archiveRoles = ["user", "assistant", "summary"]
archiveSecs = 600
toolRowRetentionDays = 7
coldSealBatchRows = 500
coldSealAfterDays = 14
ftsMergeHours = 24
retrySecs = 60
backfillBytesPerPass = 67108864
docRoots = []
# `recall` puts the past user messages a new message matches in front of the turn: `recallHits`
# rows at most, one per session, within `recallMaxBytes` bytes.
recall = true
recallHits = 4
recallMaxBytes = 1500
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let search = settings.get::<SessionSearchSettings>();
    Some(match id {
        "sessionSearch.enabled" => search.enabled.to_string(),
        "sessionSearch.dbPath" => text_or_unset(&search.db_path),
        "sessionSearch.archivePath" => text_or_unset(&search.archive_path),
        "sessionSearch.coldDir" => text_or_unset(&search.cold_dir),
        "sessionSearch.coldSealBatchRows" => search.cold_seal_batch_rows.to_string(),
        "sessionSearch.coldSealAfterDays" => search.cold_seal_after_days.to_string(),
        "sessionSearch.archiveBusyTimeoutMs" => search.archive_busy_timeout_ms.to_string(),
        "sessionSearch.archiveReadBusyTimeoutMs" => search.archive_read_busy_timeout_ms.to_string(),
        "sessionSearch.liveSecs" => search.live_secs.to_string(),
        "sessionSearch.maxResults" => search.max_results.to_string(),
        "sessionSearch.archiveRoles" => search.archive_roles.join(","),
        "sessionSearch.archiveSecs" => search.archive_secs.to_string(),
        "sessionSearch.toolRowRetentionDays" => search.tool_row_retention_days.to_string(),
        "sessionSearch.ftsMergeHours" => search.fts_merge_hours.to_string(),
        "sessionSearch.retrySecs" => search.retry_secs.to_string(),
        "sessionSearch.backfillBytesPerPass" => search.backfill_bytes_per_pass.to_string(),
        "sessionSearch.docRoots" => search.doc_roots.join(","),
        "sessionSearch.recall" => search.recall.to_string(),
        "sessionSearch.recallHits" => search.recall_hits.to_string(),
        "sessionSearch.recallMaxBytes" => search.recall_max_bytes.to_string(),
        "sessionSearch.roots" => {
            let pairs: Vec<String> = search
                .roots
                .iter()
                .map(|(name, root)| format!("{name}={root}"))
                .collect();
            if pairs.is_empty() {
                "{}".to_owned()
            } else {
                pairs.join(", ")
            }
        }
        _ => return None,
    })
}
