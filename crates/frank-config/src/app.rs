//! Config loader. Reads `assets/config/app.toml`, which is embedded at build time: the default
//! model, the context file names, the tool output limits and the chat's layout values from `[chat]`
//! and `[chat.footer]`. The chat look is not in app.toml: it comes from
//! the theme file (see `chat_theme`). The chat's preferences and key bindings are settings keys and
//! `assets/config/keybindings.toml`, not app.toml. The agent directory name and env override are here too.
//! `FRANK_APP_CONFIG` names a file that replaces the embedded `app.toml` for the process, with the
//! same schema. Layered settings are in `frank-settings`.
//!
//! A section whose code lives in another module (`[bash]` in `host::bash_config`, `[children]` in
//! `supervisor`) is kept here as the table it read. That module parses it, so this loader names
//! neither one, and the config crate has no edge back to the modules that read it.

use std::env;
use std::ffi::OsString;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail, ensure};
use crate::text::{TextConfig, TextTable};
use frank_fmt::truncate::ToolLimits;
use serde::Deserialize;

pub const APP_TOML: &str = include_str!("../../../assets/config/app.toml");
pub const APP_CONFIG_ENV: &str = "FRANK_APP_CONFIG";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppDoc {
    /// The catalog row used when a command names no model.
    pub default_model: String,
    /// Agent directory name under the home directory.
    pub agent_dir_name: String,
    /// Env var overriding the agent directory.
    pub agent_dir_env: String,
    /// Env var overriding the session directory.
    pub session_dir_env: String,
    /// Sessions directory name under the agent directory.
    pub sessions_dir_name: String,
    /// Env var the `--profile` flag falls back to.
    pub profile_env: String,
    /// Project config directory name under the cwd.
    pub project_config_dir: String,
    /// Seat directory name under the agent directory and the project config directory.
    pub agents_dir_name: String,
    /// Playbook directory name under the agent directory and the project config directory.
    pub playbooks_dir_name: String,
    /// Context file names read from each directory, in order: the first one present wins.
    pub context_file_names: Vec<String>,
    /// Skip context-file discovery, so no `AGENTS.md`-like file is loaded.
    pub no_context_files: bool,
    /// The file name `--export` writes when it gets no output path. `{name}` becomes the
    /// session file's name without a trailing `.jsonl`.
    pub export_html_name: String,
    /// The file name `/dump` writes in the working directory when it gets no path.
    pub prompt_dump_name: String,
    /// The file `frank vault open` writes as the agent folder's index.
    pub agent_vault_index: String,
    /// The Obsidian settings folder `frank vault open` creates in the agent folder.
    pub obsidian_dir_name: String,
    /// The file in the Obsidian settings folder, written only when absent.
    pub obsidian_app_file: String,
    /// The body of the Obsidian app file.
    pub obsidian_app_body: String,
    /// Output limits for the built-in tools.
    pub tools: ToolLimits,
    /// Asset lookup and seeding, from `[assets]`.
    pub assets: AssetsConfig,
    /// The directory `local://` paths resolve under, from `[tools] localDir`. Empty means
    /// `local/<root session id>/` under the agent scratch dir. Filled by `parse_app`, not serde.
    #[serde(skip)]
    pub local_dir: PathBuf,
    /// The chat's layout values, from `[chat]` and `[chat.footer]`. The look is in a theme.
    pub chat: ChatConfig,
    /// The `[bash]` table as read. `host::bash_config::from_doc` parses it.
    pub bash: toml::Table,
    /// Limits for auto-compaction, from `[compaction]`.
    pub compaction: CompactionLimits,
    /// MCP server config file name and client limits, from `[mcp]`.
    pub mcp: McpConfig,
    /// Where a shared session page goes, from `[share]`.
    pub share: ShareConfig,
    /// The `[children]` table as read. `supervisor::children_from_doc` parses it.
    pub children: toml::Table,
    /// Skill discovery and limits, from `[skills]`.
    pub skills: SkillsConfig,
    /// Context-file import limits, from `[context]`.
    pub context: ContextConfig,
    /// Prompt template discovery and limits, from `[promptTemplates]`.
    pub prompt_templates: PromptTemplatesConfig,
    /// The strings Frank prints, from `[text]`. An empty `file` means the embedded table.
    pub text: TextConfig,
    /// The resolved table `load` fills from `text`. Consumers read strings from here.
    #[serde(skip)]
    pub text_table: Filled<TextTable>,
}

