//! The opencode rows the Extensions tab lists: one per server plugin under an opencode config root that declares a
//! tool or one of the five hook names Frank maps. Plugins come from `plugin/`, `plugins/` and the `plugin` entries of
//! `opencode.json` and `opencode.jsonc`, each real file once. A plugin's id is the `id` its returned hooks object
//! declares, else its file stem.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::SourceRow;
use super::script_text::{
    arrow_object_bodies, jsonc_to_json, object_entries, object_field, return_object_bodies, string_field,
};

/// The rows under `root` (`~/.config/opencode`), sorted by plugin id; plugins sharing an id keep discovery order.
pub(crate) fn rows(root: &Path) -> Vec<SourceRow> {
    let mut plugins: Vec<(String, usize)> = Vec::new();
    for path in plugin_files(root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("opencode");
        let id = plugin_id(&text, stem);
        if id.trim().is_empty() {
            continue;
        }
        let tools = declared_tool_count(&text);
        if tools > 0 || declares_mapped_hook(&text) {
            plugins.push((id, tools));
        }
    }
    plugins.sort_by(|a, b| a.0.cmp(&b.0));
    plugins
        .into_iter()
        .map(|(id, tools)| SourceRow {
            name: format!("opencode-{id}"),
            tools,
        })
        .collect()
}

/// Every plugin file under `root`, once per real path, in discovery order: the `.js` and `.ts` files of `plugin/`,
/// then of `plugins/`, then the config entries.
fn plugin_files(root: &Path) -> Vec<PathBuf> {
    let mut candidates = plugin_files_in_dir(&root.join("plugin"));
    candidates.extend(plugin_files_in_dir(&root.join("plugins")));
    candidates.extend(config_plugin_files(root));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in candidates {
        let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            out.push(path);
        }
    }
    out
}

/// The `.js` and `.ts` files directly inside `dir`. A missing folder yields none.
fn plugin_files_in_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "js" || ext == "ts")
        })
        .collect()
}

/// The plugin files the `plugin` key of `opencode.json` and `opencode.jsonc` names: a string, or a `[path, options]`
/// pair. A relative path resolves against `root`; only existing files are kept.
fn config_plugin_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in ["opencode.json", "opencode.jsonc"] {
        let Ok(text) = fs::read_to_string(root.join(name)) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&jsonc_to_json(&text)) else {
            continue;
        };
        let Some(plugin) = value.get("plugin") else {
            continue;
        };
        let entries: Vec<&Value> = match plugin {
            Value::Array(items) => items.iter().collect(),
            Value::String(_) => vec![plugin],
            _ => continue,
        };
        for entry in entries {
            let candidate = match entry {
                Value::String(path) => Some(path.as_str()),
                Value::Array(pair) => pair.first().and_then(Value::as_str),
                _ => None,
            };
            let Some(raw) = candidate.map(str::trim).filter(|raw| !raw.is_empty()) else {
                continue;
            };
            let resolved = if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                root.join(raw)
            };
            if resolved.is_file() {
                out.push(resolved);
            }
        }
    }
    out
}

/// The hooks objects a plugin module yields, from `return {...}` and from the parenthesized arrow form `=> ({...})`.
fn hooks_objects(text: &str) -> Vec<&str> {
    return_object_bodies(text)
        .into_iter()
        .chain(arrow_object_bodies(text))
        .collect()
}

/// The plugin's declared `id` in a returned hooks object, when it is non-empty after trimming; else the file stem.
fn plugin_id(text: &str, stem: &str) -> String {
    for body in hooks_objects(text) {
        if let Some(id) = string_field(body, "id") {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    stem.to_owned()
}

/// How many distinct tool names the returned hooks objects declare in their `tool` maps, trimmed, with empty names
/// skipped.
fn declared_tool_count(text: &str) -> usize {
    let mut names: HashSet<String> = HashSet::new();
    for body in hooks_objects(text) {
        let Some(tool_map) = object_field(body, "tool") else {
            continue;
        };
        for (name, _) in object_entries(tool_map) {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                names.insert(trimmed.to_owned());
            }
        }
    }
    names.len()
}

/// Whether a returned hooks object has one of the five keys Frank maps to a hook.
fn declares_mapped_hook(text: &str) -> bool {
    hooks_objects(text)
        .into_iter()
        .any(|body| object_entries(body).iter().any(|(key, _)| is_mapped_hook(key)))
}

/// The five OpenCode hook names Frank maps to a hook-bus event.
fn is_mapped_hook(name: &str) -> bool {
    matches!(
        name,
        "tool.execute.before" | "tool.execute.after" | "chat.message" | "event" | "dispose"
    )
}
