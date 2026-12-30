//! Register, list and remove extensions: `frank ext add`, `frank ext list` and `frank ext remove`.
//!
//! An extension is either an MCP row carrying a `frank` object, or a Claude plugin folder named in
//! the `extensions.claudePlugins` setting. `add` takes an executable path, an HTTP endpoint or a
//! plugin folder. An HTTP endpoint is written as an ordinary MCP server row (`url`, no `frank`
//! object), so it is not a frank extension. `list` reads both configs without starting anything;
//! `remove` takes a row out of the global MCP config or a folder out of the setting.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use frank_mcp::mcp::config::{McpTransport, resolve_env};
use frank_mcp_commands::mcp_list::shown_transport;
use frank_runtime::runtime::setup::Setup;
use frank_settings::eval::ExtensionsSettings;
use frank_settings::mcp::McpSettings;
use frank_settings::secrets::SecretsSettings;
use frank_fs::path_utils::expand_tilde;
use frank_loader::plugins as claude;
use serde_json::{Value, json};

/// Register `source`: a Claude plugin folder, an executable extension, or an HTTP MCP endpoint.
pub fn add(trust: Option<bool>, source: &str) -> Result<()> {
    let setup = Setup::load(trust)?;
    let path = Path::new(source);
    if path.is_dir() {
        return add_plugin(&setup, path);
    }
    let url = source.starts_with("https://") || source.starts_with("http://");
    let (name, row) = if url {
        let authority = source
            .split_once("://")
            .unwrap()
            .1
            .split('/')
            .next()
            .unwrap_or("");
        let host = authority.split(':').next().unwrap_or("");
        if host.is_empty() || authority.contains('@') || host.contains('?') || host.contains('#') {
            bail!("extension URL must have a host and no credentials");
        }
        let name: String = host
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                    char::from(b)
                } else {
                    '-'
                }
            })
            .collect();
        (name, json!({"url": source}))
    } else {
        let path =
            std::fs::canonicalize(source).with_context(|| format!("opening extension {source}"))?;
        if !path.is_file() {
            bail!(
                "extension must be a file or a plugin directory: {}",
                path.display()
            );
        }
        let name = Path::new(source)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .context("extension path has no UTF-8 name")?;
        let command = path.to_str().context("extension path is not UTF-8")?;
        (name.to_owned(), json!({"command": command, "frank": {}}))
    };
    let path = setup.agent_dir.join(&setup.app.mcp.config_file);
    let mut document: Value = match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let object = document
        .as_object_mut()
        .context("mcp.json must contain an object")?;
    let servers = object.entry("mcpServers").or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .context("mcpServers must be an object")?;
    if servers.contains_key(&name) {
        bail!("MCP server {name:?} already exists in {}", path.display());
    }
    servers.insert(name.clone(), row);
    let mut bytes = serde_json::to_vec_pretty(&document)?;
    bytes.push(b'\n');
    frank_fs::durable_write::durable_write(&path, &bytes)?;
    if url {
        println!("Added MCP server {name} to {}", path.display());
    } else {
        println!("Added extension {name} to {}", path.display());
        println!(
            "  name its tools in `frank.tools` there to offer them to agents; an empty map offers none"
        );
        println!("  set `frank.cli` there to run it as `frank <name> ...`");
    }
    Ok(())
}

