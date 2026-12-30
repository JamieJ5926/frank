use super::*;

/// The `[backup]` table: how often the session archive is copied to `<archive>.bak.zst`, how long
/// `frank backup`'s SQLite copy may wait on a busy or locked source, how long it pauses between
/// retries, how many pages each copy step takes and the pause between steps.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupSettings {
    pub sessions_secs: u64,
    pub sqlite_timeout_secs: u64,
    pub sqlite_pause_ms: u64,
    pub sqlite_step_pages: u64,
    pub sqlite_step_pause_ms: u64,
    pub progress_secs: u64,
}

impl Group for BackupSettings {
    type Doc = Settings;
    const KEY: &'static str = "backup";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"sessionsSecs = 86400
sqliteTimeoutSecs = 60
sqlitePauseMs = 250
sqliteStepPages = 1024
sqliteStepPauseMs = 10
progressSecs = 5
"#;
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "backup.sessionsSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "86400",
        doc: "Seconds between copies of the session archive to `<sessionSearch.archivePath>.bak.zst`, one zstd-compressed rolling copy written beside the archive and renamed into place, so a reader never sees a partial file. `0` turns the copy off.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "backup.sqliteTimeoutSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds a busy or locked SQLite source may hold `frank backup`'s copy before the copy fails. At least 1; `0` fails the settings load.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "backup.sqlitePauseMs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds `frank backup` pauses between retries of a busy or locked SQLite source.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "backup.sqliteStepPages",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "1024",
        doc: "Pages copied per step while copying a live SQLite database, so its writer can run between steps. The whole copy reads one snapshot, so a commit does not restart it, but the source's `-wal` file cannot be reset until the copy ends: smaller steps make the copy slower and that file larger. At least 1; `0` fails the settings load.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "backup.sqliteStepPauseMs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "10",
        doc: "Milliseconds to pause between steps while copying a live SQLite database. A longer pause leaves more disk time to other work, and makes the copy slower and the source's `-wal` file larger. `0` copies without pausing.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "backup.progressSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds between two progress lines of `frank backup` while it copies a SQLite database. At least 1; a smaller value rounds up to 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let backup = settings.get::<BackupSettings>();
    Some(match id {
        "backup.sessionsSecs" => backup.sessions_secs.to_string(),
        "backup.sqliteTimeoutSecs" => backup.sqlite_timeout_secs.to_string(),
        "backup.sqlitePauseMs" => backup.sqlite_pause_ms.to_string(),
        "backup.sqliteStepPages" => backup.sqlite_step_pages.to_string(),
        "backup.sqliteStepPauseMs" => backup.sqlite_step_pause_ms.to_string(),
        "backup.progressSecs" => backup.progress_secs.to_string(),
        _ => return None,
    })
}
