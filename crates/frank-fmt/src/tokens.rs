//! Token counting: exact BPE counts and a file cache for them.
//!
//! [`count_tokens_exact`] encodes with the real `tiktoken-rs` `o200k_base` BPE table (GPT-4o / o1 /
//! GPT-5). The table is embedded in the binary and built once on first use. The count is
//! approximate for non-OpenAI models (Anthropic publishes no tokenizer; within ~5-10% on
//! English/code text), which is good enough for budget estimates.
//!
//! [`TokenCache`] keeps exact counts keyed by a file's path or a shipped role's label, modified
//! time and length, so a second `frank role show --loaded` does not re-encode unchanged files.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tiktoken_rs::{CoreBPE, o200k_base};

static O200K: LazyLock<CoreBPE> =
    LazyLock::new(|| o200k_base().expect("embedded o200k_base BPE tables failed to load"));

/// Exact token count with the `o200k_base` BPE table. Uses ordinary encoding (no special-token
/// handling), the right choice for measuring user/model content rather than wire-protocol tokens.
pub fn count_tokens_exact(text: &str) -> usize {
    O200K.encode_ordinary(text).len()
}

/// One cached file count. `modified` and `len` are the key: a change to either recounts the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct CachedCount {
    modified: u64,
    len: u64,
    tokens: usize,
}

/// Exact token counts keyed by label (a file's absolute path, or a shipped role's label), modified
/// time and length.
///
/// The cache is a JSON file, so it survives between runs; [`TokenCache::save`] writes it only when
/// a count was added or replaced.
#[derive(Debug, Clone)]
pub struct TokenCache {
    path: PathBuf,
    entries: BTreeMap<String, CachedCount>,
    dirty: bool,
}

impl TokenCache {
    /// The cache file under `agent_dir`, loaded if it exists and empty when it does not.
    pub fn load(agent_dir: &Path) -> Self {
        let path = agent_dir.join("cache").join("tokens.json");
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        TokenCache {
            path,
            entries,
            dirty: false,
        }
    }

    /// The exact token count of the file at `path`, counted now when the cache is stale or empty.
    pub fn tokens(&mut self, path: &Path) -> Result<usize> {
        let key = path.display().to_string();
        let (modified, len) = path_stamp(path)?;
        if let Some(tokens) = self.cached(&key, modified, len) {
            return Ok(tokens);
        }
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Ok(self.insert(key, modified, len, &text))
    }

    /// The exact token count of `text` under `key`, counted now when the entry is missing or its
    /// `modified` and `len` differ. The caller supplies the stamp: a file passes its own
    /// [`path_stamp`], and embedded text passes its label and a length it can vouch for.
    pub fn count_text(&mut self, key: &str, modified: u64, len: u64, text: &str) -> usize {
        match self.cached(key, modified, len) {
            Some(tokens) => tokens,
            None => self.insert(key.to_owned(), modified, len, text),
        }
    }

    fn insert(&mut self, key: String, modified: u64, len: u64, text: &str) -> usize {
        let tokens = count_tokens_exact(text);
        self.entries.insert(
            key,
            CachedCount {
                modified,
                len,
                tokens,
            },
        );
        self.dirty = true;
        tokens
    }

    fn cached(&self, key: &str, modified: u64, len: u64) -> Option<usize> {
        self.entries
            .get(key)
            .filter(|entry| entry.modified == modified && entry.len == len)
            .map(|entry| entry.tokens)
    }

    /// Writes the cache file when a count changed. Creates `cache/` if it is missing.
    pub fn save(&self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let text = serde_json::to_string(&self.entries)?;
        let temporary = self.path.with_extension("json.tmp");
        let mut file = fs::File::create(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("write {}", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, &self.path)
            .with_context(|| format!("rename {}", self.path.display()))?;
        Ok(())
    }
}

/// The modified time in nanoseconds since the epoch (0 when unknown) and the length of `path`: the
/// stamp a [`TokenCache`] entry is checked against.
pub fn path_stamp(path: &Path) -> Result<(u64, u64)> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    // frank-fmt is an L0 leaf with no Frank dependency (AGENTS.md layer table), so the epoch
    // reading is std's rather than frank_types::since_epoch, which is the same expression.
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| {
            since.as_secs() * 1_000_000_000 + u64::from(since.subsec_nanos())
        });
    Ok((modified, meta.len()))
}
