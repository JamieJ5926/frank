use super::*;

const DEFAULT_FIND_MAX_RANK_BYTES: usize = 64 * 1024 * 1024;

/// The `read`, `find` and `grep` settings in one value, the shape the tools take. `read` and
/// `find` are each a `Group` of `Settings`, and `grep`'s value is a `tools` key; `ToolTuning` is
/// assembled per run, so a tool takes one value rather than three store reads.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolTuning {
    pub read: ReadToolSettings,
    pub find: FindToolSettings,
    /// `tools.grepMaxReadBytes`.
    pub grep_max_read_bytes: std::num::NonZeroUsize,
    /// `tools.walkConcurrency`.
    pub walk_concurrency: std::num::NonZeroUsize,
    /// `tools.walkDeadlineSecs`.
    pub walk_deadline_secs: std::num::NonZeroU64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadToolSettings {
    pub max_line_width: usize,
    pub summary_body_lines: u32,
    pub summary_comment_lines: u32,
    /// Longest edge `read` scales an image to before it rides in the result. `0` sends the file's
    /// own pixels.
    pub max_image_dimension: u32,
    /// Largest image file `read` attaches.
    pub max_image_bytes: usize,
    /// Largest encoded image block, in base64 bytes, an attached image may be, scaled or not.
    pub max_image_block_bytes: usize,
    /// Most bytes of one zip or tar member a `read` or archive call expands into memory.
    #[serde(rename = "archiveMemberMaxBytes")]
    pub max_archive_member_bytes: usize,
    /// Most decompressed bytes, tar headers included, that one `write` into a tar or tar.gz archive reads into memory. A larger archive is an error naming this key.
    #[serde(rename = "archiveTotalMaxBytes")]
    pub archive_total_max_bytes: usize,
    /// The quality a JPEG is re-encoded at once it is scaled down.
    pub jpeg_quality: u8,
    /// Most rows one SQLite read returns. A larger `limit` is cut to this.
    pub sqlite_rows_max: usize,
    /// Largest text, in bytes, `read` or `edit` records as a snapshot version. A larger file gets none.
    pub snapshot_max_bytes: usize,
    /// Versions kept per path, newest first. The oldest is dropped on insert.
    pub snapshot_versions: usize,
    /// Unchanged lines shown around each changed hunk of a snapshot diff.
    pub snapshot_context_lines: usize,
    /// Rows the snapshot seen-line log may grow to before it is rewritten.
    pub snapshot_seen_rows: usize,
    /// Refuse a `write` over an existing file this session has not seen whole.
    pub require_before_write: bool,
    /// Most lines of the file an `edit` error shows when its oldText is not found. `0` shows none.
    pub edit_hint_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FindToolSettings {
    pub max_depth: usize,
    /// The judge the semantic `query` answers on: a catalog row, or empty for the Jev judge.
    pub judge_model: String,
    /// The score a judged range needs to count as a hit, from 0 to 1.
    pub threshold: f64,
    /// Seconds one judge request may take, end to end.
    pub timeout_secs: u64,
    /// Most files the judge is shown.
    pub candidate_files: usize,
    /// Most judged ranges one file contributes.
    pub ranges_per_file: usize,
    /// Bytes of one file the semantic pre-filter reads. A larger file is cut at a line boundary.
    pub max_file_bytes: usize,
    /// Lines in one judged window.
    pub window_lines: usize,
    /// How many candidate files the semantic find pre-filter reads at once, off the runtime thread.
    pub read_concurrency: usize,
    /// Bytes the semantic pre-filter reads across all candidate files before it stops and ranks what it read.
    pub max_rank_bytes: usize,
}

/// The built-in values, the same as each group's `DEFAULTS` in this module's rows.
impl Default for ToolTuning {
    fn default() -> Self {
        Self {
            read: ReadToolSettings {
                max_line_width: 200,
                summary_body_lines: 4,
                summary_comment_lines: 6,
                max_image_dimension: 1568,
                max_image_bytes: 20 * 1024 * 1024,
                max_image_block_bytes: 9 * 1024 * 1024,
                max_archive_member_bytes: 20 * 1024 * 1024,
                archive_total_max_bytes: 256 * 1024 * 1024,
                jpeg_quality: 80,
                sqlite_rows_max: 500,
                snapshot_max_bytes: 4 * 1024 * 1024,
                snapshot_versions: 4,
                snapshot_context_lines: 3,
                snapshot_seen_rows: 256,
                require_before_write: true,
                edit_hint_lines: 20,
            },
            find: FindToolSettings {
                max_depth: 25,
                judge_model: String::new(),
                threshold: 0.2,
                timeout_secs: 20,
                candidate_files: 12,
                ranges_per_file: 3,
                max_file_bytes: 8 * 1024 * 1024,
                window_lines: 60,
                read_concurrency: 8,
                max_rank_bytes: DEFAULT_FIND_MAX_RANK_BYTES,
            },
            grep_max_read_bytes: std::num::NonZeroUsize::MIN.saturating_add(256 * 1024 * 1024 - 1),
            walk_concurrency: std::num::NonZeroUsize::MIN.saturating_add(1),
            walk_deadline_secs: std::num::NonZeroU64::MIN.saturating_add(29),
        }
    }
}

impl Group for ReadToolSettings {
    type Doc = Settings;
    const KEY: &'static str = "read";
    const ROWS: &'static [SettingMeta] = READ_ROWS;
    const DEFAULTS: &'static str = r#"maxLineWidth = 200
summaryBodyLines = 4
summaryCommentLines = 6
# The longest edge, in pixels, an image is scaled to before `read` attaches it for a model that
# takes image input, and the largest image file `read` will attach. `0` sends the file's own pixels.
maxImageDimension = 1568
maxImageBytes = 20971520
# The largest image block, in base64 bytes, that rides to a model, scaled or not. A provider
# refuses a block over its own cap (10 MiB on the Claude subscription endpoint) and the image then
# fails every later turn of the session, so a larger block is an error. Set it to the smallest cap
# of the providers in use.
maxImageBlockBytes = 9437184
# Most bytes of one zip or tar member `read` or an archive call expands into memory. A larger member is an error.
archiveMemberMaxBytes = 20971520
archiveTotalMaxBytes = 268435456
# The quality, 1 to 100, a JPEG is re-encoded at once it is scaled down.
jpegQuality = 80
# Most rows one SQLite read returns. A larger `limit` is cut to this.
sqliteRowsMax = 500
# Largest text, in bytes, `read` or `edit` records as a snapshot version. A larger file gets none.
snapshotMaxBytes = 4194304
# Versions kept per path, newest first. The oldest is dropped on insert.
snapshotVersions = 4
# Unchanged lines shown around each changed hunk of a snapshot diff.
snapshotContextLines = 3
# Rows the snapshot seen-line log may grow to before it is rewritten.
snapshotSeenRows = 256
# Refuse a write that would replace an existing file whose current text this session has not read whole, written or edited.
requireBeforeWrite = true
# Most lines of the file an `edit` error shows when its oldText is not found. `0` shows none.
editHintLines = 20
"#;
}

impl Group for FindToolSettings {
    type Doc = Settings;
    const KEY: &'static str = "find";
    const ROWS: &'static [SettingMeta] = FIND_ROWS;
    const DEFAULTS: &'static str = r#"maxDepth = 25
# The judge the semantic `query` runs on. Empty, the default, uses the Jev judge in `[judge]`. A `provider/id` catalog row scores instead.
judgeModel = ""
# The score, 0 to 1, a judged range needs to count as a hit.
threshold = 0.2
# Seconds one judge request may take.
timeoutSecs = 20
# Most files shown to the judge, and most ranges one file contributes.
candidateFiles = 12
rangesPerFile = 3
# Bytes of one file the semantic pre-filter reads. A larger file is cut at a line boundary.
maxFileBytes = 8388608
# Lines in one judged window.
windowLines = 60
# Most candidate files the semantic pre-filter reads at once, off the runtime thread.
readConcurrency = 8
# Most bytes the semantic find pre-filter reads across all candidate files; past it the scan stops and the result says it is partial.
maxRankBytes = 67108864
"#;
}

/// The `btw.*` settings: how many earlier side-question exchanges a follow-up side question sees.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BtwSettings {
    pub history_turns: u64,
}