/// A value serde skips and `finish` fills, so deserializing builds nothing to throw away. It reads
/// as the value itself. `load` and `load_embedded` never return one unfilled.
#[derive(Debug, Clone, PartialEq)]
pub struct Filled<T>(Option<T>);

impl<T> Default for Filled<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Deref for Filled<T> {
    type Target = T;

    fn deref(&self) -> &T {
        match &self.0 {
            Some(value) => value,
            None => unreachable!(),
        }
    }
}

/// Asset lookup and seeding, from `[assets]`. A bundled file is read nearest root first: the
/// project's config directory, the agent directory, then `defaultsDirName` under the agent
/// directory. `seatPrefixes` names the `assets/` trees that are seat instruction text.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssetsConfig {
    /// Directory under the agent directory that holds the seeded shipped files.
    pub defaults_dir_name: String,
    /// `assets/` path prefixes that hold seat instructions, never seeded from the binary.
    pub seat_prefixes: Vec<String>,
}

impl AssetsConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.defaults_dir_name.is_empty(),
            "[assets] defaultsDirName must not be empty"
        );
        ensure!(
            !self.defaults_dir_name.contains('/'),
            "[assets] defaultsDirName must be one directory name"
        );
        Ok(())
    }
}

/// Where `/share` and `frank share` put a sealed session page, from `[share]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShareConfig {
    /// The store a sealed page goes to: `gist`, through `gistCommand`, or `server`, through
    /// `serverUrl`.
    pub store: String,
    /// The viewer a link opens. `{id}` becomes the store's id, and the key follows as the
    /// fragment. Empty opens the store's own address instead.
    pub viewer_url: String,
    /// The endpoint `store = "server"` posts the sealed page to, and the fallback a refused gist
    /// uses. Empty turns both off.
    pub server_url: String,
    /// The command a gist store runs: `<command> gist create` with the sealed page on its input.
    pub gist_command: String,
    /// The file name the sealed page takes in the gist.
    pub gist_file_name: String,
    /// The gist's description line.
    pub gist_description: String,
    /// The largest sealed page a store accepts, in bytes.
    pub max_bytes: usize,
    /// The file `frank share open` writes the decrypted page to, under the temporary directory.
    /// `{id}` becomes the store's id.
    pub open_name: String,
    /// The command `frank share open` runs on the written page. `--print` skips it.
    pub open_command: String,
    /// Seconds a server store's upload or fetch waits for the endpoint's answer before it is
    /// cancelled. 0 counts as 1. The gist store runs gh with no timeout.
    pub timeout_secs: u64,
}

