//! The memory store, the ranking a prompt reads it with, and the `/memory` text.
//!
//! Donor: old Frank b134a953 `crates/frank_memory/src/store.rs` for the JSONL file, and a reference harness
//! `packages/coding-agent/src/memories/` for the scope, the importance and the reconcile pass.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub mod command;
pub mod extract;
pub(crate) mod import;
pub mod store;

pub(crate) use store::lock_in;
pub use store::{MemoryStore, Op, Saved, apply_ops};

/// The prompt texts the memory module reads: the guidance block, and the extraction call's system and
/// user turns. The host reads `memory_guidance.md`, `memory_extract_system.md` and
/// `memory_extract_input.md` from its own prompt loader and passes them in.
pub struct MemoryTexts {
    pub guidance: String,
    pub extract_system: String,
    pub extract_input: String,
}

const FILE_NAME: &str = "memory.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Fact,
    Preference,
    Decision,
    User,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Fact, Kind::Preference, Kind::Decision, Kind::User];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Preference => "preference",
            Self::Decision => "decision",
            Self::User => "user",
        }
    }
}

/// Who an entry is about. A `project` entry belongs to the project it was written in; a `user`
/// entry holds for every project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Project,
    User,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

/// How much an entry is worth keeping, from 1 (a passing detail) to 5 (a decision that governs the
/// work). It decides the order the prompt reads entries in when no keyword matches.
pub const IMPORTANCE_MIN: u8 = 1;
pub const IMPORTANCE_MAX: u8 = 5;
pub const IMPORTANCE_DEFAULT: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    #[serde(default)]
    pub id: String,
    pub kind: Kind,

    pub text: String,

    pub time: u64,
    /// `project` or `user`. An entry written before the field existed reads as `project` with no
    /// project tag, so it applies everywhere.
    #[serde(default)]
    pub scope: Scope,
    /// The project a `project` entry belongs to, from [`project_name`]. `None` applies everywhere.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default = "importance_default")]
    pub importance: u8,
}

fn importance_default() -> u8 {
    IMPORTANCE_DEFAULT
}

impl MemoryEntry {
    /// Whether this entry applies to `project`: a `user` entry always does, a `project` entry does
    /// when it carries no tag or the same one.
    pub fn applies_to(&self, project: Option<&str>) -> bool {
        match self.scope {
            Scope::User => true,
            Scope::Project => match (&self.project, project) {
                (None, _) => true,
                (Some(tag), Some(project)) => tag == project,
                (Some(_), None) => false,
            },
        }
    }
}

/// The name a project's entries are tagged with: the repository `cwd` is in, lowercased, or `cwd`'s
/// own name when there is none. A linked worktree (a lane's `…/wt`) holds a `.git` file pointing at
/// `<repo>/.git/worktrees/<name>`, so it is named after `<repo>`, the same as the primary checkout.
pub fn project_name(cwd: &Path) -> Option<String> {
    use frank_fs::git_worktree::dot_git;

    let found = cwd.ancestors().find(|dir| dot_git(dir).exists());
    let root = found
        .and_then(|dir| std::fs::read_to_string(dot_git(dir)).ok())
        .and_then(|text| {
            let gitdir = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
            gitdir
                .ancestors()
                .find(|dir| dir.file_name().is_some_and(|name| name == ".git"))
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
        .or_else(|| found.map(Path::to_path_buf))
        .unwrap_or_else(|| cwd.to_path_buf());
    root.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .filter(|name| !name.is_empty())
}

/// The directory that holds `memory.jsonl`, from `memory.dir`: `memory/` under the agent directory
/// when it is empty, else the resolved setting.
pub fn dir(
    agent_dir: &Path,
    settings: &frank_settings::memory::MemorySettings,
) -> Result<PathBuf> {
    if settings.dir.is_empty() {
        Ok(agent_dir.join("memory"))
    } else {
        frank_fs::path_utils::resolve_to_cwd(&settings.dir, agent_dir)
    }
}

/// The words a keyword ranking looks for: lowercase runs of letters and digits, at least three
/// characters long, ignoring repeats.
pub fn keywords(text: &str) -> HashSet<String> {
    words(text).map(str::to_lowercase).collect()
}

/// The words `keywords` takes from `text`, as written.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 3)
}

/// How a prompt picks the entries it injects.
#[derive(Debug, Clone, Copy)]
pub struct Ranking<'a> {
    /// Text the entries are scored against: the working directory and, when there is one, the
    /// user's latest message.
    pub query: &'a str,
    /// The project the reader is in, from [`project_name`].
    pub project: Option<&'a str>,
    /// Most entries injected.
    pub limit: usize,
    /// Most bytes of entry text injected.
    pub bytes: usize,
}

