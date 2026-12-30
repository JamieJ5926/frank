mod chat_app;
mod chat_commands;
mod chat_keys;
mod chat_state;
mod cli_args;
mod cli_commands;
mod cli_inspect;
mod coding_extension;
mod coding_runtime;
mod coding_settings;
mod coding_theme;
mod common;
mod config;
mod mcp_client;
mod mcp_config;
mod mcp_edge;
mod panel;
mod resources;
mod rpc;
mod session;
mod support;
mod tools_ask;
mod tools_bash;
mod tools_files;
mod tools_search;
mod tools_task;
mod tools_todo;
mod tools_web;
mod tools_yield;
mod tui_agents;
mod tui_chat;
mod tui_footer;
mod tui_goal;
mod tui_keys;
mod tui_loop;
mod tui_plan;

pub use chat_app::ChatAppText;
pub use chat_commands::ChatCommandsText;
pub use chat_keys::ChatKeysText;
pub use chat_state::ChatStateText;
pub use cli_args::CliArgsText;
pub use cli_commands::CliCommandsText;
pub use cli_inspect::CliInspectText;
pub use coding_extension::ExtensionText;
pub use coding_runtime::RuntimeText;
pub use coding_settings::SettingsText;
pub use coding_theme::ThemeText;
pub use common::CommonText;
pub use config::ConfigText;
pub use frank_fmt::text::fill;
pub use mcp_client::McpClientText;
pub use mcp_config::McpConfigText;
pub use mcp_edge::McpEdgeText;
pub use panel::PanelText;
pub use resources::ResourcesText;
pub use rpc::RpcText;
pub use session::SessionText;
pub use support::SupportText;
pub use tools_ask::AskText;
pub use tools_bash::BashText;
pub use tools_files::FilesText;
pub use tools_search::SearchText;
pub use tools_task::TaskText;
pub use tools_todo::TodoText;
pub use tools_web::WebText;
pub use tools_yield::YieldText;
pub use tui_agents::AgentsText;
pub use tui_chat::TuiChatText;
pub use tui_footer::FooterText;
pub use tui_goal::GoalText;
pub use tui_keys::TuiKeysText;
pub use tui_loop::LoopText;
pub use tui_plan::PlanText;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, DeserializeSeed, Error as _, MapAccess, Visitor},
    forward_to_deserialize_any,
};

/// The `assets/text` files the table merges, in the order it lists its sections, each with the copy
/// compiled in as its fallback. They are read from the shipped assets directory first, so an edit
/// takes effect without a rebuild. Header-only fallbacks can be inline: keep their disk paths
/// here so an override is still loaded and watched.
const AREAS: [(&str, &str); 30] = [
    (
        "text/chat-app.toml",
        include_str!("../../../assets/text/chat-app.toml"),
    ),
    (
        "text/chat-commands.toml",
        include_str!("../../../assets/text/chat-commands.toml"),
    ),
    (
        "text/chat-state.toml",
        include_str!("../../../assets/text/chat-state.toml"),
    ),
    (
        "text/cli-args.toml",
        include_str!("../../../assets/text/cli-args.toml"),
    ),
    (
        "text/cli-commands.toml",
        include_str!("../../../assets/text/cli-commands.toml"),
    ),
    (
        "text/cli-inspect.toml",
        include_str!("../../../assets/text/cli-inspect.toml"),
    ),
    (
        "text/cli-rpc.toml",
        include_str!("../../../assets/text/cli-rpc.toml"),
    ),
    (
        "text/coding-config.toml",
        include_str!("../../../assets/text/coding-config.toml"),
    ),
    (
        "text/coding-extension.toml",
        include_str!("../../../assets/text/coding-extension.toml"),
    ),
    (
        "text/coding-resources.toml",
        include_str!("../../../assets/text/coding-resources.toml"),
    ),
    (
        "text/coding-runtime.toml",
        include_str!("../../../assets/text/coding-runtime.toml"),
    ),
    (
        "text/coding-session.toml",
        include_str!("../../../assets/text/coding-session.toml"),
    ),
    (
        "text/coding-settings.toml",
        include_str!("../../../assets/text/coding-settings.toml"),
    ),
    (
        "text/coding-support.toml",
        include_str!("../../../assets/text/coding-support.toml"),
    ),
    (
        "text/coding-theme.toml",
        include_str!("../../../assets/text/coding-theme.toml"),
    ),
    (
        "text/common.toml",
        include_str!("../../../assets/text/common.toml"),
    ),
    ("text/keys.toml", include_str!("../../../assets/text/keys.toml")),
    (
        "text/mcp-client.toml",
        include_str!("../../../assets/text/mcp-client.toml"),
    ),
    (
        "text/mcp-edge.toml",
        include_str!("../../../assets/text/mcp-edge.toml"),
    ),
    ("text/panel.toml", "[panel]\n"),
    (
        "text/tools-agent.toml",
        include_str!("../../../assets/text/tools-agent.toml"),
    ),
    ("text/tools-bash.toml", "[tools.bash]\n"),
    (
        "text/tools-files.toml",
        include_str!("../../../assets/text/tools-files.toml"),
    ),
    (
        "text/tools-search.toml",
        include_str!("../../../assets/text/tools-search.toml"),
    ),
    (
        "text/tools-web.toml",
        include_str!("../../../assets/text/tools-web.toml"),
    ),
    ("text/tools-yield.toml", "[tools.yield]\n"),
    (
        "text/tools-yield-rule.toml",
        include_str!("../../../assets/text/tools-yield-rule.toml"),
    ),
    (
        "text/tools-todo-status.toml",
        include_str!("../../../assets/text/tools-todo-status.toml"),
    ),
    ("text/tui.toml", include_str!("../../../assets/text/tui.toml")),
    (
        "text/tui-redesign.toml",
        include_str!("../../../assets/text/tui-redesign.toml"),
    ),
];