/// Appends a plugin folder to `extensions.claudePlugins` in the global settings file.
fn add_plugin(setup: &Setup, source: &Path) -> Result<()> {
    let dir = std::fs::canonicalize(source)
        .with_context(|| format!("opening plugin folder {}", source.display()))?;
    let (plugins, _) = claude::discover(std::slice::from_ref(&dir));
    if plugins.is_empty() && !claude::is_plugin(&dir) {
        bail!(
            "{} is neither a Claude plugin nor a folder of them: no {} in it or its children",
            dir.display(),
            claude::MANIFEST_FILE
        );
    }
    let mut list = setup
        .global_only
        .settings
        .get::<ExtensionsSettings>()
        .claude_plugins
        .clone();
    let entry = dir.to_str().context("plugin path is not UTF-8")?.to_owned();
    if list.iter().any(|kept| Path::new(kept) == dir) {
        bail!("plugin folder {} is already registered", dir.display());
    }
    list.push(entry);
    let mut edit = frank_settings::Edit::new();
    edit.set(
        "extensions.claudePlugins",
        toml::Value::Array(list.into_iter().map(toml::Value::String).collect()),
    );
    frank_settings::save_scope(&setup.global_file, &edit)?;
    println!(
        "Added plugin folder {} to extensions.claudePlugins in {}",
        dir.display(),
        setup.global_file.display()
    );
    Ok(())
}

/// Every registered extension: the MCP rows that carry a `frank` object, then the plugin folders
/// (`plugin::listing`). Nothing is started, so this reads the configs alone.
pub fn list(trust: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust)?;
    // `plugin::listing` below prints the discovery diagnostics of these same plugin roots.
    let loaded = frank_mcp::mcp::config::load(
        &setup.agent_dir,
        setup.project_config().as_deref(),
        &setup.plugin_mcp(&mut Vec::new())?,
        &setup.app.mcp,
    );
    let mut printed = false;
    for error in &loaded.errors {
        eprintln!("frank: warning: {error}");
    }
    for entry in &loaded.servers {
        let Some(frank) = &entry.config.frank else {
            continue;
        };
        let tools: Vec<&str> = frank.tools.values().map(String::as_str).collect();
        printed = true;
        println!(
            "{}: frank extension ({}), {}",
            entry.name,
            entry.scope.as_str(),
            entry.source.display()
        );
        println!(
            "  {}",
            transport(&entry.config.transport, setup.loaded.settings.get::<SecretsSettings>())
        );
        if tools.is_empty() {
            println!("  tools: none");
        } else {
            println!("  tools: {}", tools.join(", "));
        }
        if let Some(cli) = &frank.cli {
            println!("  subcommand: frank {cli}");
        }
    }
    let (lines, diagnostics) = crate::plugin::listing(&setup.agent_dir, &setup.plugin_roots()?)?;
    for line in diagnostics {
        eprintln!("frank: warning: {line}");
    }
    for line in &lines {
        printed = true;
        println!("{line}");
    }
    if !printed {
        println!("no extensions registered");
    }
    Ok(())
}

/// Runs the extension whose `frank.cli` is `name`, for `frank <name> ...`. Its executable runs
/// with the row's `args` followed by `args`, with stdin, stdout and stderr inherited, and its exit
/// status is the command's. `None` when no enabled row claims `name`, so the caller falls
/// through to the normal command line. Two rows claiming one name fail, and so does an HTTP row.
pub async fn run_cli(
    trust: Option<bool>,
    name: &str,
    args: &[OsString],
) -> Result<Option<ExitCode>> {
    let setup = Setup::load(trust)?;
    // Unprinted, as the load errors are: this runs before every line that starts with a word.
    let loaded = frank_mcp::mcp::config::load(
        &setup.agent_dir,
        setup.project_config().as_deref(),
        &setup.plugin_mcp(&mut Vec::new())?,
        &setup.app.mcp,
    );
    let claims: Vec<_> = loaded
        .servers
        .iter()
        .filter(|entry| {
            entry.config.enabled
                && entry
                    .config
                    .frank
                    .as_ref()
                    .and_then(|frank| frank.cli.as_deref())
                    == Some(name)
        })
        .collect();
    let entry = match claims.as_slice() {
        [] => return Ok(None),
        [entry] => *entry,
        many => {
            let names: Vec<&str> = many.iter().map(|entry| entry.name.as_str()).collect();
            bail!(
                "`frank {name}` is claimed by more than one extension: {}",
                names.join(", ")
            )
        }
    };
    let McpTransport::Stdio {
        command,
        args: row_args,
        env,
        cwd,
    } = &entry.config.transport
    else {
        bail!(
            "extension {} is an HTTP endpoint; only a stdio extension can run `frank {name}`",
            entry.name
        );
    };
    let expanded = |value: &str| {
        expand_tilde(value).with_context(|| format!("extension {} for `frank {name}`", entry.name))
    };
    let env = resolve_env(
        &entry.name,
        env,
        &setup.app.mcp,
        setup.loaded.settings.get::<McpSettings>(),
    )
    .await
    .map_err(|error| anyhow::anyhow!("extension {}: {error}", entry.name))?;
    let mut child = std::process::Command::new(expanded(command)?);
    let row_args = row_args
        .iter()
        .map(|arg| expanded(arg))
        .collect::<Result<Vec<_>>>()?;
    child.args(row_args).args(args).envs(&env);
    if let Some(dir) = cwd {
        child.current_dir(expanded(dir)?);
    }
    let status = child
        .status()
        .with_context(|| format!("running extension {} for `frank {name}`", entry.name))?;
    let code = status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1);
    Ok(Some(ExitCode::from(code)))
}