/// Settings for the MCP client, from `[mcp]`. `configFile` names the server file read from the
/// agent directory and from a trusted project's `.frank` directory.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfig {
    /// File name of the MCP server config.
    pub config_file: String,
    /// Seconds a `!command` credential value may run before the lookup fails.
    pub command_timeout_secs: u64,
    /// Milliseconds between polls of a running `!command` child.
    pub command_poll_ms: u64,
    /// Shell that runs a `!command` credential value. Read as one environment-variable read only
    /// when it is one of the command shells in `COMMAND_SHELLS`.
    pub command_shell: String,
    /// Flag before the command text.
    pub command_shell_flag: String,
    /// Seconds a request waits for its response before it is cancelled and fails.
    pub request_timeout_secs: u64,
    /// Protocol versions offered at initialize, newest first.
    pub protocol_versions: Vec<String>,
    /// Client name sent at initialize.
    pub client_name: String,
    /// Seconds a server has to connect at startup. A server still connecting after this is
    /// closed and reported as a failure.
    pub startup_wait_secs: u64,
    /// Bytes of an MCP tool's text result kept. Longer text is cut in the middle.
    pub output_max_bytes: usize,
    /// Longest model-facing MCP tool name, in chars. A longer name is shortened and suffixed with a hash.
    pub max_tool_name_length: usize,
    /// Milliseconds to wait before each retry of a connect to a `url` server that answers 408,
    /// 429 or 5xx. One entry per retry, so the default makes three attempts.
    pub http_retry_delays_ms: Vec<u64>,
    /// Milliseconds the closing DELETE to a `url` server may take before it is abandoned.
    pub http_close_timeout_ms: u64,
    /// Bytes one SSE event from a `url` server may hold. A longer event fails the request.
    pub http_max_sse_event_bytes: usize,
    /// Localhost port `frank mcp login` listens on for the browser redirect. The redirect URI is
    /// `http://127.0.0.1:<port>/callback`.
    pub oauth_callback_port: u16,
    /// Seconds `frank mcp login` waits for the browser after it shows the authorize URL.
    pub oauth_login_timeout_secs: u64,
    /// Seconds before expiry a stored MCP access token is refreshed, so a request never starts
    /// with one that dies mid-flight.
    pub oauth_refresh_skew_secs: u64,
    /// The MCP config files `frank mcp import` reads, keyed by the tool name `--from` accepts.
    /// `{home}` and `{cwd}` are the only placeholders, and a tool's own file shape decides how its
    /// servers are read.
    pub import: std::collections::BTreeMap<String, Vec<String>>,
    /// The strings this module prints, filled by `load` from the text table.
    #[serde(skip)]
    pub text: Filled<crate::text::McpConfigText>,
}

/// Most seconds a `!command` credential lookup may run. A larger value would overflow the
/// deadline arithmetic, and no secret store is worth an hour.
const MAX_COMMAND_TIMEOUT_SECS: u64 = 3600;

/// The shells this product treats as a command shell: the ones whose `<flag> <line>` output can be
/// read as one environment-variable read. `commandShell` names the shell a `!command` value runs
/// under, and the credential reader reads that shell's line only when it is one of these.
const COMMAND_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash"];

/// Whether `program`, a bare name or a path such as `/bin/bash`, is one of the command shells.
pub fn is_command_shell(program: &str) -> bool {
    let name = program.rsplit('/').next().unwrap_or(program);
    COMMAND_SHELLS.contains(&name)
}

impl McpConfig {
    fn validate(&self, text: &TextTable) -> Result<()> {
        ensure!(
            (1..=MAX_COMMAND_TIMEOUT_SECS).contains(&self.command_timeout_secs),
            "{}",
            crate::text::fill(
                &text.mcp.config.command_timeout_range,
                &[
                    ("max", &MAX_COMMAND_TIMEOUT_SECS.to_string()),
                    ("value", &self.command_timeout_secs.to_string()),
                ],
            )
        );
        ensure!(
            self.command_poll_ms >= 1,
            "{}",
            crate::text::fill(
                &text.mcp.config.command_poll_range,
                &[("value", &self.command_poll_ms.to_string())],
            )
        );
        Ok(())
    }
}

/// The chat's layout values, from `[chat]` and `[chat.footer]`. The look (colours, glyphs, labels,
/// limits and footer colours) comes from the theme file that the `theme` settings key names. See
/// `chat_theme`. The theme name, timestamp zone, footer segments and picker heights are settings
/// keys: `theme`, `chat.timestampZone`, `chat.footer.segments`, `chat.selectMaxVisible` and
/// `chat.pickerMaxVisible`. The keys the chat answers to are in `assets/config/keybindings.toml`,
/// overridden by the agent directory's `keybindings.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ChatConfig {
    /// Rows a page scroll keeps from the previous page.
    pub scroll_page_overlap_rows: usize,
    /// Maximum prompts retained by the chat editor.
    pub input_history_limit: usize,
    /// Columns `frank lane show` wraps at when the terminal's width cannot be read.
    pub transcript_width: u16,

    /// The footer under the input box, from `[chat.footer]`.
    pub footer: FooterConfig,
}

