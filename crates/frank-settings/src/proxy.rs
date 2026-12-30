use super::*;

/// The loopback listen default. `proxy.listen`'s `SettingMeta` default and the `[proxy]` defaults both expand it, so the literal appears once.
macro_rules! proxy_listen_default {
    () => {
        "127.0.0.1:8318"
    };
}

/// The `[proxy]` table: the OpenAI-compatible listener `frank proxy` serves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProxySettings {
    /// Loopback address `frank proxy` binds. A non-loopback address is refused. `localhost` is not an IP:port.
    pub listen: String,
    /// Catalog row `provider/id` or an `accounts.toml` chain each completion runs on. Empty, the default, means the proxy refuses to start until it is set. The HTTP body's `model` is echoed and never routed on. A name that is both a chain and a row fails startup.
    pub upstream: String,
    /// Ids `GET /v1/models` lists. Empty lists the upstream's own id: the chain name, or the row's model id.
    pub models: Vec<String>,
    /// Most completions in flight. The proxy holds one route per slot. 0 is refused at startup. A request past the cap waits.
    pub max_in_flight: usize,
    /// Seconds one socket read waits on a client before the connection is dropped. It does not cap the upstream call.
    pub read_timeout_secs: u64,
    /// Seconds one socket write waits on a client before the connection is dropped. It does not cap the upstream call.
    pub write_timeout_secs: u64,
    /// Bytes of one request head. 0 is refused at startup.
    pub head_limit: usize,
    /// Bytes of one request body. 0 is refused at startup.
    pub body_limit: u64,
    /// Milliseconds the accept loop waits after a failed accept. 0 is refused at startup.
    pub accept_pause_ms: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "proxy.listen",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: proxy_listen_default!(),
        doc: "Loopback address `frank proxy` binds. A non-loopback address is refused. `localhost` is not an IP:port.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.upstream",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "",
        doc: "Catalog row `provider/id` or an `accounts.toml` chain each completion runs on. Empty, the default, means the proxy refuses to start until it is set. The HTTP body's `model` is echoed and never routed on. A name that is both a chain and a row fails startup.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.models",
        category: Category::Daemon,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Ids `GET /v1/models` lists. Empty lists the upstream's own id: the chain name, or the row's model id.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.maxInFlight",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8",
        doc: "Most completions in flight. The proxy holds one route per slot. 0 is refused at startup. A request past the cap waits.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.readTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds one socket read waits on a client before the connection is dropped. It does not cap the upstream call.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.writeTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds one socket write waits on a client before the connection is dropped. It does not cap the upstream call.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.headLimit",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8192",
        doc: "Bytes of one request head. The default is 8192. 0 is refused at startup.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.bodyLimit",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8388608",
        doc: "Bytes of one request body. The default is 8388608 (8 MiB). 0 is refused at startup.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "proxy.acceptPauseMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "50",
        doc: "Milliseconds the accept loop waits after a failed accept. The default is 50. 0 is refused at startup.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "proxy.listen" => settings.get::<ProxySettings>().listen.clone(),
        "proxy.upstream" => settings.get::<ProxySettings>().upstream.clone(),
        "proxy.models" => {
            if settings.get::<ProxySettings>().models.is_empty() {
                "[]".to_owned()
            } else {
                settings.get::<ProxySettings>().models.join(",")
            }
        }
        "proxy.maxInFlight" => settings.get::<ProxySettings>().max_in_flight.to_string(),
        "proxy.readTimeoutSecs" => settings
            .get::<ProxySettings>()
            .read_timeout_secs
            .to_string(),
        "proxy.writeTimeoutSecs" => settings
            .get::<ProxySettings>()
            .write_timeout_secs
            .to_string(),
        "proxy.headLimit" => settings.get::<ProxySettings>().head_limit.to_string(),
        "proxy.bodyLimit" => settings.get::<ProxySettings>().body_limit.to_string(),
        "proxy.acceptPauseMs" => settings.get::<ProxySettings>().accept_pause_ms.to_string(),
        _ => return None,
    })
}

impl Group for ProxySettings {
    type Doc = Settings;
    const KEY: &'static str = "proxy";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = concat!(
        r#"listen = ""#,
        proxy_listen_default!(),
        r#""
upstream = ""
models = []
maxInFlight = 8
readTimeoutSecs = 30
writeTimeoutSecs = 30
headLimit = 8192
bodyLimit = 8388608
acceptPauseMs = 50
"#
    );
}
