//! MCP server config. Reads `mcp.json` from the agent directory and from a trusted project's
//! `.frank` directory, validates each server, and resolves the config values a server uses
//! (`!command`, `$VAR`, `${VAR}`). Ported from the donor MCP client at commit 746d995: `core/mcp-servers.ts`,
//! `extensions/mcp/config.ts` and `core/resolve-config-value.ts`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use frank_config::text::fill;
use frank_proc::process_groups::{Pgid, kill_group};
use frank_settings::mcp::McpSettings;
use serde::de::value::MapAccessDeserializer;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Global,
    Project,
    Plugin,
}

impl Scope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpExposure {
    Direct,
    Hidden,
}

impl McpExposure {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Hidden => "hidden",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpServerConfig {
    pub enabled: bool,
    /// Request timeout in seconds. `Some(0.0)` disables it for this row.
    /// `None` means the app's `requestTimeoutSecs` applies.
    pub timeout_secs: Option<f64>,
    pub exposure: McpExposure,
    /// Kept in document order: the first matching `*` pattern wins, so this is not a map.
    pub tool_exposure: Vec<(String, McpExposure)>,
    pub description: Option<String>,
    pub transport: McpTransport,
    /// The `frank` object, present when this row is a Frank extension.
    pub frank: Option<FrankRow>,
    /// The `oauth` object of a `url` row. Present when the row sets one; a `url` row without it
    /// still reads a grant stored by `frank mcp login`.
    pub oauth: Option<OAuthRow>,
    /// An editor gave this server to one session. It sends only what the editor gave it, never a
    /// grant stored for a server of the same name.
    pub editor: bool,
}

/// The `oauth` object of a `url` row: the endpoints and client `frank mcp login` uses. Every value
/// is optional, because a server that publishes its metadata is discovered instead. An empty
/// object is therefore valid and means "discover everything".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OAuthRow {
    pub authorization_url: Option<String>,
    pub token_url: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
}

/// The `frank` object of an `mcp.json` row: the row is an extension and these are its rules.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrankRow {
    #[serde(default)]
    pub scope: ExtScope,
    /// Extension tool name to the name agents see.
    #[serde(default)]
    pub tools: BTreeMap<String, String>,
    #[serde(default)]
    pub hook_timeout_ms: Option<u64>,
    #[serde(default = "block")]
    pub on_error: OnFailure,
    #[serde(default = "pass")]
    pub on_timeout: OnFailure,
    #[serde(default = "yes")]
    pub host_tools: bool,
    /// The word `frank <cli> ...` runs this extension under. The extension executable runs with its
    /// row's `args` followed by the words after the name; its output and exit status pass through.
    #[serde(default)]
    pub cli: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExtScope {
    #[default]
    Session,
    Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OnFailure {
    Block,
    Pass,
}

fn yes() -> bool {
    true
}

fn block() -> OnFailure {
    OnFailure::Block
}

fn pass() -> OnFailure {
    OnFailure::Pass
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpServerEntry {
    pub name: String,
    pub scope: Scope,
    pub source: PathBuf,
    pub override_source: Option<PathBuf>,
    pub config: McpServerConfig,
}

/// One Claude plugin's top-level `mcpServers` object, loaded beside `mcp.json` by `load`. `source`
/// is the plugin's manifest path and names the file in every error about its servers.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginMcp {
    pub plugin: String,
    pub source: PathBuf,
    pub servers: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedMcpConfig {
    /// The agent directory the global file was read from. A `url` row's OAuth grant is stored
    /// under it.
    pub agent_dir: PathBuf,
    pub servers: Vec<McpServerEntry>,
    pub errors: Vec<String>,
}

impl LoadedMcpConfig {
    /// Keeps only the servers `names` lists. A name with no server is returned, not stored on
    /// `errors`: a config error makes `McpServers::reload` keep every live server, which would
    /// undo this filter. Connects nothing.
    pub fn select_only(&mut self, names: &[String]) -> Vec<String> {
        self.servers.retain(|server| names.contains(&server.name));
        names
            .iter()
            .filter(|name| !self.servers.iter().any(|server| &&server.name == name))
            .map(|name| format!("MCP server \"{name}\" is not in mcp.json"))
            .collect()
    }

    /// Keeps the rows a seat session with no `mcp` list starts: every plain row, and each frank row
    /// that one of the seat's `grants` reaches (`extension::tools_reached`). A frank row no grant
    /// reaches has no tool a seat can call, so it is not started. Connects nothing and adds no error.
    pub fn keep_reached(&mut self, grants: &[String]) {
        self.servers.retain(|server| {
            server
                .config
                .frank
                .as_ref()
                .is_none_or(|row| frank_tool_api::grants::tools_reached(&row.tools, grants))
        });
    }
}

impl McpServerConfig {
    /// pi's `getMcpToolExposure`: an exact `toolExposure` key wins, then the first matching
    /// `*` pattern in document order, then the server's `exposure`.
    pub fn exposure_of(&self, tool: &str) -> McpExposure {
        if let Some((_, exposure)) = self
            .tool_exposure
            .iter()
            .find(|(pattern, _)| pattern.as_str() == tool)
        {
            return *exposure;
        }
        self.tool_exposure
            .iter()
            .find(|(pattern, _)| pattern.contains('*') && glob_matches(pattern, tool))
            .map_or(self.exposure, |(_, exposure)| *exposure)
    }
}

/// Matches a pattern whose only wildcard is `*`, as pi's `toolPatternRegExp` does.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let Some((head, rest)) = parts.split_first() else {
        return false;
    };
    let Some((tail, middle)) = rest.split_last() else {
        return false;
    };
    let Some(mut remaining) = name.strip_prefix(*head) else {
        return false;
    };
    for part in middle {
        let Some(at) = remaining.find(*part) else {
            return false;
        };
        remaining = &remaining[at + part.len()..];
    }
    remaining.ends_with(*tail)
}