/// The root keys of `TextTable`. `missing_section_behind_stray_root` drops any other root key
/// before it looks for a missing field, so a stray key cannot hide the missing one.
const TEXT_TABLE_KEYS: [&str; 17] = [
    "common",
    "config",
    "settings",
    "runtime",
    "support",
    "theme",
    "extension",
    "session",
    "resources",
    "tools",
    "mcp",
    "panel",
    "tui",
    "chat",
    "cli",
    "rpc",
    "ai",
];

/// The `[text]` table of app.toml. An empty `file` means the shipped `assets/text` files.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextConfig {
    pub file: PathBuf,
}

/// The whole text table, one field per top-level section. `AppDoc` skips it when
/// deserializing, and `load` fills it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextTable {
    pub common: CommonText,
    pub config: ConfigText,
    pub settings: SettingsText,
    pub runtime: RuntimeText,
    pub support: SupportText,
    pub theme: ThemeText,
    pub extension: ExtensionText,
    pub session: SessionText,
    pub resources: ResourcesText,
    pub tools: ToolsText,
    pub mcp: McpText,
    pub panel: PanelText,
    pub tui: TuiText,
    pub chat: ChatText,
    pub cli: CliText,
    pub rpc: RpcText,
    /// The `[ai]` key. `load` parses its value as the caller's type; this table only accepts the key.
    pub ai: toml::Table,
}