/// The footer's number formats, from `[chat.footer]`. The segments that draw, in drawing order,
/// are the `chat.footer.segments` settings key. The footer's colours, glyphs and segment label
/// templates (`ttftFormat`, `prefillRateFormat`, `decodeRateFormat`, `totalRateFormat`) are in the
/// theme file, and its unit and model templates in the `[tui.footer]` text table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FooterConfig {
    /// Decimal places of the context percentage.
    pub context_percent_decimals: usize,
    /// Token counts below this print whole.
    pub tokens_plain_below: u64,
    /// Token counts below this print in thousands with `tokens_decimal_places` places.
    pub tokens_kilo_decimal_below: u64,
    /// Token counts below this print as whole thousands.
    pub tokens_kilo_whole_below: u64,
    /// Token counts below this print in millions with `tokens_decimal_places` places. Larger
    /// counts print as whole millions.
    pub tokens_mega_decimal_below: u64,
    /// Decimal places of a token count in thousands or millions.
    pub tokens_decimal_places: usize,
    /// A cost below this many cents uses `cost_small_decimals`. Whole cents, not dollars, so the
    /// config keeps `Eq`.
    pub cost_small_below_cents: u64,
    /// Decimal places of a cost below `cost_small_below_cents` cents.
    pub cost_small_decimals: usize,
    /// Decimal places of a cost from `cost_small_below_cents` cents up.
    pub cost_decimals: usize,
    /// Decimal places of a duration in seconds.
    pub seconds_decimals: usize,
    /// Decimal places of a token rate.
    pub rate_decimals: usize,
}

/// Limits for auto-compaction, from `[compaction]`. Pi keeps these as code constants; here they
/// are data, and each doc names the pi source it came from.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompactionLimits {
    /// Chars per token in the estimate of a message's size (pi compaction.ts:298-349).
    pub chars_per_token: u64,
    /// Chars an image block counts as in that estimate (pi compaction.ts:276).
    pub image_chars: u64,
    /// Longest tool result kept in the summary transcript, in chars (pi utils.ts:94).
    pub tool_result_max_chars: usize,
    /// Longest file content a `write` or `edit` call keeps in a summary request, in chars.
    pub tool_args_max_chars: usize,
    /// The extractive summary's size, in thousandths of `compaction.reserveTokens`: 800 is pi's
    /// 0.8 (compaction.ts:696-766). It sizes the extractive summary only; the LLM summary's cap is
    /// `compaction.summaryTokens`.
    pub summary_budget_permille: u64,
    /// The extractive size of a split turn's prefix, in thousandths of `compaction.reserveTokens`:
    /// 500 is pi's 0.5 (compaction.ts:1079-1119). It sizes the extractive summary only; the LLM
    /// summary's cap is `compaction.summaryTokens`.
    pub turn_prefix_budget_permille: u64,
    /// Tokens kept free in the context window for the summary call's own reply.
    pub context_reserve_tokens: u64,
    /// Bytes of prompt per token in the estimate of the room the summary call's cap is clamped to.
    pub prompt_bytes_per_token: u64,
}

impl CompactionLimits {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.chars_per_token >= 1,
            "[compaction] charsPerToken must be at least 1"
        );
        ensure!(
            self.prompt_bytes_per_token >= 1,
            "[compaction] promptBytesPerToken must be at least 1"
        );
        Ok(())
    }
}

/// Skill discovery and limits, from `[skills]`. `dirName` is the skills directory under the agent
/// directory and under the trusted project's config directory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillsConfig {
    pub dir_name: String,
    /// Longest skill name, in chars. A longer name is warned about and the skill still loads.
    pub max_name_length: usize,
    /// Longest skill description, in chars. A longer one is warned about; the skill still loads.
    pub max_description_length: usize,
    /// Largest skill file read whole, in bytes. A larger file is warned about and not loaded.
    pub max_file_bytes: u64,
}

/// Context-file import limits, from `[context]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextConfig {
    /// Total bytes of imported text inlined into context files in one load. Past it, expansion stops
    /// with one diagnostic and the remaining `@path` lines stay as written.
    pub max_expanded_bytes: u64,
}

/// Prompt template discovery and limits, from `[promptTemplates]`. `dirName` is the templates
/// directory under the agent directory and under the trusted project's config directory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptTemplatesConfig {
    pub dir_name: String,
    /// Chars of a template's first description line kept before it is cut.
    pub description_max_chars: usize,
}