/// Parses a JSON value as `T` when it is an object and reports `Other` for anything else, so a
/// wrongly shaped entry becomes pi's per-server message instead of a serde error for the file.
enum MapOr<T> {
    Map(T),
    Other,
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MapOr<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(MapOrVisitor(PhantomData))
    }
}

struct MapOrVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for MapOrVisitor<T> {
    type Value = MapOr<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        T::deserialize(MapAccessDeserializer::new(map)).map(MapOr::Map)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(MapOr::Other)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(MapOr::Other)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(MapOr::Other)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(MapOr::Other)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(MapOr::Other)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(MapOr::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(MapOr::Other)
    }
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(rename = "mcpServers", default)]
    servers: Option<MapOr<Entries>>,
}

/// The `mcpServers` object as pairs in file order: pi keeps the first of two clashing names, and
/// reports errors in the order the file lists the servers.
struct Entries(Vec<(String, MapOr<RawServer>)>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_map(PairsVisitor(PhantomData))
            .map(Self)
    }
}

struct PairsVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for PairsVisitor<T> {
    type Value = Vec<(String, T)>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut pairs = Vec::new();
        while let Some(pair) = map.next_entry::<String, T>()? {
            pairs.push(pair);
        }
        Ok(pairs)
    }
}

/// `toolExposure` as pairs in file order. A map would sort the patterns, and the first matching
/// pattern has to win in the order the file lists them.
struct ToolPairs(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for ToolPairs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_map(PairsVisitor(PhantomData))
            .map(Self)
    }
}

/// Every field stays loose JSON so each one is checked with pi's text for that field.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawServer {
    #[serde(rename = "type")]
    kind: Option<Value>,
    command: Option<Value>,
    args: Option<Value>,
    env: Option<Value>,
    cwd: Option<Value>,
    url: Option<Value>,
    headers: Option<Value>,
    enabled: Option<Value>,
    timeout: Option<Value>,
    timeout_secs: Option<Value>,
    exposure: Option<Value>,
    tool_exposure: Option<MapOr<ToolPairs>>,
    description: Option<Value>,
    frank: Option<Value>,
    oauth: Option<Value>,
    /// Keys this unit does not read (`auth`, ...); only an override rejects them.
    #[serde(flatten)]
    unknown: BTreeMap<String, IgnoredAny>,
}

