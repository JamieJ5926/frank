use super::*;

/// The `[ledger]` table of the project settings file: the two paths the ledger check reads.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LedgerSettings {
    pub standing_checks: String,
    pub metrics_registry: String,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "ledger.standingChecks",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The standing-checks file the ledger check under `tests/ledger` reads: `tests/ledger/ledger_check.sh` validates its `[[check]]` blocks through `tests/ledger/ledger.py`. A relative path resolves against the repository root. Empty, the default, makes the ledger check exit 2.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "ledger.metricsRegistry",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The metrics registry the ledger check under `tests/ledger` reads, next to `ledger.standingChecks`: `tests/ledger/ledger_check.sh` checks it through `tests/ledger/ledger.py`. A relative path resolves against the repository root. Empty, the default, makes the ledger check exit 2.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

impl Group for LedgerSettings {
    type Doc = Settings;
    const KEY: &'static str = "ledger";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "";
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let ledger = settings.get::<LedgerSettings>();
    Some(match id {
        "ledger.standingChecks" => ledger.standing_checks.clone(),
        "ledger.metricsRegistry" => ledger.metrics_registry.clone(),
        _ => return None,
    })
}
