//! Per-domain settings files under `<agent dir>/settings.d`. They load after built-in defaults
//! and before `settings.toml`, in filename order.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::FILE;

/// The `settings.d` directory beside `global_path`.
pub fn settings_d_dir(global_path: &Path) -> PathBuf {
    global_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("settings.d")
}

/// The `*.toml` files in `settings.d`, sorted by filename. A missing directory is empty.
/// Dotfiles, names holding `.bak` and subdirectories are ignored. A symlink is allowed only
/// when it resolves inside the canonical agent directory; a broken or outside symlink is an error.
pub fn settings_d_files(global_path: &Path) -> Result<Vec<PathBuf>> {
    let dir = settings_d_dir(global_path);
    match fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::canonicalize(&dir).with_context(|| {
                format!("resolving symlink {} (broken or unreadable symlink)", dir.display())
            })?;
            let agent_dir = global_path.parent().unwrap_or(Path::new(""));
            let canonical_agent_dir = fs::canonicalize(agent_dir).with_context(|| {
                format!("canonicalizing agent directory {}", agent_dir.display())
            })?;
            if !target.starts_with(&canonical_agent_dir) {
                bail!(
                    "settings symlink {} resolves outside the agent directory ({})",
                    dir.display(),
                    target.display()
                );
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    }
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let agent_dir = global_path.parent().unwrap_or_else(|| Path::new(""));
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading an entry of {}", dir.display()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || !name.ends_with(".toml") || name.contains(".bak") {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("reading metadata of {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            let target = fs::canonicalize(&path).with_context(|| {
                format!("resolving symlink {} (broken or unreadable symlink)", path.display())
            })?;
            let canonical_agent_dir = fs::canonicalize(agent_dir).with_context(|| {
                format!("canonicalizing agent directory {}", agent_dir.display())
            })?;
            if !target.starts_with(&canonical_agent_dir) {
                bail!(
                    "settings symlink {} resolves outside the agent directory ({})",
                    path.display(),
                    target.display()
                );
            }
        } else if metadata.is_dir() {
            continue;
        }
        files.push(path);
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

/// The file that owns writes to row `row` of table `table` (`id`): `global_path` when
/// `settings.toml` defines `table` or no single `settings.d` file owns it, otherwise the one
/// `settings.d` file that defines `table` (or the row `table.row`).
pub fn row_file(global_path: &Path, table: &str, row: Option<&str>) -> Result<PathBuf, String> {
    let global_file = global_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(FILE);
    if let Ok(text) = fs::read_to_string(&global_file)
        && let Ok(doc) = toml::from_str::<toml::Table>(&text)
        && find_table(&doc, table).is_some()
    {
        return Ok(global_path.to_path_buf());
    }
    let files = settings_d_files(global_path).map_err(|error| format!("{error:#}"))?;
    let mut owner = None;
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let Ok(doc) = toml::from_str::<toml::Table>(&text) else {
            continue;
        };
        let Some(table_value) = find_table(&doc, table) else {
            continue;
        };
        if row.is_none() || row.is_some_and(|row| table_value.get(row).is_some()) {
            if owner.is_some() {
                return Ok(global_path.to_path_buf());
            }
            owner = Some(file);
        }
    }
    Ok(owner.unwrap_or_else(|| global_path.to_path_buf()))
}

fn find_table<'a>(doc: &'a toml::Table, dotted: &str) -> Option<&'a toml::Table> {
    let mut current = doc;
    for part in dotted.split('.') {
        current = current.get(part)?.as_table()?;
    }
    Some(current)
}

/// `path` relative to `agent_dir` with `/` separators when inside it, else its full display text.
pub fn display_path(agent_dir: &Path, path: &Path) -> String {
    match path.strip_prefix(agent_dir) {
        Ok(relative) => relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}