impl RawServer {
    /// pi's `isOverride`: no `command`, `url` or `type`. Such an entry only changes a global server.
    fn is_override(&self) -> bool {
        self.command.is_none() && self.url.is_none() && self.kind.is_none()
    }

    fn sets_non_override_key(&self) -> bool {
        !self.unknown.is_empty()
            || self.args.is_some()
            || self.env.is_some()
            || self.cwd.is_some()
            || self.headers.is_some()
            || self.description.is_some()
            || self.timeout.is_some()
            || self.timeout_secs.is_some()
            || self.frank.is_some()
            || self.oauth.is_some()
    }
}

/// Loads the global `mcp.json` from `agent_dir`, then when `project_dir` is given (a trusted
/// project's `.frank`) its project file, then each plugin's servers from `plugins`. A missing file
/// is not an error. Every problem is a string in `errors` prefixed with the file path; the other
/// servers still load. Servers come back in file order, global before project before plugin. A
/// plugin server whose exact name is already configured is refused with an error, and the
/// configured server is kept.
pub fn load(
    agent_dir: &Path,
    project_dir: Option<&Path>,
    plugins: &[PluginMcp],
    mcp: &frank_config::app::McpConfig,
) -> LoadedMcpConfig {
    let mut servers = Vec::new();
    let mut errors = Vec::new();
    read_file(
        &agent_dir.join(&mcp.config_file),
        Scope::Global,
        &mut servers,
        &mut errors,
        mcp,
    );
    if let Some(dir) = project_dir {
        read_file(
            &dir.join(&mcp.config_file),
            Scope::Project,
            &mut servers,
            &mut errors,
            mcp,
        );
    }
    for plugin in plugins {
        read_plugin(plugin, &mut servers, &mut errors, mcp);
    }
    LoadedMcpConfig {
        agent_dir: agent_dir.to_path_buf(),
        servers,
        errors,
    }
}

fn read_file(
    path: &Path,
    scope: Scope,
    servers: &mut Vec<McpServerEntry>,
    errors: &mut Vec<String>,
    mcp: &frank_config::app::McpConfig,
) {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            errors.push(format!("{}: {error}", path.display()));
            return;
        }
    };
    let file: MapOr<RawFile> = match serde_json::from_str(&text) {
        Ok(file) => file,
        Err(error) => {
            errors.push(format!("{}: {error}", path.display()));
            return;
        }
    };
    let entries = match file {
        MapOr::Map(RawFile { servers: None }) => Vec::new(),
        MapOr::Map(RawFile {
            servers: Some(MapOr::Map(Entries(entries))),
        }) => entries,
        _ => {
            let path_text = path.display().to_string();
            errors.push(fill(
                &mcp.text.expected_object,
                &[("path", path_text.as_str())],
            ));
            return;
        }
    };
    for (name, entry) in entries {
        if let Err(message) = add_server(servers, path, scope, &name, entry, mcp) {
            errors.push(format!("{}: {message}", path.display()));
        }
    }
}

