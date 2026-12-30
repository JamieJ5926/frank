use super::*;

/// `frank bench`'s stop watcher: how often it polls, and how long one `daemon stop` it runs may take
/// before it is killed. The bench reads both from the global layer when it starts.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BenchSettings {
    /// Milliseconds between the watcher's looks at the stop signal, at the daemon command in flight, and at a stop it runs.
    pub stop_poll_ms: u64,
    /// Whole seconds the longest `daemon stop` the watcher runs may take before it is killed.
    pub stop_limit_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "bench.stopPollMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "50",
        doc: "Milliseconds between the looks of `frank bench`'s stop watcher: at the stop signal, at the daemon command in flight, and at each `daemon stop` it runs. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bench.stopLimitSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "30",
        doc: "Whole seconds the longest `daemon stop` that `frank bench`'s stop watcher runs may take before it is killed. A daemon command in flight gets this on top of `daemon.startTimeoutMs`. A stop's own drain bound is `daemon.drainSecs` plus 5 s, which this limit does not change. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let bench = settings.get::<BenchSettings>();
    Some(match id {
        "bench.stopPollMs" => bench.stop_poll_ms.to_string(),
        "bench.stopLimitSecs" => bench.stop_limit_secs.to_string(),
        _ => return None,
    })
}

impl Group for BenchSettings {
    type Doc = Settings;
    const KEY: &'static str = "bench";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# `frank bench`'s stop watcher: the poll interval, and the longest one `daemon stop` may run before it is killed.
stopPollMs = 50
stopLimitSecs = 30
"#;
}
