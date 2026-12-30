//! Context files (`AGENTS.md` and kin) from the agent directory and from the working directory and
//! its ancestors. They load without a project trust check.
//! Files whose content is equal after `trim()` are kept once, at the most specific path.
//! The loader takes the candidate names as an argument and never reads config; a role's role.toml context list chooses them for it.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

/// Counts the bytes of imported text inlined across one `discover` call. An import that would pass
/// `max` is not inlined, and `stopped` keeps every later import line as written.
struct Budget {
    max: u64,
    used: u64,
    stopped: bool,
}

/// The agent-directory file first, then one file per directory from the filesystem root down to
/// `cwd`. Each directory contributes its first name in `names` that exists and reads as UTF-8.
pub fn discover(
    cwd: &Path,
    agent_dir: &Path,
    names: &[String],
    max_import_depth: usize,
    max_import_bytes: u64,
    max_expanded_bytes: u64,
    diagnostics: &mut Vec<String>,
) -> Vec<ContextFile> {
    let mut files: Vec<ContextFile> = read_from_dir(agent_dir, names, diagnostics)
        .into_iter()
        .collect();
    let mut ancestors = Vec::new();
    for dir in cwd.ancestors() {
        if let Some(file) = read_from_dir(dir, names, diagnostics)
            && files.iter().all(|seen| seen.path != file.path)
        {
            ancestors.push(file);
        }
    }
    files.extend(ancestors.into_iter().rev());
    let mut budget = Budget {
        max: max_expanded_bytes,
        used: 0,
        stopped: false,
    };
    for file in &mut files {
        let mut visited = HashSet::new();
        if let Ok(path) = fs::canonicalize(&file.path) {
            visited.insert(path);
        }
        file.content = expand_imports(
            &file.content,
            &file.path,
            max_import_depth,
            max_import_depth,
            max_import_bytes,
            &mut visited,
            &mut budget,
            diagnostics,
        );
    }
    dedupe_keep_most_specific(files)
}

#[allow(clippy::too_many_arguments)]
fn expand_imports(
    content: &str,
    source: &Path,
    remaining: usize,
    max_depth: usize,
    max_bytes: u64,
    visited: &mut HashSet<PathBuf>,
    budget: &mut Budget,
    diagnostics: &mut Vec<String>,
) -> String {
    let holding = fs::canonicalize(source.parent().unwrap_or(Path::new("."))).ok();
    let mut expanded = String::new();
    let mut fence: Option<char> = None;
    for line in content.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        let trimmed = text.trim();
        if let Some(marker) = trimmed.chars().next()
            && (trimmed.starts_with("```") || trimmed.starts_with("~~~"))
        {
            if fence == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker);
            }
        } else if fence.is_none()
            && !budget.stopped
            && let Some(target) = trimmed.strip_prefix('@')
            && !target.is_empty()
            && !target.chars().any(char::is_whitespace)
        {
            let path = source.parent().unwrap_or(Path::new("")).join(target);
            if !stays_in_dir(target) {
                diagnostics.push(format!(
                    "warning: import @{target} in {} is not a relative path inside its directory; not inlined",
                    source.display()
                ));
            } else if remaining == 0 {
                diagnostics.push(format!(
                    "warning: import @{target} in {} is past the import depth limit of {max_depth}; not inlined",
                    source.display()
                ));
            } else {
                match fs::canonicalize(&path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        diagnostics.push(format!(
                            "warning: import @{target} in {} is missing",
                            source.display()
                        ));
                    }
                    Err(error) => diagnostics.push(format!(
                        "warning: could not read import @{target} in {}: {error}",
                        source.display()
                    )),
                    Ok(real) if visited.contains(&real) => diagnostics.push(format!(
                        "warning: import @{target} in {} repeats {}, already loaded in an import cycle; not inlined",
                        source.display(),
                        real.display()
                    )),
                    Ok(real) => {
                        if !holding.as_ref().is_some_and(|dir| real.starts_with(dir)) {
                            diagnostics.push(format!(
                                "warning: import @{target} in {} resolves outside its directory through a symlink; not inlined",
                                source.display()
                            ));
                        } else if !fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                            diagnostics.push(format!(
                                "warning: import @{target} in {} is not a regular file; not inlined",
                                source.display()
                            ));
                        } else if fs::metadata(&path).is_ok_and(|meta| meta.len() > max_bytes) {
                            diagnostics.push(format!(
                                "warning: import @{target} in {} is larger than {max_bytes} bytes; not inlined",
                                source.display()
                            ));
                        } else {
                            match fs::read(&path) {
                                Ok(bytes) => {
                                    let text = String::from_utf8_lossy(&bytes);
                                    let size = text.len() as u64;
                                    if budget.used + size > budget.max {
                                        budget.stopped = true;
                                        diagnostics.push(format!(
                                            "warning: import @{target} in {} would pass maxExpandedBytes ({} bytes); expansion stops here and the remaining imports stay as written",
                                            source.display(),
                                            budget.max
                                        ));
                                    } else {
                                        budget.used += size;
                                        visited.insert(real.clone());
                                        let imported = expand_imports(
                                            text.strip_prefix('\u{feff}').unwrap_or(&text),
                                            &path,
                                            remaining - 1,
                                            max_depth,
                                            max_bytes,
                                            visited,
                                            budget,
                                            diagnostics,
                                        );
                                        visited.remove(&real);
                                        expanded.push_str(&imported);
                                        if line.ends_with('\n') && !imported.ends_with('\n') {
                                            expanded.push('\n');
                                        }
                                        continue;
                                    }
                                }
                                Err(error) => diagnostics.push(format!(
                                    "warning: could not read import @{target} in {}: {error}",
                                    source.display()
                                )),
                            }
                        }
                    }
                }
            }
        }
        expanded.push_str(line);
    }
    expanded
}

/// True when `target` is a plain relative path with no `..`, so it cannot leave the directory of the
/// file that imports it.
fn stays_in_dir(target: &str) -> bool {
    Path::new(target)
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

fn dedupe_keep_most_specific(files: Vec<ContextFile>) -> Vec<ContextFile> {
    let mut seen = HashSet::new();
    let mut kept: Vec<ContextFile> = files
        .into_iter()
        .rev()
        .filter(|file| seen.insert(file.content.trim().to_owned()))
        .collect();
    kept.reverse();
    kept
}

/// An unreadable candidate is reported and skipped, so one bad file does not end discovery.
/// Bytes that are not UTF-8 decode to U+FFFD, as in pi.
fn read_from_dir(
    dir: &Path,
    names: &[String],
    diagnostics: &mut Vec<String>,
) -> Option<ContextFile> {
    for name in names {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                diagnostics.push(format!(
                    "warning: could not read {}: {error}",
                    path.display()
                ));
                continue;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let content = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
        return Some(ContextFile { path, content });
    }
    None
}