/// Adds one plugin's servers as `read_file` adds a file's rows, through the same `add_server`. An
/// exact name that is already configured is refused and the configured server stays, so a plugin
/// never overwrites a server it did not define.
fn read_plugin(
    plugin: &PluginMcp,
    servers: &mut Vec<McpServerEntry>,
    errors: &mut Vec<String>,
    mcp: &frank_config::app::McpConfig,
) {
    let path = plugin.source.as_path();
    for (name, value) in &plugin.servers {
        if let Some(existing) = servers.iter().find(|server| server.name == *name) {
            errors.push(format!(
                "{}: server \"{name}\" is already configured in {}",
                path.display(),
                existing.source.display()
            ));
            continue;
        }
        let entry: MapOr<RawServer> = match serde_json::from_value(value.clone()) {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        if let Err(message) = add_server(servers, path, Scope::Plugin, name, entry, mcp) {
            errors.push(format!("{}: {message}", path.display()));
        }
    }
}

fn add_server(
    servers: &mut Vec<McpServerEntry>,
    path: &Path,
    scope: Scope,
    name: &str,
    entry: MapOr<RawServer>,
    mcp: &frank_config::app::McpConfig,
) -> Result<(), String> {
    if let MapOr::Map(raw) = &entry
        && scope == Scope::Project
        && raw.is_override()
    {
        let Some(base) = servers.iter_mut().find(|server| server.name == name) else {
            return Err(fill(&mcp.text.missing_base, &[("name", name)]));
        };
        if raw.sets_non_override_key() {
            return Err(fill(&mcp.text.override_keys, &[("name", name)]));
        }
        base.config = apply_override(name, &base.config, raw, mcp)?;
        base.override_source = Some(path.to_path_buf());
        return Ok(());
    }
    let config = validate(name, entry, mcp)?;
    check_name_conflict(name, servers.iter().map(|server| server.name.as_str()), mcp)?;
    let server = McpServerEntry {
        name: name.to_owned(),
        scope,
        source: path.to_path_buf(),
        override_source: None,
        config,
    };
    match servers.iter_mut().find(|existing| existing.name == name) {
        Some(existing) => *existing = server,
        None => servers.push(server),
    }
    Ok(())
}

/// Server names that differ only by `-` and `_` would share one tool namespace.
fn namespace(name: &str) -> String {
    name.replace('-', "_")
}

/// The error `load` reports when a new server name shares a tool namespace with another configured
/// server (the names differ only by `-` and `_`). `Ok` when no other name conflicts.
pub fn check_name_conflict<'a>(
    name: &str,
    existing: impl IntoIterator<Item = &'a str>,
    mcp: &frank_config::app::McpConfig,
) -> Result<(), String> {
    match existing
        .into_iter()
        .find(|other| *other != name && namespace(other) == namespace(name))
    {
        Some(other) => Err(fill(
            &mcp.text.conflicting_name,
            &[("name", name), ("other", other)],
        )),
        None => Ok(()),
    }
}

fn apply_override(
    name: &str,
    base: &McpServerConfig,
    raw: &RawServer,
    mcp: &frank_config::app::McpConfig,
) -> Result<McpServerConfig, String> {
    let mut config = base.clone();
    if let Some(value) = &raw.exposure {
        config.exposure = parse_exposure(name, value, &mcp.text.exposure_field, mcp)?;
    }
    if let Some(pairs) = &raw.tool_exposure {
        config.tool_exposure = parse_tool_exposure(name, pairs, mcp)?;
    }
    if let Some(value) = &raw.enabled {
        config.enabled = parse_enabled(name, value, mcp)?;
    }
    Ok(config)
}

/// Validates one server definition before a config writer persists it.
pub fn validate_definition(
    name: &str,
    value: Value,
    mcp: &frank_config::app::McpConfig,
) -> Result<(), String> {
    let entry: MapOr<RawServer> =
        serde_json::from_value(value).map_err(|error| error.to_string())?;
    validate(name, entry, mcp).map(|_| ())
}

