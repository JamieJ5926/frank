//! The one-time import of the lessons earlier versions kept in a `learned.md` per directory under
//! `memories/`. The `memory` tool runs it before each call, so the lessons reach the store once.

use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context, Result};

use crate::memory::{Kind, MemoryStore, Op, Scope, lock_in};

/// The file an earlier version kept per directory before lessons went into the memory store.
const OLD_FILE: &str = "learned.md";
/// The name an old file takes once its lessons are in the store, so no later run reads it again.
const TAKEN_IN: &str = "learned.imported.md";

/// Appends the lessons of every old per-directory file under `agent_dir/memories` to `store`, then
/// renames the file to [`TAKEN_IN`].
///
/// Safety assumption: the append runs with an overlap of 0 (exact repeats only), so an old lesson
/// never overwrites a stored note or another old lesson, and a crash between the append and the
/// rename adds no repeats on the next run.
pub(crate) fn take_in_old_lessons(agent_dir: &Path, store: &MemoryStore) -> Result<()> {
    let memories = agent_dir.join("memories");
    let listing = || format!("listing {}", memories.display());
    let folders = match fs::read_dir(&memories) {
        Ok(folders) => folders,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(listing),
    };
    for folder in folders {
        let folder = folder.with_context(listing)?.path();
        if !folder.is_dir() {
            continue;
        }
        let old = folder.join(OLD_FILE);
        if !old
            .try_exists()
            .with_context(|| format!("checking {}", old.display()))?
        {
            continue;
        }
        // Older frank processes rewrite the file under this lock.
        let _lock = lock_in(&folder, "learned.lock")?;
        let bytes = match fs::read(&old) {
            Ok(bytes) => bytes,
            // Another process took it in while this one waited for the lock.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", old.display()));
            }
        };
        // The file is newest first and the store is oldest first.
        let ops = old_lessons(&String::from_utf8_lossy(&bytes))
            .into_iter()
            .rev()
            .map(|text| Op::Add {
                text,
                kind: Kind::Fact,
                scope: Scope::Project,
                importance: None,
            })
            .collect();
        store.apply(ops, None, 0.0)?;
        let taken_in = folder.join(TAKEN_IN);
        fs::rename(&old, &taken_in)
            .with_context(|| format!("renaming {} to {}", old.display(), taken_in.display()))?;
    }
    Ok(())
}

/// The lessons of an old file, in file order: each starts at a `- ` line and runs to the next one.
fn old_lessons(text: &str) -> Vec<String> {
    let mut lessons: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(first) = line.strip_prefix("- ") {
            lessons.push(first.to_owned());
        } else if let Some(lesson) = lessons.last_mut() {
            lesson.push('\n');
            lesson.push_str(line);
        }
    }
    lessons
}
