use super::*;
use frank_fs::durable_write::durable_write;

/// The `[relay]` table: the peer and key holder sides of the model relay.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelaySettings {
    /// Milliseconds a relayed call waits for the key holder's relay socket to accept a connection
    /// before the attempt fails as a transport error.
    #[serde(rename = "connectTimeoutMs")]
    pub relay_connect_timeout_ms: u64,
    /// Relayed calls in flight per machine on the key holder. 0 is refused.
    #[serde(rename = "maxInFlight")]
    pub relay_max_in_flight: u32,
    /// Bytes in one request line the key holder reads from a peer.
    #[serde(rename = "requestLimit")]
    pub relay_request_limit: u64,
    /// Seconds the key holder keeps a peer lane's route after its last call.
    #[serde(rename = "routeIdleSecs")]
    pub relay_route_idle_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "relay.connectTimeoutMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds a relayed call waits for the key holder's relay socket to accept a connection before the attempt fails as a transport error.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "relay.maxInFlight",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8",
        doc: "Relayed calls in flight per machine on the key holder. 0 is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "relay.requestLimit",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8388608",
        doc: "Bytes in one request line the key holder reads from a peer.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "relay.routeIdleSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "3600",
        doc: "Seconds the key holder keeps a peer lane's route after its last call.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "relay.connectTimeoutMs" => settings
            .get::<RelaySettings>()
            .relay_connect_timeout_ms
            .to_string(),
        "relay.maxInFlight" => settings
            .get::<RelaySettings>()
            .relay_max_in_flight
            .to_string(),
        "relay.requestLimit" => settings
            .get::<RelaySettings>()
            .relay_request_limit
            .to_string(),
        "relay.routeIdleSecs" => settings
            .get::<RelaySettings>()
            .relay_route_idle_secs
            .to_string(),
        _ => return None,
    })
}

impl Group for RelaySettings {
    type Doc = Settings;
    const KEY: &'static str = "relay";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "connectTimeoutMs = 2000\nmaxInFlight = 8\nrequestLimit = 8388608\nrouteIdleSecs = 3600\n";
}

/// Writes `<agent_dir>/relay.toml` from `rows_toml`, with `socket` stamped into every row as
/// `relaySocket`.
///
/// `rows_toml` holds the rows already serialized as a TOML document with a `[[model]]` array, each
/// a `models.toml` row, so the caller serializes them and this crate needs no dependency on the row
/// type. Each row gets `relaySocket` set to `socket`, the absolute path of the key holder's relay
/// socket on this peer. The file holds rows only, with no credential field and no `headers`
/// table. The write is atomic: a temp file beside the target, then a rename.
pub fn write_relay_file(agent_dir: &Path, socket: &Path, rows_toml: &str) -> anyhow::Result<()> {
    let socket = socket
        .to_str()
        .context("relay socket path is not valid UTF-8")?;
    let mut doc: toml::Table = if rows_toml.trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(rows_toml).context("parsing relay rows")?
    };
    let rows = doc
        .entry("model")
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    let rows = rows
        .as_array_mut()
        .context("relay rows must be an array of tables under `model`")?;
    for (index, row) in rows.iter_mut().enumerate() {
        let row = row
            .as_table_mut()
            .with_context(|| format!("relay row {index} is not a table"))?;
        row.insert(
            "relaySocket".to_string(),
            toml::Value::String(socket.to_owned()),
        );
    }
    let text = toml::to_string(&doc).context("serializing relay rows")?;
    let path = agent_dir.join(frank_ai::catalog::RELAY_ROWS_FILE);
    durable_write(&path, text.as_bytes())
}