/// pi's `validateMcpServerConfig`, check for check and in its order.
fn validate(
    name: &str,
    entry: MapOr<RawServer>,
    mcp: &frank_config::app::McpConfig,
) -> Result<McpServerConfig, String> {
    if !is_valid_name(name) {
        return Err(fill(&mcp.text.invalid_name, &[("name", name)]));
    }
    let MapOr::Map(raw) = entry else {
        return Err(fill(&mcp.text.not_object, &[("name", name)]));
    };
    let frank = match &raw.frank {
        Some(value) => Some(parse_frank(
            name,
            value,
            raw.exposure.is_some() || raw.tool_exposure.is_some(),
            mcp,
        )?),
        None => None,
    };
    let exposure = match &raw.exposure {
        Some(value) => parse_exposure(name, value, &mcp.text.exposure_field, mcp)?,
        None => McpExposure::Direct,
    };
    let tool_exposure = match &raw.tool_exposure {
        Some(pairs) => parse_tool_exposure(name, pairs, mcp)?,
        None => Vec::new(),
    };
    let enabled = match &raw.enabled {
        Some(value) => parse_enabled(name, value, mcp)?,
        None => true,
    };
    let description = match &raw.description {
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(fill(&mcp.text.description_type, &[("name", name)])),
        None => None,
    };
    let timeout_error = || fill(&mcp.text.timeout_type, &[("name", name)]);
    let timeout_secs = match (&raw.timeout, &raw.timeout_secs) {
        (Some(_), Some(_)) => return Err(fill(&mcp.text.timeout_both, &[("name", name)])),
        // `timeout` is milliseconds and 0 disables the request timeout, as the donor does. Values that
        // Duration cannot hold are errors, since `Duration::from_secs_f64` would panic on them.
        (Some(value), None) => match value.as_f64() {
            Some(ms) if ms >= 0.0 && Duration::try_from_secs_f64(ms / 1000.0).is_ok() => {
                Some(ms / 1000.0)
            }
            _ => return Err(timeout_error()),
        },
        (None, Some(value)) => match value.as_f64() {
            Some(secs) if secs > 0.0 && Duration::try_from_secs_f64(secs).is_ok() => Some(secs),
            _ => return Err(fill(&mcp.text.timeout_secs_type, &[("name", name)])),
        },
        (None, None) => None,
    };
    let kind = raw.kind.as_ref();
    if kind.and_then(Value::as_str) == Some("sse") {
        return Err(fill(&mcp.text.legacy_sse, &[("name", name)]));
    }
    let kind_is =
        |names: &[&str]| kind.is_none_or(|kind| kind.as_str().is_some_and(|k| names.contains(&k)));
    let url = raw.url.as_ref().and_then(Value::as_str);
    let command = raw.command.as_ref().and_then(Value::as_str);
    let transport = match (url, command) {
        (Some(url), _) if kind_is(&["http", "streamable-http"]) => {
            if !is_http_url(url) {
                return Err(fill(&mcp.text.url_scheme, &[("name", name)]));
            }
            let headers = match &raw.headers {
                Some(value) => string_record(value)
                    .ok_or_else(|| fill(&mcp.text.headers_type, &[("name", name)]))?,
                None => BTreeMap::new(),
            };
            McpTransport::Http {
                url: url.to_owned(),
                headers,
            }
        }
        (_, Some(command)) if kind_is(&["stdio"]) => {
            let args = match &raw.args {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>(),
                Some(_) => None,
                None => Some(Vec::new()),
            }
            .ok_or_else(|| fill(&mcp.text.args_type, &[("name", name)]))?;
            let env = match &raw.env {
                Some(value) => string_record(value)
                    .ok_or_else(|| fill(&mcp.text.env_type, &[("name", name)]))?,
                None => BTreeMap::new(),
            };
            let cwd = match &raw.cwd {
                Some(Value::String(dir)) => Some(dir.clone()),
                Some(_) => return Err(fill(&mcp.text.cwd_type, &[("name", name)])),
                None => None,
            };
            McpTransport::Stdio {
                command: command.to_owned(),
                args,
                env,
                cwd,
            }
        }
        _ => {
            return Err(fill(&mcp.text.needs_transport, &[("name", name)]));
        }
    };
    if frank.is_some() && matches!(transport, McpTransport::Http { .. }) {
        return Err(format!(
            "mcp server {name}: a frank object needs a stdio row, not a url"
        ));
    }
    let oauth = match &raw.oauth {
        Some(value) => Some(parse_oauth(name, value)?),
        None => None,
    };
    if oauth.is_some() && !matches!(transport, McpTransport::Http { .. }) {
        return Err(format!(
            "mcp server {name}: an oauth object needs a url row, not a command"
        ));
    }
    Ok(McpServerConfig {
        enabled,
        timeout_secs,
        exposure,
        tool_exposure,
        description,
        transport,
        frank,
        oauth,
        editor: false,
    })
}

