//! `/memory`: the store in the chat, without leaving the session.

use std::path::Path;

use anyhow::{Result, bail};

use super::store::MemoryStore;
use super::{MemoryEntry, MemoryTexts, Ranking, dir, guidance, project_name, relevant};
use frank_settings::memory::MemorySettings;

/// The subcommands `/memory` answers to, for the completion popup and `/help`.
pub const SUBCOMMANDS: &[&str] = &["list", "search", "edit", "delete", "inject", "consolidate"];

/// Runs one `/memory` command. `args` is the text after the command name: a subcommand and its
/// arguments, or nothing for the summary.
pub fn run(
    agent_dir: &Path,
    load_texts: &dyn Fn() -> anyhow::Result<MemoryTexts>,
    settings: &MemorySettings,
    cwd: &Path,
    args: &str,
) -> Result<String> {
    let store = MemoryStore::new(&dir(agent_dir, settings)?);
    let entries = store.entries()?;
    let mut words = args.split_whitespace();
    match words.next() {
        None | Some("stats") => Ok(summary(&store, &entries)),
        Some("list") => {
            let limit = number(words.next())?.unwrap_or(entries.len());
            Ok(list(&entries, limit))
        }
        Some("search") => {
            let keyword = words.collect::<Vec<_>>().join(" ");
            if keyword.is_empty() {
                bail!("usage: /memory search <keyword>");
            }
            let found = store.recall(&keyword, settings.recall_limit)?;
            if found.is_empty() {
                return Ok(format!("No memory matches {keyword}."));
            }
            Ok(list(&found, 0))
        }
        Some("edit") => {
            let prefix = words.next().ok_or_else(|| usage("edit <id> <text>"))?;
            let text = words.collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                bail!("usage: /memory edit <id> <text>");
            }
            let id = resolve(&entries, prefix)?;
            store.edit(&id, Some(&text), false)?;
            Ok(format!("Memory {prefix} updated."))
        }
        Some("delete") => {
            let prefix = words.next().ok_or_else(|| usage("delete <id>"))?;
            if words.next().is_some() {
                bail!("usage: /memory delete <id>");
            }
            let id = resolve(&entries, prefix)?;
            store.edit(&id, None, true)?;
            Ok(format!("Memory {prefix} deleted."))
        }
        Some("inject") => {
            let texts = load_texts()?;
            Ok(inject(&store, settings, cwd, &entries, &texts))
        }
        Some("consolidate") => {
            let removed = store.consolidate()?;
            Ok(match removed {
                0 => "Memory consolidation removed nothing: no two entries say the same thing."
                    .to_owned(),
                1 => "Memory consolidation merged 1 duplicate entry.".to_owned(),
                n => format!("Memory consolidation merged {n} duplicate entries."),
            })
        }
        Some(other) => bail!(
            "unknown /memory subcommand {other}. Use one of: {}",
            SUBCOMMANDS.join(", ")
        ),
    }
}

fn usage(rest: &str) -> anyhow::Error {
    anyhow::anyhow!("usage: /memory {rest}")
}

/// A whole number of at most `usize::MAX`, or `None` when the argument is absent.
fn number(word: Option<&str>) -> Result<Option<usize>> {
    match word {
        None => Ok(None),
        Some(word) => {
            Ok(Some(word.parse().map_err(|_| {
                anyhow::anyhow!("expected a whole number, got {word}")
            })?))
        }
    }
}

/// The one entry `prefix` names. An id is a UUID or a hash, so the command takes the shortest
/// prefix that names one entry and refuses a prefix that names none or several.
fn resolve(entries: &[MemoryEntry], prefix: &str) -> Result<String> {
    let matched: Vec<&MemoryEntry> = entries
        .iter()
        .filter(|entry| entry.id.starts_with(prefix))
        .collect();
    match matched.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => bail!("no memory entry starts with {prefix}"),
        several => bail!(
            "{} memory entries start with {prefix}; give a longer prefix",
            several.len()
        ),
    }
}

fn summary(store: &MemoryStore, entries: &[MemoryEntry]) -> String {
    let counts = super::Kind::ALL
        .iter()
        .map(|kind| {
            let n = entries.iter().filter(|entry| entry.kind == *kind).count();
            format!("{n} {}", kind.as_str())
        })
        .collect::<Vec<_>>()
        .join(", ");
    let user = entries
        .iter()
        .filter(|entry| entry.scope == super::Scope::User)
        .count();
    format!(
        "Memory store {}: {} entries ({} user, {} project).\nBy kind: {counts}. /memory list, search <keyword>, edit <id> <text>, delete <id>, inject",
        store.path().display(),
        entries.len(),
        user,
        entries.len() - user,
    )
}

/// One `- id  [kind/importance] text` line per entry, newest first. `limit` of 0 means every entry.
fn list(entries: &[MemoryEntry], limit: usize) -> String {
    if entries.is_empty() {
        return "No memories stored.".to_owned();
    }
    let shown = if limit == 0 {
        entries.len()
    } else {
        limit.min(entries.len())
    };
    let mut lines = Vec::with_capacity(shown);
    for entry in entries.iter().rev().take(shown) {
        lines.push(format!(
            "- {} [{} {}] {}",
            short_id(&entry.id),
            entry.kind.as_str(),
            entry.importance,
            entry.text
        ));
    }
    let hidden = entries.len() - shown;
    if hidden > 0 {
        lines.push(format!("({hidden} more; /memory list 0 shows every entry)"));
    }
    lines.join("\n")
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// The exact block the next prompt carries, so a user can see what the model was told.
fn inject(
    store: &MemoryStore,
    settings: &MemorySettings,
    cwd: &Path,
    entries: &[MemoryEntry],
    texts: &MemoryTexts,
) -> String {
    let project = project_name(cwd);
    let query = project.clone().unwrap_or_default();
    let picked = relevant(
        entries,
        &Ranking {
            query: &query,
            project: project.as_deref(),
            limit: settings.inject_entries,
            bytes: settings.inject_bytes,
        },
    );
    let block = guidance(&picked, store.path(), texts);
    if block.is_empty() {
        return "Nothing is injected: the store holds no entry for this project.".to_owned();
    }
    format!(
        "{} of {} entries injected (memory.injectEntries {}, memory.injectBytes {}):\n\n{block}",
        picked.len(),
        entries.len(),
        settings.inject_entries,
        settings.inject_bytes
    )
}