/// Parses a section another module owns into that module's type: `[bash]` by
/// `host::bash_config::from_doc`, `[children]` by `supervisor::children_from_doc`. `AppDoc` keeps
/// each one as the table it read, so this loader names no owner module and the owner's `Deserialize`
/// still refuses a key it does not know.
pub fn parse_section<T: serde::de::DeserializeOwned>(table: &toml::Table, name: &str) -> Result<T> {
    T::deserialize(toml::Value::Table(table.clone()))
        .with_context(|| format!("parsing [{name}] in the app config"))
}

/// Reads the app config. `FRANK_APP_CONFIG`, when set, names the file to read; otherwise the
/// embedded `app.toml` is used. `reject_moved_theme_keys` is the check for a look key left under
/// `[chat]`: the theme owner's check, passed in because this crate cannot name the theme crate.
pub fn load(reject_moved_theme_keys: impl FnOnce(&toml::Table) -> Result<()>) -> Result<AppDoc> {
    let app = match env::var_os(APP_CONFIG_ENV) {
        None => return load_embedded(reject_moved_theme_keys),
        Some(path) => {
            let path = PathBuf::from(path);
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {APP_CONFIG_ENV} file {}", path.display()))?;
            parse_app(&text, reject_moved_theme_keys)
                .with_context(|| format!("parsing {APP_CONFIG_ENV} file {}", path.display()))?
        }
    };
    finish(app)
}

/// Reads the embedded `assets/config/app.toml` and ignores `FRANK_APP_CONFIG`: the shipped values
/// as `load` reads them when that variable is unset.
pub fn load_embedded(reject_moved_theme_keys: impl FnOnce(&toml::Table) -> Result<()>) -> Result<AppDoc> {
    let app = parse_app(APP_TOML, reject_moved_theme_keys).context("parsing assets/config/app.toml")?;
    finish(app)
}

/// The checks and derived values `load` and `load_embedded` both run.
fn finish(mut app: AppDoc) -> Result<AppDoc> {
    // `[ai]` is frank-ai's section; no frank-ai text table exists in this tree yet, so it is parsed and
    // not installed.
    let table = crate::text::load::<toml::Table>(&app.text, |_| {})?;
    app.mcp.text = Filled(Some(table.mcp.config.clone()));
    app.text_table = Filled(Some(table));
    app.mcp.validate(&app.text_table)?;
    app.compaction.validate()?;
    app.assets.validate()?;
    Ok(app)
}

/// Parses app.toml text. A moved `[chat]` key is rejected before the strict parse, so the error
/// names where it moved, not serde's unknown-field message.
fn parse_app(
    text: &str,
    reject_moved_theme_keys: impl FnOnce(&toml::Table) -> Result<()>,
) -> Result<AppDoc> {
    let mut table: toml::Table = toml::from_str(text)?;
    let local_dir = take_local_dir(&mut table)?;
    check_moved_chat_keys(&table)?;
    reject_moved_theme_keys(&table)?;
    let mut app: AppDoc = toml::Value::Table(table).try_into()?;
    app.local_dir = local_dir;
    Ok(app)
}

/// Takes `[tools] localDir` out of the table, so the strict `ToolLimits` parse never sees it.
/// Missing means an empty path.
fn take_local_dir(app: &mut toml::Table) -> Result<PathBuf> {
    let Some(tools) = app.get_mut("tools").and_then(toml::Value::as_table_mut) else {
        return Ok(PathBuf::new());
    };
    match tools.remove("localDir") {
        None => Ok(PathBuf::new()),
        Some(toml::Value::String(path)) => Ok(PathBuf::from(path)),
        Some(other) => bail!(
            "[tools] localDir must be a string, not {}",
            other.type_str()
        ),
    }
}

