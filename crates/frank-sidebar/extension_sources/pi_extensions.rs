//! The pi rows the Extensions tab lists: one per entry module under a pi extensions root that declares a tool, or
//! that cannot be read. A module's tools are the static `name` fields of its `registerTool({...})` calls.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::SourceRow;
use super::script_text::{call_object_bodies, string_field};

/// The rows under `root` (`~/.pi/agent/extensions`), in the order the folder lists its entries.
pub(crate) fn rows(root: &Path) -> Vec<SourceRow> {
    let mut rows = Vec::new();
    for (name, entry) in discover(root) {
        match fs::read_to_string(&entry) {
            Ok(text) => {
                let tools = declared_tool_count(&text);
                if tools > 0 {
                    rows.push(SourceRow { name, tools });
                }
            }
            // An entry that cannot be read still lists, with no tools: its read error is the row's content.
            Err(_) => rows.push(SourceRow { name, tools: 0 }),
        }
    }
    rows
}

/// Each entry module as (row name, file to read): the top-level `.ts` and `.js` files, and the entry files of each
/// subfolder that has one. An unreadable root yields none.
fn discover(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|name| name.to_str())
                && is_module_file(name)
            {
                out.push((file_row_name(root, &path, name), path));
            }
            continue;
        }
        if path.is_dir()
            && let Some(files) = entry_files(&path)
        {
            let name = folder_name(&path);
            out.extend(files.into_iter().map(|file| (name.clone(), file)));
        }
    }
    out
}

fn is_module_file(name: &str) -> bool {
    name.ends_with(".ts") || name.ends_with(".js")
}

/// The row name of a top-level module file: an `index` file takes the root folder's name, any other its stem.
fn file_row_name(root: &Path, file: &Path, name: &str) -> String {
    match name {
        "index.ts" | "index.js" => folder_name(root),
        _ => file.file_stem().and_then(|stem| stem.to_str()).unwrap_or(name).to_owned(),
    }
}

/// A folder's name, `pi` when it has none.
fn folder_name(dir: &Path) -> String {
    dir.file_name().and_then(|name| name.to_str()).unwrap_or("pi").to_owned()
}

/// The entry files of a subfolder: the existing `pi.extensions` paths its `package.json` lists, else its
/// `index.ts` or `index.js`. `None` when it has neither.
fn entry_files(dir: &Path) -> Option<Vec<PathBuf>> {
    let manifest = dir.join("package.json");
    if manifest.is_file()
        && let Ok(text) = fs::read_to_string(&manifest)
        && let Ok(package) = serde_json::from_str::<Value>(&text)
        && let Some(list) = package
            .get("pi")
            .and_then(|pi| pi.get("extensions"))
            .and_then(Value::as_array)
    {
        let files: Vec<PathBuf> = list
            .iter()
            .filter_map(Value::as_str)
            .map(|rel| dir.join(rel))
            .filter(|path| path.is_file())
            .collect();
        if !files.is_empty() {
            return Some(files);
        }
    }
    ["index.ts", "index.js"]
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
        .map(|path| vec![path])
}

/// How many distinct tool names a module declares: the static `name` of each `registerTool({...})` body, trimmed,
/// with empty names skipped.
fn declared_tool_count(text: &str) -> usize {
    let mut names = HashSet::new();
    for body in call_object_bodies(text, "registerTool") {
        let Some(name) = string_field(body, "name") else {
            continue;
        };
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            names.insert(trimmed.to_owned());
        }
    }
    names.len()
}
