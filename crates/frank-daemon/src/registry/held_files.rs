//! The held sessions' files, by the files themselves and by the paths that name them (an earlier issue).
//!
//! A session is filed when its entry is parked, and again when its file can change under its id: a park after
//! an id change, and a turn that ends with a file it now names (`Registry::adopt_identity`). A file that exists
//! is filed by its identity (its device and inode), and by its directory's identity and its name, with its links
//! followed, so a path to that file finds the session whatever link or directory spelling reaches it. Every
//! session is also filed by its path as its descriptor spells it. A file deleted after it was filed is matched, by the
//! forget that runs after its delete, by its directory's identity and name, which outlive the file.
//!
//! Two descriptors can name one file, so every key lists each session filed under it. The index is a cache of the
//! filesystem. `Registry::held_at_file` checks each answer against the file the session writes now, and walks the
//! held sessions when a path to an existing file misses.

use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::Hash;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A file on disk, by its device and inode. Two paths to one file (a link, a directory reached through a link,
/// a directory after it was moved) have the same id.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    /// The file `path` names, following links. `None` when no file is there.
    pub(super) fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

/// A file by its name in its directory, the directory by its identity. It is stable when the directory moves behind
/// a link, and it still names a file that has been deleted, because the directory is still there.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Entry {
    dir: FileId,
    name: OsString,
}

impl Entry {
    /// The entry of the file `path` names, its links followed. `None` when no file is there.
    pub(super) fn of(path: &Path) -> Option<Self> {
        Self::at(&std::fs::canonicalize(path).ok()?)
    }

    /// The entry an absolute `path` names, whether or not a file is there now: its directory must still be.
    fn at(path: &Path) -> Option<Self> {
        Some(Self {
            dir: FileId::of(path.parent()?)?,
            name: path.file_name()?.to_owned(),
        })
    }
}

/// The path a session is filed under: the path as it is spelled, made absolute. It reads no link, so it is the
/// same before and after a link is made, and it still names a file that has been deleted.
pub(super) fn spelled(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// What each held session is filed under, and the reverse.
#[derive(Default)]
pub(super) struct HeldFiles {
    /// A lookup by spelled path is one map read.
    by_path: HashMap<PathBuf, Vec<String>>,
    /// A lookup by file is one map read. Only a file that exists when its session is filed is here.
    by_file: HashMap<FileId, Vec<String>>,
    /// A lookup by directory and name is one map read. Only a file that exists when its session is filed is here.
    by_entry: HashMap<Entry, Vec<String>>,
    /// The keys each session is filed under. A removal takes out these keys, not keys computed from the file as
    /// it is now: the file may have been deleted, linked or renamed since it was filed.
    filed: HashMap<String, Filed>,
}

struct Filed {
    path: PathBuf,
    file: Option<FileId>,
    entry: Option<Entry>,
}

impl HeldFiles {
    /// File `id` under `file`, in place of the keys it had. `None` files nothing.
    pub(super) fn file(&mut self, id: &str, file: Option<&Path>) {
        self.remove(id);
        let Some(file) = file else {
            return;
        };
        let filed = Filed {
            path: spelled(file),
            file: FileId::of(file),
            entry: Entry::of(file),
        };
        add(&mut self.by_path, filed.path.clone(), id);
        if let Some(file) = filed.file {
            add(&mut self.by_file, file, id);
        }
        if let Some(entry) = &filed.entry {
            add(&mut self.by_entry, entry.clone(), id);
        }
        self.filed.insert(id.to_owned(), filed);
    }

    /// Drop the keys `id` is filed under. The other sessions filed under the same keys stay filed.
    pub(super) fn remove(&mut self, id: &str) {
        let Some(filed) = self.filed.remove(id) else {
            return;
        };
        drop_id(&mut self.by_path, &filed.path, id);
        if let Some(file) = filed.file {
            drop_id(&mut self.by_file, &file, id);
        }
        if let Some(entry) = filed.entry {
            drop_id(&mut self.by_entry, &entry, id);
        }
    }

    /// The sessions filed under the file `path` names, or under the path as spelled. Not checked against the file
    /// the sessions write now; `Registry::held_at_file` does that.
    pub(super) fn candidates(&self, path: &Path) -> Vec<String> {
        let by_file = FileId::of(path).and_then(|file| self.by_file.get(&file));
        union(by_file, self.by_path.get(&spelled(path)))
    }

    /// The sessions filed under the file a deleted `path` named: by its directory and name, and by the path as spelled.
    pub(super) fn deleted(&self, path: &Path) -> Vec<String> {
        let absolute = spelled(path);
        let by_entry = Entry::at(&absolute).and_then(|entry| self.by_entry.get(&entry));
        union(by_entry, self.by_path.get(&absolute))
    }
}

/// Add `id` under `key`, once.
fn add<K: Eq + Hash>(map: &mut HashMap<K, Vec<String>>, key: K, id: &str) {
    let ids = map.entry(key).or_default();
    if !ids.iter().any(|held| held == id) {
        ids.push(id.to_owned());
    }
}

/// Take `id` out from under `key`, and the key too once no session is filed under it.
fn drop_id<K: Eq + Hash>(map: &mut HashMap<K, Vec<String>>, key: &K, id: &str) {
    if let Some(ids) = map.get_mut(key) {
        ids.retain(|held| held != id);
        if ids.is_empty() {
            map.remove(key);
        }
    }
}

/// The ids under two keys, each once.
fn union(a: Option<&Vec<String>>, b: Option<&Vec<String>>) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in a.into_iter().chain(b).flatten() {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