/// Where each `[chat]` and `[chat.footer]` key that moved out of app.toml now lives. A key left in
/// app.toml fails the load, so an edit to it cannot silently do nothing.
const MOVED_CHAT_SETTINGS: &[(&str, &str)] = &[
    ("theme", "theme"),
    ("timestampZone", "chat.timestampZone"),
    ("selectMaxVisible", "chat.selectMaxVisible"),
    ("pickerMaxVisible", "chat.pickerMaxVisible"),
];
const MOVED_FOOTER_SETTINGS: &[(&str, &str)] = &[("segments", "chat.footer.segments")];
const MOVED_CHAT_KEYS: &[(&str, &str)] = &[
    ("sendKey", "app.chat.send"),
    ("newlineKey", "app.chat.newline"),
    ("followUpKey", "app.message.followUp"),
    ("dequeueKey", "app.message.dequeue"),
    ("interruptKey", "app.interrupt"),
    ("expandKey", "app.tools.expand"),
    ("quitKey", "app.exit"),
    ("scrollPageUpKey", "app.chat.scrollPageUp"),
    ("scrollPageDownKey", "app.chat.scrollPageDown"),
    ("scrollTopKey", "app.chat.scrollTop"),
    ("scrollBottomKey", "app.chat.scrollBottom"),
];

/// Rejects a moved `[chat]` or `[chat.footer]` key, naming its new home.
fn check_moved_chat_keys(app: &toml::Table) -> Result<()> {
    let Some(chat) = app.get("chat").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (key, id) in MOVED_CHAT_SETTINGS {
        if chat.contains_key(*key) {
            bail!(
                "[chat] {key} moved to the settings key `{id}`; set it in settings.toml, not app.toml"
            );
        }
    }
    for (key, id) in MOVED_CHAT_KEYS {
        if chat.contains_key(*key) {
            bail!(
                "[chat] {key} moved to the keybindings file; bind `{id}` in <agent_dir>/keybindings.toml"
            );
        }
    }
    if let Some(footer) = chat.get("footer").and_then(toml::Value::as_table) {
        for (key, id) in MOVED_FOOTER_SETTINGS {
            if footer.contains_key(*key) {
                bail!(
                    "[chat.footer] {key} moved to the settings key `{id}`; set it in settings.toml, not app.toml"
                );
            }
        }
    }
    Ok(())
}

/// A path from an environment override. Unset is `None`. Set but empty is an error naming the
/// variable: a fallback would read and write the user's real directory.
pub fn env_path_override<'a>(name: &str, value: Option<&'a str>) -> Result<Option<&'a str>> {
    match value {
        Some("") => bail!("{name} is set but empty; unset it to use the default"),
        value => Ok(value),
    }
}

/// Agent directory: the env override when it is set, else `<home>/<agent_dir_name>`. A set but
/// empty override is an error naming the variable. It holds the trust store, so it never falls
/// back to a path under the cwd: with neither an override nor a home directory it is an error.
pub fn agent_dir(config: &AppDoc, home: Option<&Path>, env: Option<&str>) -> Result<PathBuf> {
    agent_dir_from(&config.agent_dir_name, &config.agent_dir_env, home, env)
}

/// `agent_dir` over the two keys it reads.
fn agent_dir_from(
    dir_name: &str,
    env_name: &str,
    home: Option<&Path>,
    env: Option<&str>,
) -> Result<PathBuf> {
    if let Some(dir) = env_path_override(env_name, env)? {
        return Ok(PathBuf::from(dir));
    }
    match home {
        Some(home) => Ok(home.join(dir_name)),
        None => bail!("no agent directory: {env_name} is not set and the home directory is unknown"),
    }
}

/// The folder a daemon's `--agent-dir` named. Only the daemon process sets it, and no child inherits it.
static DAEMON_AGENT_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Makes `dir` the agent directory `process_agent_dir` resolves in this process, whatever the
/// environment names. The daemon calls it once, before its first settings or path read; a second
/// call is an error.
pub fn set_daemon_agent_dir(dir: PathBuf) -> Result<()> {
    DAEMON_AGENT_DIR
        .set(dir)
        .map_err(|_| anyhow!("the daemon's agent directory is already set in this process"))
}

/// The agent directory this process runs against: the daemon's own `--agent-dir` when it is set, else
/// `agent_dir` over the process environment.
pub fn process_agent_dir(config: &AppDoc) -> Result<PathBuf> {
    process_agent_dir_from(&config.agent_dir_name, &config.agent_dir_env)
}

/// The daemon's lane scope mark: `LANE_SCOPE_MARKER` in frank-proc. frank-config may not depend on
/// frank-proc, so the name is repeated here.
const LANE_SCOPE_ENV: &str = "FRANK_LANE_SCOPE";