/// The entries `ranking` injects, most relevant first. An entry scores one point per query keyword
/// its text holds; ties go to the more important entry, then the newer one. Entries are added while
/// both caps hold, and a cap of 0 means none.
pub fn relevant(entries: &[MemoryEntry], ranking: &Ranking<'_>) -> Vec<MemoryEntry> {
    // Each query word with the number of the last entry that held it, so a repeat scores once. An
    // entry's words are walked in one reused buffer, without building its own word set.
    let mut query: HashMap<String, usize> = keywords(ranking.query)
        .into_iter()
        .map(|word| (word, 0))
        .collect();
    let mut lower = String::new();
    let mut scored: Vec<(usize, &MemoryEntry)> = entries
        .iter()
        .filter(|entry| entry.applies_to(ranking.project))
        .zip(1..)
        .map(|(entry, number)| {
            let mut hits = 0;
            for word in words(&entry.text) {
                lower.clear();
                if word.is_ascii() {
                    lower.push_str(word);
                    lower.make_ascii_lowercase();
                } else {
                    // `str::to_lowercase`, as in `keywords`: a final sigma depends on its place.
                    lower.push_str(&word.to_lowercase());
                }
                if let Some(seen) = query.get_mut(lower.as_str())
                    && *seen != number
                {
                    *seen = number;
                    hits += 1;
                }
            }
            (hits, entry)
        })
        .collect();
    scored.sort_by(|(a_hits, a), (b_hits, b)| {
        (*b_hits, b.importance, b.time, &b.text).cmp(&(*a_hits, a.importance, a.time, &a.text))
    });
    let mut used = 0;
    scored
        .into_iter()
        .take(ranking.limit)
        .map(|(_, entry)| entry)
        .take_while(|entry| {
            used += entry.text.len();
            used <= ranking.bytes
        })
        .cloned()
        .collect()
}

/// The memory section of the system prompt: the guidance, then one `- kind: text` line per entry.
/// An empty list renders nothing, so a session with no memory carries no section. The guidance is
/// `Text::MemoryGuidance`, whose donor is a reference harness's `packages/coding-agent/src/prompts/memories/read-path.md`.
pub fn guidance(entries: &[MemoryEntry], store: &Path, texts: &MemoryTexts) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let lines = entries
        .iter()
        .map(|entry| format!("- [{}] {}", entry.kind.as_str(), entry.text))
        .collect::<Vec<_>>()
        .join("\n");
    texts
        .guidance
        .as_str()
        .replace("{store}", &store.display().to_string())
        .replace("{entries}", &lines)
}

/// The Memory Guidance block a run's system prompt carries, from the store ranked for `cwd`. An
/// empty string when the store holds nothing that applies, or when the caps are 0.
pub fn injected(
    agent_dir: &Path,
    cwd: &Path,
    settings: &frank_settings::memory::MemorySettings,
    texts: &MemoryTexts,
) -> Result<String> {
    if settings.inject_entries == 0 || settings.inject_bytes == 0 {
        return Ok(String::new());
    }
    let store = MemoryStore::new(&dir(agent_dir, settings)?);
    let project = project_name(cwd);
    let query = project.clone().unwrap_or_default();
    let picked = relevant(
        &store.entries()?,
        &Ranking {
            query: &query,
            project: project.as_deref(),
            limit: settings.inject_entries,
            bytes: settings.inject_bytes,
        },
    );
    Ok(guidance(&picked, store.path(), texts))
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