/// The `[tools]` section: one field per built-in tool that prints strings of its own, each the
/// `[tools.<tool name>]` section beside it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolsText {
    pub ask: AskText,
    pub todo: TodoText,
    pub task: TaskText,
    pub bash: BashText,
    pub files: FilesText,
    pub search: SearchText,
    pub webfetch: WebText,
    pub r#yield: YieldText,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpText {
    pub client: McpClientText,
    pub config: McpConfigText,
    pub edge: McpEdgeText,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TuiText {
    pub footer: FooterText,
    pub chat: TuiChatText,
    pub keys: TuiKeysText,
    pub r#loop: LoopText,
    pub plan: PlanText,
    pub goal: GoalText,
    pub agents: AgentsText,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatText {
    pub commands: ChatCommandsText,
    pub app: ChatAppText,
    pub state: ChatStateText,
    pub keys: ChatKeysText,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CliText {
    pub inspect: CliInspectText,
    pub commands: CliCommandsText,
    pub args: CliArgsText,
}

/// Loads the text table. `[ai]` is frank-ai's section and this crate cannot name its type, so the
/// caller names it as `Ai`, and `install_ai` receives the value once the whole file has parsed. An
/// empty `file` installs nothing: frank-ai's table already starts as its embedded copy.
pub fn load<Ai: DeserializeOwned>(
    config: &TextConfig,
    install_ai: impl FnOnce(Ai),
) -> Result<TextTable> {
    if config.file.as_os_str().is_empty() {
        return embedded();
    }
    let origin = config.file.display().to_string();
    let text = std::fs::read_to_string(&config.file)
        .with_context(|| format!("reading text table file {origin}"))?;
    let (table, ai) = parse_override::<Ai>(&text, &origin)?;
    install_ai(ai);
    Ok(table)
}

/// The files the shipped table is read from, under the shipped assets directory `dir`.
pub fn shipped_files(dir: &Path) -> impl Iterator<Item = PathBuf> {
    AREAS.iter().map(move |(rel, _)| dir.join(rel))
}

/// The shipped table. Each file is read from the shipped assets directory and merged per key over
/// its compiled-in copy, so a key the file lacks comes from that copy. The files are read on each
/// call, so an edit is picked up by the next load.
fn embedded() -> Result<TextTable> {
    let mut merged = toml::Table::new();
    for (rel, embedded) in AREAS {
        let parse = |text: &str| {
            toml::from_str::<toml::Table>(text).with_context(|| format!("text table {rel}"))
        };
        merge_tables(&mut merged, parse(embedded)?);
        merge_tables(&mut merged, parse(&shipped_or_embedded(rel, embedded)?)?);
    }
    // frank-ai embeds its own [ai] section and this table never installs it, so the built-in table
    // leaves it empty.
    merged.insert("ai".to_owned(), toml::Value::Table(toml::Table::new()));
    deserialize_table(merged, "assets/text")
}

/// The shipped assets directory, found on the first text load. That load runs at startup, so an
/// install that flips the launcher later does not move this process to a newer generation.
static SHIPPED_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The text of `rel` from the shipped assets directory, which the caller merges per key over
/// `embedded`. Only a file the install did not ship returns `embedded` itself; any other read error
/// fails naming the path.
fn shipped_or_embedded(rel: &str, embedded: &str) -> Result<String> {
    let dir = SHIPPED_DIR
        .get_or_init(frank_fs::assets::shipped_dir)
        .as_ref()
        .map_err(|error| anyhow::Error::msg(error.clone()))?;
    let path = dir.join(rel);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(embedded.to_owned()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn merge_tables(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match into.remove(&key) {
            Some(toml::Value::Table(mut dst)) => {
                if let toml::Value::Table(src) = value {
                    merge_tables(&mut dst, src);
                    into.insert(key, toml::Value::Table(dst));
                } else {
                    into.insert(key, value);
                }
            }
            _ => {
                into.insert(key, value);
            }
        }
    }
}

/// Deserializes a merged document into the typed table. Keys from a newer install that this
/// program does not declare are ignored, so an older program can still read newer shipped text;
/// a missing key still fails naming the field.
fn deserialize_table(doc: toml::Table, origin: &str) -> Result<TextTable> {
    TextTable::deserialize(Lenient(toml::Value::Table(doc)))
        .with_context(|| format!("text table {origin}"))
}

/// A `toml::Value` deserializer that drops keys a struct does not declare. `deny_unknown_fields`
/// stays on the text structs so `parse_override` still reports a typo in a person's own text file;
/// only the shipped read path uses this wrapper.
struct Lenient(toml::Value);

impl<'de> Deserializer<'de> for Lenient {
    type Error = toml::de::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.0.deserialize_any(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.0.deserialize_option(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.0 {
            toml::Value::Table(table) => visitor.visit_map(LenientMap {
                entries: table
                    .into_iter()
                    .filter(|(key, _)| fields.contains(&key.as_str()))
                    .collect::<Vec<_>>()
                    .into_iter(),
                value: None,
            }),
            other => other.deserialize_struct(name, fields, visitor),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        unit unit_struct newtype_struct seq tuple tuple_struct map enum
        identifier ignored_any
    }
}

struct LenientMap {
    entries: std::vec::IntoIter<(String, toml::Value)>,
    value: Option<toml::Value>,
}

impl<'de> MapAccess<'de> for LenientMap {
    type Error = toml::de::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        match self.entries.next() {
            Some((key, value)) => {
                self.value = Some(value);
                seed.deserialize(toml::Value::String(key)).map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let value = self
            .value
            .take()
            .ok_or_else(|| toml::de::Error::custom("missing value"))?;
        seed.deserialize(Lenient(value))
    }
}

/// The `[ai]` section parses first, as the caller's type, so its errors keep their line and column.
/// The rest of the table parses from the same text afterwards.
fn parse_override<Ai: DeserializeOwned>(text: &str, origin: &str) -> Result<(TextTable, Ai)> {
    let ai = toml::from_str::<AiSection<Ai>>(text)
        .with_context(|| format!("text table {origin}"))?
        .ai;
    Ok((parse_table(text, origin)?, ai))
}

/// Only the `[ai]` key. The other keys belong to `TextTable` and are not rejected here.
#[derive(Deserialize)]
struct AiSection<Ai> {
    ai: Ai,
}

fn parse_table(text: &str, origin: &str) -> Result<TextTable> {
    match toml::from_str::<TextTable>(text) {
        Ok(table) => Ok(table),
        Err(err) => {
            if err.to_string().contains("missing field") {
                return Err(err).context(format!("text table {origin}"));
            }
            if let Some(missing) = missing_section_behind_stray_root(text) {
                return Err(missing).context(format!("text table {origin}"));
            }
            Err(err).context(format!("text table {origin}"))
        }
    }
}

fn missing_section_behind_stray_root(text: &str) -> Option<toml::de::Error> {
    let doc: toml::Table = toml::from_str(text).ok()?;
    let known: toml::Table = doc
        .into_iter()
        .filter(|(key, _)| TEXT_TABLE_KEYS.contains(&key.as_str()))
        .collect();
    let rendered = toml::to_string(&known).ok()?;
    match toml::from_str::<TextTable>(&rendered) {
        Err(err) if err.to_string().contains("missing field") => Some(err),
        _ => None,
    }
}