/// The daemon socket mark a lane's shell carries: `LANE_DAEMON_SOCKET_ENV` in frank-rpc.
/// frank-config may not depend on frank-rpc, so the name is repeated here.
const LANE_DAEMON_SOCKET_ENV: &str = "FRANK_LANE_DAEMON_SOCKET";

/// The running daemon's socket for local shells and eval kernels, without marking a lane.
pub const DAEMON_SOCKET_ENV: &str = "FRANK_DAEMON_SOCKET";

/// The socket file `DaemonPaths::socket` names under the daemon directory (`SOCKET_FILE` in frank-rpc).
const DAEMON_SOCKET_FILE: &str = "daemon.sock";

/// The agent directory named by the lane socket, then the running daemon's socket.
pub fn agent_dir_from_socket() -> Option<PathBuf> {
    agent_dir_from_socket_env(LANE_DAEMON_SOCKET_ENV)
        .or_else(|| agent_dir_from_socket_env(DAEMON_SOCKET_ENV))
}

/// The agent directory is the grandparent of `<agent dir>/<daemon dir>/daemon.sock`.
fn agent_dir_from_socket_env(env_name: &str) -> Option<PathBuf> {
    let socket = std::env::var_os(env_name).filter(|value| !value.is_empty())?;
    let socket = PathBuf::from(socket);
    if socket.file_name()? != DAEMON_SOCKET_FILE {
        return None;
    }
    socket.parent()?.parent().map(Path::to_path_buf)
}

/// `process_agent_dir` prefers the daemon's own `--agent-dir`, then `FRANK_CODING_AGENT_DIR`, then the
/// lane socket, then `FRANK_DAEMON_SOCKET`, then `<home>/<dir_name>`. Cargo build binaries use a
/// scratch directory for any socket-derived dir, the passwd home's agent dir or the lane daemon's scope.
fn process_agent_dir_from(dir_name: &str, env_name: &str) -> Result<PathBuf> {
    let (dir, from_socket) = match DAEMON_AGENT_DIR.get() {
        Some(dir) => (dir.clone(), false),
        None => env_agent_dir(dir_name, env_name)?,
    };
    if !in_cargo_build_tree()? {
        return Ok(dir);
    }
    if from_socket {
        return Ok(std::env::temp_dir().join("frank-build-agent"));
    }
    let landed = landing_dir(&dir);
    let live = landing_dir(&user_home()?.join(dir_name));
    let lane_scope = std::env::var_os(LANE_SCOPE_ENV)
        .filter(|scope| !scope.is_empty())
        .map(|scope| landing_dir(Path::new(&scope)));
    if landed != live && lane_scope.as_ref() != Some(&landed) {
        return Ok(dir);
    }
    Ok(std::env::temp_dir().join("frank-build-agent"))
}

/// The agent directory the environment names, and whether it came from a daemon socket.
fn env_agent_dir(dir_name: &str, env_name: &str) -> Result<(PathBuf, bool)> {
    let home = std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let env = env_text_override(env_name, std::env::var_os(env_name))?;
    Ok(match env_path_override(env_name, env.as_deref())? {
        Some(dir) => (PathBuf::from(dir), false),
        None => match agent_dir_from_socket() {
            Some(dir) => (dir, true),
            None => (agent_dir_from(dir_name, env_name, home.as_deref(), None)?, false),
        },
    })
}

/// True when this binary sits under a cargo target dir: an ancestor named `target`, or one holding
/// `CACHEDIR.TAG`, which cargo writes into every target dir, a custom `CARGO_TARGET_DIR` too.
fn in_cargo_build_tree() -> Result<bool> {
    let exe = std::env::current_exe().context("reading the path of this binary")?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Ok(exe
        .ancestors()
        .any(|dir| dir.ends_with("target") || dir.join("CACHEDIR.TAG").is_file()))
}

/// The two top-level app.toml keys that name the agent directory.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentDirKeys {
    agent_dir_name: String,
    agent_dir_env: String,
}

