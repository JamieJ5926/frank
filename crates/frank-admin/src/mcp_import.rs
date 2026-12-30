//! `frank mcp import [--from <tool>]`: copies server definitions from another tool's MCP config
//! into Frank's user `mcp.json`. The files each tool writes live in `[mcp.import]`, so a moved
//! location is a config change. Which tools are read, and the order they are read in, comes from
//! that same table. Shape from omp `packages/coding-agent/src/discovery/{claude,cursor,vscode}.ts`
//! at oh-my-pi 4a780a40cd, cut to a one-shot copy: nothing is watched, and a name Frank already
//! has is left alone.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use frank_mcp::mcp::config::validate_definition;
use frank_runtime::runtime::setup::Setup;
use serde_json::{Map, Value};

use crate::mcp_manage;

/// One server definition found in another tool's file.
struct Found {
    name: String,
    source: PathBuf,
    definition: Value,
}

/// Reads every configured tool's files, then adds the servers Frank does not have yet.
pub fn run(from: Option<&str>, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let sources = &setup.app.mcp.import;
    let tools: Vec<&String> = match from {
        Some(tool) => {
            let Some((name, _)) = sources.get_key_value(tool) else {
                let known: Vec<&str> = sources.keys().map(String::as_str).collect();
                bail!(
                    "unknown tool {tool:?} for --from; the configured tools are {}",
                    if known.is_empty() {
                        "none".to_owned()
                    } else {
                        known.join(", ")
                    }
                );
            };
            vec![name]
        }
        None => sources.keys().collect(),
    };
    let home = std::env::var("HOME").ok().filter(|home| !home.is_empty());
    let target = setup.agent_dir.join(&setup.app.mcp.config_file);
    let existing = read_names(&target)?;
    let mut warnings = Vec::new();
    let mut found: Vec<Found> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for tool in tools {
        let Some(paths) = sources.get(tool) else {
            continue;
        };
        for template in paths {
            let Some(path) = resolve(template, home.as_deref(), &setup.cwd) else {
                warnings.push(format!(
                    "frank mcp import: {tool}: {template} needs $HOME, which is unset"
                ));
                continue;
            };
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    warnings.push(format!("frank mcp import: {}: {error}", path.display()));
                    continue;
                }
            };
            let document: Value = match serde_json::from_str(&text) {
                Ok(document) => document,
                Err(error) => {
                    warnings.push(format!("frank mcp import: {}: {error}", path.display()));
                    continue;
                }
            };
            let Some(servers) = servers_of(tool, &document) else {
                continue;
            };
            for (name, definition) in servers {
                if seen.contains(name) || existing.contains(name) {
                    continue;
                }
                match checked(&setup, name, definition) {
                    Ok(()) => {
                        seen.push(name.clone());
                        found.push(Found {
                            name: name.clone(),
                            source: path.clone(),
                            definition: definition.clone(),
                        });
                    }
                    Err(reason) => {
                        warnings.push(format!("skipped {name} ({}): {reason}", path.display()));
                    }
                }
            }
        }
    }
    for warning in &warnings {
        eprintln!("{warning}");
    }
    if found.is_empty() {
        println!("frank: no new MCP servers to import");
        return Ok(());
    }
    let definitions: Vec<(String, Value)> = found
        .iter()
        .map(|found| (found.name.clone(), found.definition.clone()))
        .collect();
    mcp_manage::insert(&target, &definitions, &setup.app.mcp)?;
    for found in &found {
        println!("imported {} from {}", found.name, found.source.display());
    }
    println!(
        "frank: imported {} server(s) into {}",
        found.len(),
        target.display()
    );
    Ok(())
}

/// The names already in the user file, so an import never overwrites one.
fn read_names(path: &Path) -> Result<Vec<String>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let document: Value =
        serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))?;
    Ok(document
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| servers.keys().cloned().collect())
        .unwrap_or_default())
}

/// The server map of one tool's document. VS Code nests its map under `servers` (or `mcp.servers`
/// in omp's reading of it); every other configured tool uses `mcpServers`.
fn servers_of<'a>(tool: &str, document: &'a Value) -> Option<&'a Map<String, Value>> {
    if tool == VSCODE {
        return document
            .get("servers")
            .or_else(|| document.get("mcp").and_then(|mcp| mcp.get("servers")))
            .and_then(Value::as_object);
    }
    document.get("mcpServers").and_then(Value::as_object)
}

/// The one tool whose file shape differs from `mcpServers`.
const VSCODE: &str = "vscode";

/// Checks that Frank would load `definition` as it stands. A placeholder another tool resolves
/// itself, such as VS Code's `${input:...}`, has no meaning here, so the row is reported rather
/// than imported broken.
fn checked(setup: &Setup, name: &str, definition: &Value) -> Result<(), String> {
    if !definition.is_object() {
        return Err("not an object".to_owned());
    }
    if let Some(placeholder) = input_placeholder(definition) {
        return Err(format!(
            "uses {placeholder}, which only its own tool can fill in"
        ));
    }
    validate_definition(name, definition.clone(), &setup.app.mcp)
}

/// The first `${input:...}` placeholder anywhere in the definition.
fn input_placeholder(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => text.find("${input:").map(|at| {
            let rest = &text[at..];
            match rest.find('}') {
                Some(end) => rest[..=end].to_owned(),
                None => rest.to_owned(),
            }
        }),
        Value::Array(items) => items.iter().find_map(input_placeholder),
        Value::Object(entries) => entries.values().find_map(input_placeholder),
        _ => None,
    }
}

/// A configured path with `{home}` and `{cwd}` filled in. `None` when the path needs `$HOME` and
/// there is none.
fn resolve(template: &str, home: Option<&str>, cwd: &Path) -> Option<PathBuf> {
    let with_cwd = template.replace("{cwd}", &cwd.display().to_string());
    match home {
        Some(home) => Some(PathBuf::from(with_cwd.replace("{home}", home))),
        None if with_cwd.contains("{home}") => None,
        None => Some(PathBuf::from(with_cwd)),
    }
}