/// Remove the extension `name`: an MCP row from the global MCP config, else a Claude plugin folder
/// from `extensions.claudePlugins` whose plugin name is `name`.
pub fn remove(trust: Option<bool>, name: &str) -> Result<()> {
    let setup = Setup::load(trust)?;
    let (plugins, _) = claude::discover(&setup.plugin_roots()?);
    if let Some(plugin) = plugins.iter().find(|plugin| plugin.name == name) {
        return remove_plugin(&setup, plugin);
    }
    let path = setup.agent_dir.join(&setup.app.mcp.config_file);
    let mut document: Value = match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("no extension {name:?} is registered")
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let removed = document
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.remove(name));
    match removed {
        Some(row) if row.get("frank").is_some() => {}
        Some(_) => bail!("{name:?} is an MCP server, not an extension; use `frank mcp remove`"),
        None => bail!("no extension {name:?} in {}", path.display()),
    }
    let mut bytes = serde_json::to_vec_pretty(&document)?;
    bytes.push(b'\n');
    frank_fs::durable_write::durable_write(&path, &bytes)?;
    println!("Removed extension {name} from {}", path.display());
    Ok(())
}

/// Drops one plugin folder from `extensions.claudePlugins`. Only an entry that is the plugin's own
/// directory can go: an entry that is a directory of plugins holds more than one, and dropping it
/// would remove its neighbours too.
fn remove_plugin(setup: &Setup, plugin: &claude::Plugin) -> Result<()> {
    let entries = &setup
        .global_only
        .settings
        .get::<ExtensionsSettings>()
        .claude_plugins;
    let Some(entry) = entries.iter().find(|entry| Path::new(entry) == plugin.root) else {
        bail!(
            "plugin {} was read from a directory of plugins, so it is not an entry of its own; remove the directory that holds {} from extensions.claudePlugins, or delete it",
            plugin.name,
            plugin.root.display()
        );
    };
    let kept: Vec<String> = entries
        .iter()
        .filter(|other| *other != entry)
        .cloned()
        .collect();
    let mut edit = frank_settings::Edit::new();
    edit.set(
        "extensions.claudePlugins",
        toml::Value::Array(kept.into_iter().map(toml::Value::String).collect()),
    );
    frank_settings::save_scope(&setup.global_file, &edit)?;
    println!(
        "Removed plugin folder {} from extensions.claudePlugins in {}",
        plugin.root.display(),
        setup.global_file.display()
    );
    Ok(())
}

/// The one-line transport of a row.
fn transport(transport: &McpTransport, secrets: &SecretsSettings) -> String {
    let kind = match transport {
        McpTransport::Stdio { .. } => "command",
        McpTransport::Http { .. } => "url",
    };
    format!("{kind} {}", shown_transport(transport, secrets))
}
