//! Chat prefs sidecar: in-memory model/thinking/display-name overrides.
//!
//! The sidecar lives next to the session file (`<stem>-prefs.json`) once
//! the session has a save path, else at `~/.frank/chat-prefs.json`.
//! JSON shape is `{model?, thinking?, display_name?}`; absent or
//! unparseable files read back as defaults, never as errors.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// In-memory chat overrides persisted as a JSON sidecar.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatPrefs {
    /// Provider model override, e.g. `"openrouter/..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Thinking level override: `low` | `medium` | `high`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Session display name (filename-safe per `sanitize_session_name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Panel mode + tab as one wire string (`closed|strip|docked:<Tab>|popup:<Tab>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<String>,
    /// Persisted theme name: `dark` | `light` | an external theme file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Saved /profile choice. Startup order: --profile, this, FRANK_PROFILE, then repo and user active (main.rs:3240-3247).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Disabled plugin and MCP entries: `plugin:<name>` or `mcp:<name>`. Absent means enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_extensions: Vec<String>,
    /// Show HH:MM:SS on user and assistant headers; absent means on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_timestamps: Option<bool>,
    /// Motion effects on paint and triggers; absent means on. `FRANK_NO_ANIM=1` forces them off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<bool>,
    /// Lines per mouse-wheel tick in the transcript. `None` means 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_lines: Option<u16>,
    /// Reverse the transcript wheel direction. `None` means false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invert_scroll: Option<bool>,
}

impl ChatPrefs {
    /// Load prefs from `path`; missing or unparseable files yield defaults.
    pub fn load(path: &Path) -> Self {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.trim().is_empty() {
            return Self::default();
        }
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// Save prefs atomically (write-temp-then-rename), creating parents.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                create_secret_dir_all(parent)?;
            }
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        write_durable(path, text.as_bytes())
    }

    /// True when `key` (`plugin:<name>` or `mcp:<name>`) is in the disabled list.
    pub fn extension_disabled(&self, key: &str) -> bool {
        self.disabled_extensions.iter().any(|k| k == key)
    }

    /// Adds (`disabled` true) or removes `key`; the list stays sorted with no duplicates.
    pub fn set_extension_disabled(&mut self, key: &str, disabled: bool) {
        if disabled {
            if !self.extension_disabled(key) {
                self.disabled_extensions.push(key.to_string());
                self.disabled_extensions.sort();
            }
        } else {
            self.disabled_extensions.retain(|k| k != key);
        }
    }
}

/// Owner-only directory creation for the prefs sidecar parent.
fn create_secret_dir_all(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically replaces `dest` with `bytes`: stage them in a sibling temp file, fsync it, rename it over
/// `dest`, then fsync the parent directory. Any failure removes the staged temp file and returns the error.
/// The caller creates `dest`'s parent directory.
fn write_durable(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination has no file name"))?
        .to_string_lossy();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{name}.tmp-{}-{nanos}-{counter}", std::process::id()));
    let result = stage_temp(&tmp, bytes).and_then(|()| {
        std::fs::rename(&tmp, dest)?;
        std::fs::File::open(parent)?.sync_all()
    });
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

/// Writes `bytes` to a new owner-only file at `tmp` (0600 on unix, created exclusively) and fsyncs it.
/// A file whose size is not `bytes.len()` is refused.
fn stage_temp(tmp: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if file.metadata()?.len() != bytes.len() as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged temp size mismatch: refusing publication",
        ));
    }
    Ok(())
}

/// Home dir from `$HOME` / `$USERPROFILE`; `None` when neither is set.
fn home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

/// Sidecar path for a session: sibling `<stem>-prefs.json` next to the
/// saved session file, else `~/.frank/chat-prefs.json` (relative
/// `.frank/chat-prefs.json` when no home variable is set).
pub fn prefs_path_for_session(save_path: Option<&Path>) -> PathBuf {
    match save_path {
        Some(session) => {
            let stem = session
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".to_string());
            let name = format!("{stem}-prefs.json");
            match session.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
                _ => PathBuf::from(name),
            }
        }
        None => match home_dir() {
            Some(home) => home.join(".frank").join("chat-prefs.json"),
            None => PathBuf::from(".frank").join("chat-prefs.json"),
        },
    }
}