/// Checks the `oauth` object of a `url` row. Every key is optional, because a server that
/// publishes its metadata is discovered instead, and a blank value counts as unset.
fn parse_oauth(name: &str, value: &Value) -> Result<OAuthRow, String> {
    if !value.is_object() {
        return Err(format!("mcp server {name}: oauth must be an object"));
    }
    let row: OAuthRowFile = serde_json::from_value(value.clone())
        .map_err(|error| format!("mcp server {name}: oauth: {error}"))?;
    Ok(OAuthRow {
        authorization_url: row
            .authorization_url
            .filter(|value| !value.trim().is_empty()),
        token_url: row.token_url.filter(|value| !value.trim().is_empty()),
        client_id: row.client_id.filter(|value| !value.trim().is_empty()),
        client_secret: row.client_secret.filter(|value| !value.trim().is_empty()),
        scope: row.scope.filter(|value| !value.trim().is_empty()),
    })
}

/// The `oauth` object in the file. It is the strict shape, kept apart from `OAuthRow` so a blank
/// value is dropped at the boundary and the rest of Frank sees only unset or a real value.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OAuthRowFile {
    authorization_url: Option<String>,
    token_url: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    scope: Option<String>,
}

/// Checks the `frank` object of a row: a JSON object with strict keys, a positive hook timeout,
/// and tool names the agents can see.
fn parse_frank(
    name: &str,
    value: &Value,
    exposure_set: bool,
    mcp: &frank_config::app::McpConfig,
) -> Result<FrankRow, String> {
    if !value.is_object() {
        return Err(format!("mcp server {name}: frank must be an object"));
    }
    if exposure_set {
        return Err(format!(
            "mcp server {name}: exposure and toolExposure do not apply to a frank row"
        ));
    }
    let row: FrankRow = serde_json::from_value(value.clone())
        .map_err(|error| format!("mcp server {name}: frank: {error}"))?;
    if row.hook_timeout_ms == Some(0) {
        return Err(format!(
            "mcp server {name}: frank hookTimeoutMs must be a positive integer"
        ));
    }
    for (tool, agent_name) in &row.tools {
        for part in [tool.as_str(), agent_name.as_str()] {
            if !is_tool_name(part, mcp.max_tool_name_length) {
                return Err(format!(
                    "mcp server {name}: frank tool name {part:?} must be 1 to {} ASCII letters, digits, _ or -",
                    mcp.max_tool_name_length
                ));
            }
        }
    }
    Ok(row)
}

pub fn is_tool_name(name: &str, max_len: usize) -> bool {
    !name.is_empty()
        && name.len() <= max_len
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn string_record(value: &Value) -> Option<BTreeMap<String, String>> {
    value
        .as_object()?
        .iter()
        .map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect()
}

fn parse_enabled(
    name: &str,
    value: &Value,
    mcp: &frank_config::app::McpConfig,
) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| fill(&mcp.text.enabled_type, &[("name", name)]))
}

fn parse_exposure(
    name: &str,
    value: &Value,
    field: &str,
    mcp: &frank_config::app::McpConfig,
) -> Result<McpExposure, String> {
    match value.as_str() {
        Some("direct") => Ok(McpExposure::Direct),
        Some("hidden") => Ok(McpExposure::Hidden),
        Some(mode @ ("codemode" | "deferred")) => Err(fill(
            &mcp.text.exposure_unsupported,
            &[("name", name), ("mode", mode)],
        )),
        _ => Err(fill(
            &mcp.text.exposure_value,
            &[("name", name), ("field", field)],
        )),
    }
}

fn parse_tool_exposure(
    name: &str,
    pairs: &MapOr<ToolPairs>,
    mcp: &frank_config::app::McpConfig,
) -> Result<Vec<(String, McpExposure)>, String> {
    let MapOr::Map(ToolPairs(pairs)) = pairs else {
        return Err(fill(&mcp.text.tool_exposure_map, &[("name", name)]));
    };
    pairs
        .iter()
        .map(|(tool, value)| {
            let field = fill(&mcp.text.tool_exposure_field, &[("tool", tool.as_str())]);
            let exposure = parse_exposure(name, value, &field, mcp)?;
            Ok((tool.clone(), exposure))
        })
        .collect()
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_http_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https"))
}

