//! User MCP configuration mutations.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use frank_mcp::mcp::config::{check_name_conflict, validate_definition};
use frank_runtime::runtime::setup::Setup;
use serde_json::{Map, Value};

pub fn add(trust: Option<bool>, name: &str, definition: &str) -> Result<()> {
    let setup = Setup::load(trust)?;
    let value: Value = serde_json::from_str(definition).context("invalid server JSON")?;
    validate_definition(name, value.clone(), &setup.app.mcp).map_err(anyhow::Error::msg)?;
    let path = setup.agent_dir.join(&setup.app.mcp.config_file);
    let mcp = &setup.app.mcp;
    update(&path, |servers| {
        if servers.contains_key(name) {
            bail!("MCP server {name:?} already exists");
        }
        check_name_conflict(name, servers.keys().map(String::as_str), mcp)
            .map_err(anyhow::Error::msg)?;
        servers.insert(name.to_owned(), value);
        Ok(())
    })?;
    println!("Added MCP server {name} to {}", path.display());
    Ok(())
}

/// Adds every definition the file does not already hold, in one locked write, so an interrupted
/// import never leaves half the servers behind.
pub fn insert(
    path: &Path,
    definitions: &[(String, Value)],
    mcp: &frank_config::app::McpConfig,
) -> Result<()> {
    update(path, |servers| {
        for (name, definition) in definitions {
            if servers.contains_key(name) {
                bail!("MCP server {name:?} already exists");
            }
            check_name_conflict(name, servers.keys().map(String::as_str), mcp)
                .map_err(anyhow::Error::msg)?;
            servers.insert(name.clone(), definition.clone());
        }
        Ok(())
    })
}

pub fn remove(trust: Option<bool>, name: &str) -> Result<()> {
    let setup = Setup::load(trust)?;
    let path = setup.agent_dir.join(&setup.app.mcp.config_file);
    update(&path, |servers| {
        if servers.remove(name).is_none() {
            bail!("MCP server {name:?} is not in the user config");
        }
        Ok(())
    })?;
    println!("Removed MCP server {name} from {}", path.display());
    Ok(())
}

pub(crate) fn update(
    path: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<()>,
) -> Result<()> {
    let dir = path
        .parent()
        .context("MCP config has no parent directory")?;
    fs::create_dir_all(dir)?;
    let lock_path = path.with_extension("json.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path)?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut file: Value = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("invalid MCP config JSON")?,
        Err(error) if error.kind() == ErrorKind::NotFound => Value::Object(Map::new()),
        Err(error) => return Err(error.into()),
    };
    let root = file
        .as_object_mut()
        .context("MCP config must be an object")?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    change(
        servers
            .as_object_mut()
            .context("mcpServers must be an object")?,
    )?;
    let bytes = serde_json::to_vec_pretty(&file)?;
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        output.write_all(&bytes)?;
        output.write_all(b"\n")?;
        output.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