/// `process_agent_dir` for `frank --version`, which must not build the whole document: with no
/// `FRANK_APP_CONFIG` it parses only the embedded `app.toml` above its first table header, so
/// `agentDirName` and `agentDirEnv` must stay above that header. With the variable set it loads
/// as `load` does, so a user's file fails the same way.
pub fn version_agent_dir(
    reject_moved_theme_keys: impl FnOnce(&toml::Table) -> Result<()>,
) -> Result<PathBuf> {
    if env::var_os(APP_CONFIG_ENV).is_some() {
        return process_agent_dir(&load(reject_moved_theme_keys)?);
    }
    let head = APP_TOML.split_once("\n[").map_or(APP_TOML, |(head, _)| head);
    let keys: AgentDirKeys = toml::from_str(head).context("parsing assets/config/app.toml")?;
    process_agent_dir_from(&keys.agent_dir_name, &keys.agent_dir_env)
}

/// The text of an environment override read with `var_os`: unset is `None`; a value that is not
/// Unicode is an error, not a silent fallback to the default directory.
fn env_text_override(name: &str, value: Option<OsString>) -> Result<Option<String>> {
    match value {
        None => Ok(None),
        Some(value) => value
            .into_string()
            .map(Some)
            .map_err(|_| anyhow!("{name} is set but is not valid Unicode")),
    }
}

/// Refuses a settings write from a lane tool process (an earlier issue). A lane's shell carries
/// `FRANK_LANE_DAEMON_SOCKET`; with no scratch agent dir, its write would land in the home-default
/// (live) agent dir. Set the override to a scratch dir and the write passes.
pub fn refuse_lane_live_write(socket_env: &str, config: &AppDoc) -> Result<()> {
    if std::env::var_os(socket_env)
        .is_none_or(|socket| socket.is_empty())
    {
        return Ok(());
    }
    // The live dir comes from the passwd entry, not HOME: the installed launcher sets HOME to the Frank home
    // (~/.frank/home), so a HOME-derived live dir missed ~/.frank/agent and let a lane's write through.
    let home = user_home()?;
    let live = agent_dir(config, Some(&home), None)?;
    let target = process_agent_dir(config)?;
    if landing_dir(&target) != landing_dir(&live) {
        return Ok(());
    }
    bail!(
        "refused: this process runs inside lane tools ({socket_env} is set) and would write the live agent dir {}; set {} to a scratch agent dir and run the command again",
        target.display(),
        config.agent_dir_env
    )
}

/// The home directory from the passwd entry of the user this process runs as; HOME is not read.
#[cfg(unix)]
fn user_home() -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: a zeroed passwd is a valid out-parameter; getpwuid_r fills it and `buf` for the call.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut entry: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `pwd`, `buf` and `entry` are live for the call and `buf.len()` is its real size.
    let status = unsafe { libc::getpwuid_r(libc::getuid(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut entry) };
    ensure!(
        status == 0 && !entry.is_null(),
        "refused: no passwd entry for this user, so the live agent dir is unknown"
    );
    // SAFETY: `entry` is non-null, so `pwd.pw_dir` is a NUL-terminated string inside `buf`.
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

#[cfg(not(unix))]
fn user_home() -> Result<PathBuf> {
    env::home_dir().ok_or_else(|| anyhow!("refused: the home directory is unknown, so the live agent dir is unknown"))
}

/// Where a write to `path` lands: the longest existing prefix canonicalized, so symlinks and `..` resolve
/// as the kernel resolves them, then the rest of the path joined in order, a `..` in the rest cancelling
/// the dir before it, as the kernel resolves it once it exists. The rest does not exist yet and a write
/// creates it first, so a `..` after a missing dir cancels that dir, as it does once it exists.
pub fn landing_dir(path: &Path) -> PathBuf {
    let parts: Vec<Component<'_>> = path.components().collect();
    for end in (1..=parts.len()).rev() {
        let prefix: PathBuf = parts[..end].iter().collect();
        if let Ok(mut landed) = std::fs::canonicalize(&prefix) {
            for part in &parts[end..] {
                match part {
                    Component::ParentDir => {
                        landed.pop();
                    }
                    Component::CurDir => {}
                    other => landed.push(other),
                }
            }
            return landed;
        }
    }
    path.to_path_buf()
}
