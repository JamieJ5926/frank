//! An installable registry (L0): a set of entries installed once at startup, then iterated or
//! looked up by key. A crate that owns a family of entries (providers, tools, commands) keeps its
//! entry type and a `static Registry<Entry>`; the crates that supply entries never edit the owner.
//!
//! Install-once is the invariant. A second install, or an entry whose key repeats, is an error
//! and leaves the registry as it was. Reads need no lock: the table is fixed after the install.

use std::fmt;
use std::sync::OnceLock;

/// An entry that a registry looks up by key.
pub trait Keyed {
    /// The key this entry is looked up by. Unique within one registry.
    fn key(&self) -> &'static str;
}

/// Why an install was refused. The registry keeps the table it already had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// The registry already holds its table. Install before the first read that settles it.
    AlreadyInstalled,
    /// Two entries in the install share this key.
    DuplicateKey(&'static str),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyInstalled => f.write_str("the registry is already installed"),
            Self::DuplicateKey(key) => write!(f, "two entries share the key '{key}'"),
        }
    }
}

impl std::error::Error for InstallError {}

/// A table of entries, installed once. Declare it as a `static`.
pub struct Registry<T: 'static> {
    table: OnceLock<Vec<&'static T>>,
}

impl<T: 'static> Registry<T> {
    pub const fn new() -> Self {
        Self {
            table: OnceLock::new(),
        }
    }

    /// The installed entries, in install order. Empty until an install.
    pub fn entries(&self) -> &[&'static T] {
        self.table.get().map_or(&[], Vec::as_slice)
    }
}

impl<T: 'static> Default for Registry<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Keyed + 'static> Registry<T> {
    /// Installs `entries`. Fails, changing nothing, when the registry already has its table or
    /// two entries share a key.
    pub fn install(&self, entries: &[&'static T]) -> Result<(), InstallError> {
        if self.table.get().is_some() {
            return Err(InstallError::AlreadyInstalled);
        }
        if let Some(key) = repeated_key(entries) {
            return Err(InstallError::DuplicateKey(key));
        }
        self.table
            .set(entries.to_vec())
            .map_err(|_| InstallError::AlreadyInstalled)
    }

    /// The entries, installing `default` first when nothing is installed yet. Whoever settles the
    /// table first wins, so a later `install` fails with `AlreadyInstalled`. `default` must have
    /// distinct keys; `install` is the checked path.
    pub fn entries_or_install(&self, default: &[&'static T]) -> &[&'static T] {
        self.table.get_or_init(|| default.to_vec()).as_slice()
    }

    /// The entry whose key is `key`, among the installed ones.
    pub fn get(&self, key: &str) -> Option<&'static T> {
        self.entries().iter().copied().find(|e| e.key() == key)
    }
}

fn repeated_key<T: Keyed>(entries: &[&T]) -> Option<&'static str> {
    entries.iter().enumerate().find_map(|(at, entry)| {
        let key = entry.key();
        entries[..at]
            .iter()
            .any(|earlier| earlier.key() == key)
            .then_some(key)
    })
}