/// Resolves one config value as pi's `resolveConfigValueOrThrow` does. A `!` prefix runs the rest
/// through the configured shell and uses its trimmed stdout. Otherwise `$NAME` and `${NAME}` read the variable
/// from `env`, then from the process environment; `$$` and `$!` are a literal `$` and `!`.
pub async fn resolve_value(
    config: &str,
    description: &str,
    env: Option<&BTreeMap<String, String>>,
    mcp: &frank_config::app::McpConfig,
    caps: &McpSettings,
) -> Result<String, String> {
    if let Some(command) = config.strip_prefix('!') {
        return match run_command(command, mcp, caps).await? {
            Some(value) => Ok(value),
            None => Err(fill(
                &mcp.text.resolve_command,
                // The command line can hold a credential of its own.
                &[("description", description), ("command", super::mask::MASK)],
            )),
        };
    }
    let parts = parse_template(config);
    let mut value = String::new();
    let mut missing: Vec<&str> = Vec::new();
    for part in &parts {
        match part {
            Part::Literal(text) => value.push_str(text),
            Part::Env(name) => match lookup_env(name, env) {
                Some(found) => value.push_str(&found),
                None if !missing.contains(&name.as_str()) => missing.push(name),
                None => {}
            },
        }
    }
    match missing.as_slice() {
        [] => Ok(value),
        [name] => Err(fill(
            &mcp.text.resolve_env_missing,
            &[("description", description), ("name", *name)],
        )),
        names => Err(fill(
            &mcp.text.resolve_env_missing_many,
            &[
                ("description", description),
                ("names", names.join(", ").as_str()),
            ],
        )),
    }
}

/// Resolves a stdio server's `env` values. A failure names the server and the key.
pub async fn resolve_env(
    server: &str,
    env: &BTreeMap<String, String>,
    mcp: &frank_config::app::McpConfig,
    caps: &McpSettings,
) -> Result<BTreeMap<String, String>, String> {
    let mut resolved = BTreeMap::new();
    for (key, value) in env {
        let description = fill(
            &mcp.text.env_description,
            &[("server", server), ("key", key.as_str())],
        );
        resolved.insert(
            key.clone(),
            resolve_value(value, &description, None, mcp, caps).await?,
        );
    }
    Ok(resolved)
}

enum Part {
    Literal(String),
    Env(String),
}

fn parse_template(config: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = config;
    while let Some(dollar) = rest.find('$') {
        push_literal(&mut parts, &rest[..dollar]);
        let after = &rest[dollar + 1..];
        match after.chars().next() {
            Some('$' | '!') => {
                push_literal(&mut parts, &after[..1]);
                rest = &after[1..];
            }
            Some('{') => match after[1..].find('}') {
                Some(close) => {
                    let end = close + 1;
                    let name = &after[1..end];
                    if is_env_name(name) {
                        parts.push(Part::Env(name.to_owned()));
                    } else {
                        push_literal(&mut parts, &rest[dollar..dollar + end + 2]);
                    }
                    rest = &after[end + 1..];
                }
                None => {
                    push_literal(&mut parts, "$");
                    rest = after;
                }
            },
            _ => {
                let len = identifier_len(after);
                if len > 0 {
                    parts.push(Part::Env(after[..len].to_owned()));
                    rest = &after[len..];
                } else {
                    push_literal(&mut parts, "$");
                    rest = after;
                }
            }
        }
    }
    push_literal(&mut parts, rest);
    parts
}

fn push_literal(parts: &mut Vec<Part>, text: &str) {
    if text.is_empty() {
        return;
    }
    match parts.last_mut() {
        Some(Part::Literal(last)) => last.push_str(text),
        _ => parts.push(Part::Literal(text.to_owned())),
    }
}