impl Group for BtwSettings {
    type Doc = Settings;
    const KEY: &'static str = "btw";
    const ROWS: &'static [SettingMeta] = BTW_ROWS;
    const DEFAULTS: &'static str = "historyTurns = 4\n";
}

/// The `btw.*` rows, listed beside the tool-tuning rows in `settings.rs`'s registry but not in
/// `ROWS`, so the `read.*` and `find.*` slices stay as they are.
pub const BTW_ROWS: &[SettingMeta] = &[SettingMeta {
    id: "btw.historyTurns",
    category: Category::Context,
    ty: SettingTy::Int,
    default: "4",
    doc: "Earlier side-question exchanges a follow-up side question sees, newest kept, replayed as question-and-answer messages after the live messages. `0` makes every side question one-shot. The side conversation is never written to the session.",
    project_settable: true,
    apply: Apply::NextTurn,
    scope: Scope::Agent,
}];

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "read.maxLineWidth",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "200",
        doc: "Longest line `read` prints, in characters, counting ANSI escape sequences as zero. A longer line is cut and ends with `…`. `0` disables the cut.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.summaryBodyLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "4",
        doc: "A block whose whole span, first line through last (a function's declaration line and its closing brace included), is at least this many lines is folded by `read`'s `summary` mode, and its interior lines are hidden. Below 2 counts as 2.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.summaryCommentLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "6",
        doc: "A comment whose whole span, first line through last, is at least this many lines is folded by `read`'s `summary` mode, keeping its first two lines and its last. Below 4 counts as 4.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.maxImageDimension",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "1568",
        doc: "Longest edge, in pixels, `read` scales an image to before it rides in the result for a model that takes image input. An image already that size or smaller is sent untouched. `0` sends the file's own pixels.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.maxImageBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20971520",
        doc: "Largest image file `read` attaches, and largest clipboard image the chat attaches, in bytes. A larger file is an error naming this key rather than a decode that could exhaust memory.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.maxImageBlockBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "9437184",
        doc: "Largest image block, in base64 bytes, that `read` and the chat's Ctrl+V paste hand to a model, whether or not the image was scaled. A larger block is an error naming this key, because a provider refuses it (10 MiB on the Claude subscription endpoint) and the image then fails every later turn of the session. Set it to the smallest per-image cap of the providers in use.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.archiveMemberMaxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20971520",
        doc: "Most bytes of one zip or tar member a `read` or archive call expands into memory. A larger member is an error naming this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.archiveTotalMaxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "268435456",
        doc: "Most decompressed bytes, tar headers included, that one `write` into a tar or tar.gz archive reads into memory. A larger archive is an error naming this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.jpegQuality",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "80",
        doc: "The quality, 1 to 100, a JPEG is re-encoded at once `read` scales it down.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.sqliteRowsMax",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "500",
        doc: "Most rows one SQLite read returns. A larger `limit` is cut to this.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.snapshotMaxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "4194304",
        doc: "Largest text, in bytes, `read` or `edit` records as a snapshot version. A larger file gets none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.snapshotVersions",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "4",
        doc: "Versions kept per path, newest first. The oldest is dropped on insert.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.snapshotContextLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "Unchanged lines shown around each changed hunk of a snapshot diff.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.snapshotSeenRows",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "256",
        doc: "Rows the snapshot seen-line log may grow to before it is rewritten.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.requireBeforeWrite",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Refuse a write that would replace an existing file whose current text this session has not read whole, written or edited.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "read.editHintLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20",
        doc: "Most lines of the file an `edit` error shows when its oldText is not found. `0` shows none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.maxDepth",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "25",
        doc: "Directory levels `find`'s fuzzy `query` search descends, counting the search root as 0. A semantic `query` walks the whole tree.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.judgeModel",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Judge the semantic `query` runs on. Empty, the default, uses the Jev judge configured under `judge`. A `provider/id` catalog row, when set, scores instead, and a cheap row keeps `find` cheap.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.threshold",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "0.2",
        doc: "Score from 0 to 1 a judged range needs before `find` reports it. A lower value returns weaker matches.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.timeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20",
        doc: "Seconds one semantic `find` judge request may take before it fails with a timeout.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.candidateFiles",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "12",
        doc: "Most files the semantic `find` judge is shown at once, after the lexical pre-filter ranks them.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.rangesPerFile",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "Most line ranges one file contributes to a semantic `find` judgment.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.maxFileBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "8388608",
        doc: "Bytes of one file the semantic `find` pre-filter reads. A larger file is cut at a line boundary.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.windowLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "60",
        doc: "Lines in one window the semantic `find` judge is shown.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "find.readConcurrency",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "8",
        doc: "How many candidate files the semantic find pre-filter reads at once, off the runtime thread.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "find.maxRankBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "67108864",
        doc: "Most bytes the semantic `find` query's keyword pre-filter reads across all candidate files, at least 1. At the limit the scan stops, ranks what it read and the result says the results are partial.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

