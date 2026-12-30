use super::*;

/// The `[sessions]` table: the caps on the session store's size and its compression.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionsSettings {
    pub compress_after_days: u64,
    pub max_bytes_gb: u64,
    pub compress_interval_secs: u64,
    pub vacuum_after_prune: bool,
    pub incremental_vacuum: bool,
    pub vacuum_step_pages: u64,
    pub compress_min_idle_secs: u64,
    pub offload: OffloadSettings,
}

/// The `[sessions.offload]` table: where `frank sessions offload` copies transcripts, and which it keeps.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OffloadSettings {
    pub host: String,
    pub folder: String,
    pub keep: Vec<String>,
    #[serde(deserialize_with = "batch_files_of")]
    pub batch_files: u64,
}

/// A round of no files never finishes, so `sessions.offload.batchFiles = 0` fails the settings load.
fn batch_files_of<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match u64::deserialize(d)? {
        0 => Err(serde::de::Error::custom("sessions.offload.batchFiles must be at least 1, got 0")),
        count => Ok(count),
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "sessions.compressAfterDays",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "30",
        doc: "Age in days a session file must reach before it is compressed; the unit is days, and `0` compresses every session file that is also past `sessions.compressMinIdleSecs`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.maxBytesGb",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "0",
        doc: "Best-effort cap on the transcript tree's bytes, in gigabytes; the unit is GB. It is met by compressing the oldest plain transcripts until the tree fits, never by deleting, so the total can stay above the cap. It does not apply to `sessions.sqlite`, and it only runs when `sessions.compressIntervalSecs` is above 0. `0` turns the cap off. `frank sessions offload --remove-local` reads the same cap and removes checked files, oldest first, until the tree fits; with 0 it removes every checked file.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.compressIntervalSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "3600",
        doc: "Seconds between compression passes over the session store; the unit is seconds. The age sweep and the byte cap both run in that pass, and `0` turns both off, so no pass runs.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.vacuumAfterPrune",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the session store is vacuumed after a prune removes rows; `false` leaves the freed pages in the file.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.incrementalVacuum",
        category: Category::Sessions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether freed pages are returned to the filesystem when at least one percent of the database's pages are free; the file is converted to incremental vacuum once either way, and `false` stops the per-prune page stepping, leaving only the one-time conversion.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.vacuumStepPages",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "512",
        doc: "Pages one incremental vacuum step returns; the unit is database pages, and `0` returns one page per step.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.compressMinIdleSecs",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds a transcript must be untouched before the sweep may compress it. 0 compresses any transcript the write lease is free on.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.offload.host",
        category: Category::Sessions,
        ty: SettingTy::Str,
        default: "",
        doc: "Name of the `[machines.<name>]` row that `frank sessions offload` copies compressed transcripts to. Empty, the default, means `sessions.offload.folder` is a folder on this machine. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.offload.folder",
        category: Category::Sessions,
        ty: SettingTy::Str,
        default: "",
        doc: "Absolute folder that holds the copies: on the `sessions.offload.host` machine, or, with no host set, on another disk of this machine such as a plugged-in drive. Empty, the default, leaves offload off. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.offload.keep",
        category: Category::Sessions,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Session ids or id prefixes that `frank sessions offload` never takes. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessions.offload.batchFiles",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "200",
        doc: "Files `frank sessions offload` copies and checks in one round. Must be at least 1; 0 fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

impl Group for SessionsSettings {
    type Doc = Settings;
    const KEY: &'static str = "sessions";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"compressAfterDays = 30
maxBytesGb = 0
compressIntervalSecs = 3600
vacuumAfterPrune = true
incrementalVacuum = true
vacuumStepPages = 512
compressMinIdleSecs = 300

[offload]
host = ""
folder = ""
keep = []
batchFiles = 200
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let sessions = settings.get::<SessionsSettings>();
    Some(match id {
        "sessions.compressAfterDays" => sessions.compress_after_days.to_string(),
        "sessions.maxBytesGb" => sessions.max_bytes_gb.to_string(),
        "sessions.compressIntervalSecs" => sessions.compress_interval_secs.to_string(),
        "sessions.vacuumAfterPrune" => sessions.vacuum_after_prune.to_string(),
        "sessions.incrementalVacuum" => sessions.incremental_vacuum.to_string(),
        "sessions.vacuumStepPages" => sessions.vacuum_step_pages.to_string(),
        "sessions.compressMinIdleSecs" => sessions.compress_min_idle_secs.to_string(),
        "sessions.offload.host" => sessions.offload.host.clone(),
        "sessions.offload.folder" => sessions.offload.folder.clone(),
        "sessions.offload.keep" => sessions.offload.keep.join(","),
        "sessions.offload.batchFiles" => sessions.offload.batch_files.to_string(),
        _ => return None,
    })
}