/// Length of the leading `[A-Za-z_][A-Za-z0-9_]*` identifier, or 0.
fn identifier_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    match bytes.first() {
        Some(first) if first.is_ascii_alphabetic() || *first == b'_' => {
            1 + bytes[1..]
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
                .count()
        }
        _ => 0,
    }
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty() && identifier_len(name) == name.len()
}

fn lookup_env(name: &str, env: Option<&BTreeMap<String, String>>) -> Option<String> {
    env.and_then(|vars| vars.get(name))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// Runs `command` through the configured shell with stdin and stderr closed. Returns the trimmed
/// stdout, or `None` when the command fails, prints nothing, or runs past the configured timeout.
/// Stdout over `commandOutputMaxBytes` is an error naming that key, and the process group is killed.
async fn run_command(
    command: &str,
    mcp: &frank_config::app::McpConfig,
    caps: &McpSettings,
) -> Result<Option<String>, String> {
    let timeout = Duration::from_secs(mcp.command_timeout_secs);
    // Its own group, so stopping the command reaches the pipeline children the shell started.
    // Killing only the shell leaves those children, and the drain task blocked on their pipe.
    let Ok(mut child) = Command::new(&mcp.command_shell)
        .arg(&mcp.command_shell_flag)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    else {
        return Ok(None);
    };
    let pgid = child.id().and_then(Pgid::new);
    let Some(mut stdout) = child.stdout.take() else {
        stop_command(pgid, &mut child).await;
        return Ok(None);
    };
    let limit = caps.command_output_max_bytes;
    let over = Arc::new(AtomicBool::new(false));
    let reader_over = Arc::clone(&over);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    // A grandchild can keep the pipe open after the shell exits, so the read is bounded below
    // instead of awaited. The handle is aborted when the group is killed, so the task does not
    // stay after the stop.
    let reader = tokio::spawn(async move {
        let read = drain_capped(&mut stdout, limit, &reader_over).await;
        let _ = sender.send(read);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if over.load(Ordering::Relaxed) {
            stop_command(pgid, &mut child).await;
            reader.abort();
            return Err(output_over(limit));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                let left = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(Duration::from_millis(mcp.command_poll_ms).min(left)).await;
            }
            _ => {
                stop_command(pgid, &mut child).await;
                reader.abort();
                return Ok(None);
            }
        }
    };
    let bytes = match tokio::time::timeout(timeout, receiver).await {
        Ok(Ok(Ok(bytes))) => Some(bytes),
        _ => {
            // The shell has gone and a child still holds the pipe. Stop the group and the drain.
            stop_command(pgid, &mut child).await;
            reader.abort();
            None
        }
    };
    if over.load(Ordering::Relaxed) {
        stop_command(pgid, &mut child).await;
        reader.abort();
        return Err(output_over(limit));
    }
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    if !status.success() {
        return Ok(None);
    }
    let value = String::from_utf8_lossy(&bytes).trim().to_owned();
    Ok((!value.is_empty()).then_some(value))
}

/// Reads `stdout` to its end in fixed chunks, keeping at most `limit` bytes. Past the limit it sets
/// `over` and keeps reading without storing, so the child never blocks on a full pipe.
async fn drain_capped(
    stdout: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
    over: &AtomicBool,
) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stdout.read(&mut chunk).await {
            Ok(0) => return Ok(kept),
            Ok(_) if over.load(Ordering::Relaxed) => {}
            Ok(n) if kept.len() + n > limit => {
                kept = Vec::new();
                over.store(true, Ordering::Relaxed);
            }
            Ok(n) => kept.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn output_over(limit: usize) -> String {
    format!("MCP command stdout exceeds mcp.commandOutputMaxBytes ({limit} bytes)")
}

/// SIGKILLs the command's process group, then reaps the shell when this task still owns it.
async fn stop_command(pgid: Option<Pgid>, child: &mut tokio::process::Child) {
    if let Some(pgid) = pgid {
        kill_group(pgid);
    } else {
        let _ = child.kill().await;
        return;
    }
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.wait().await;
    }
}