/// The `read.*` rows of `ROWS`.
pub const READ_ROWS: &[SettingMeta] = rows_between(ROWS, 0, 16);
/// The `find.*` rows of `ROWS`.
pub const FIND_ROWS: &[SettingMeta] = rows_between(ROWS, 16, 26);

/// Slices `rows` to `start..end`. `split_at` is `const`, so the named slices are compile-time values.
const fn rows_between(
    rows: &'static [SettingMeta],
    start: usize,
    end: usize,
) -> &'static [SettingMeta] {
    rows.split_at(end).0.split_at(start).1
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let read = settings.get::<ReadToolSettings>();
    let find = settings.get::<FindToolSettings>();
    let btw = settings.get::<BtwSettings>();
    Some(match id {
        "read.maxLineWidth" => read.max_line_width.to_string(),
        "read.summaryBodyLines" => read.summary_body_lines.to_string(),
        "read.summaryCommentLines" => read.summary_comment_lines.to_string(),
        "read.maxImageDimension" => read.max_image_dimension.to_string(),
        "read.maxImageBytes" => read.max_image_bytes.to_string(),
        "read.maxImageBlockBytes" => read.max_image_block_bytes.to_string(),
        "read.archiveMemberMaxBytes" => read.max_archive_member_bytes.to_string(),
        "read.archiveTotalMaxBytes" => read.archive_total_max_bytes.to_string(),
        "read.jpegQuality" => read.jpeg_quality.to_string(),
        "read.sqliteRowsMax" => read.sqlite_rows_max.to_string(),
        "read.snapshotMaxBytes" => read.snapshot_max_bytes.to_string(),
        "read.snapshotVersions" => read.snapshot_versions.to_string(),
        "read.snapshotContextLines" => read.snapshot_context_lines.to_string(),
        "read.snapshotSeenRows" => read.snapshot_seen_rows.to_string(),
        "read.requireBeforeWrite" => read.require_before_write.to_string(),
        "read.editHintLines" => read.edit_hint_lines.to_string(),
        "find.maxDepth" => find.max_depth.to_string(),
        "find.judgeModel" => find.judge_model.clone(),
        "find.threshold" => find.threshold.to_string(),
        "find.timeoutSecs" => find.timeout_secs.to_string(),
        "find.candidateFiles" => find.candidate_files.to_string(),
        "find.rangesPerFile" => find.ranges_per_file.to_string(),
        "find.maxFileBytes" => find.max_file_bytes.to_string(),
        "find.windowLines" => find.window_lines.to_string(),
        "find.readConcurrency" => find.read_concurrency.to_string(),
        "find.maxRankBytes" => find.max_rank_bytes.to_string(),
        "btw.historyTurns" => btw.history_turns.to_string(),
        _ => return None,
    })
}
