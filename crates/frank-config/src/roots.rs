//! The root registry: the one owner of `<daemon dir>/<daemon.rootsFile>` (default `roots.toml`).
//! Each `[[root]]` table binds one label to one project directory, one profile and one session
//! id. The daemon reads the file once at start and opens each stored root with its cwd and
//! profile, reopening the session named by `sessionId`. The CLI (`frank roots`) writes the same
//! file. The registry never touches a session journal: removing a root drops the entry and
//! leaves the journal on disk.
//!
//! Source: crates/frank-daemon/src/roots.rs (moved: `check_name`, `canonical_dir` and the
//! duplicate checks).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use frank_fs::durable_write::durable_write;

/// One stored root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RootSpec {
    /// The name a client addresses the root by: 1-64 ASCII letters, digits, `-` or `_`.
    pub label: String,
    /// The project directory the session runs in. Canonicalized on add.
    pub cwd: PathBuf,
    /// The profile the daemon opens the root's session with.
    pub profile: String,
    /// The session id the root reopens. Missing or empty on add becomes the label when the label
    /// is a valid session id; otherwise it stays unset.
    pub session_id: Option<String>,
}

/// The registry file: labels and session ids are unique.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RootRegistry {
    specs: Vec<RootSpec>,
}

#[derive(Deserialize, Serialize)]
struct RootsDoc {
    #[serde(default)]
    root: Vec<RootSpec>,
}

impl RootRegistry {
    /// Loads the registry at `path`. A missing file is an empty registry.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let doc: RootsDoc =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let mut registry = Self::default();
        for spec in doc.root {
            registry.insert_checked(spec)?;
        }
        Ok(registry)
    }

    /// Every root, in file order.
    pub fn specs(&self) -> &[RootSpec] {
        &self.specs
    }

    /// The root with `label`.
    pub fn get(&self, label: &str) -> Option<&RootSpec> {
        self.specs.iter().find(|spec| spec.label == label)
    }

    /// Adds a root. Its cwd must exist and is stored canonicalized. A missing or empty
    /// `sessionId` becomes the label when the label is a valid session id; a label the session
    /// rule refuses (such as `work_`) leaves it unset.
    pub fn add(&mut self, mut spec: RootSpec) -> Result<()> {
        spec.cwd = canonical_dir(&spec.label, &spec.cwd)?;
        if spec.session_id.as_deref().unwrap_or("").is_empty() {
            spec.session_id = Some(spec.label.clone())
                .filter(|label| frank_fs::session_id::assert_valid_session_id(label).is_ok());
        }
        self.insert_checked(spec)
    }

    /// Points the root with `label` at `session_id`, which must be valid and unused by any
    /// other root. Keeps the root's place in the file; saves nothing.
    pub fn set_session_id(&mut self, label: &str, session_id: &str) -> Result<()> {
        frank_fs::session_id::assert_valid_session_id(session_id)?;
        if self
            .specs
            .iter()
            .any(|existing| existing.label != label && existing.session_id.as_deref() == Some(session_id))
        {
            bail!("session id `{session_id}` is already used by another root");
        }
        let spec = self
            .specs
            .iter_mut()
            .find(|spec| spec.label == label)
            .with_context(|| format!("no root named `{label}`"))?;
        spec.session_id = Some(session_id.to_owned());
        Ok(())
    }

    /// Removes the root with `label`. Its journal stays on disk.
    pub fn remove(&mut self, label: &str) -> Result<()> {
        let index = self
            .specs
            .iter()
            .position(|spec| spec.label == label)
            .with_context(|| format!("no root named `{label}`"))?;
        self.specs.remove(index);
        Ok(())
    }

    /// Writes the registry to `path` atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string(&RootsDoc {
            root: self.specs.clone(),
        })
        .context("serializing the root registry")?;
        durable_write(path, text.as_bytes())
    }

    /// The stored chat root for a canonical folder, ignoring the main root.
    pub fn chat_for_cwd(&self, cwd: &Path) -> Option<&RootSpec> {
        self.specs
            .iter()
            .find(|spec| spec.label != "main" && spec.session_id.is_some() && spec.cwd == cwd)
    }

    /// A label and session id unique in this registry and not in `taken`, derived from the folder's name.
    pub fn unique_chat_label(&self, cwd: &Path, taken: &[String]) -> String {
        let raw = cwd
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let mut base = String::new();
        let mut last_dash = false;
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() {
                base.push(ch.to_ascii_lowercase());
                last_dash = false;
            } else if !last_dash && !base.is_empty() {
                base.push('-');
                last_dash = true;
            }
        }
        let trimmed = base.trim_matches('-');
        let mut base = if trimmed
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        {
            trimmed.to_owned()
        } else if trimmed.is_empty() {
            String::new()
        } else {
            format!("project-{trimmed}")
        };
        base.truncate(48);
        while base.ends_with('-') {
            base.pop();
        }
        if base.is_empty() {
            base.push_str("project");
        }
        for n in 1u32.. {
            let candidate = if n == 1 {
                base.clone()
            } else {
                format!("{base}-{n}")
            };
            // "main" is the reserved Main chat label.
            if candidate != "main"
                && !self
                    .specs
                    .iter()
                    .any(|spec| {
                        spec.label == candidate
                            || spec.session_id.as_deref() == Some(candidate.as_str())
                    })
                    && !taken.contains(&candidate)
            {
                return candidate;
            }
        }
        unreachable!()
    }

    fn insert_checked(&mut self, spec: RootSpec) -> Result<()> {
        ensure!(
            !spec.profile.trim().is_empty(),
            "root `{}` needs a profile",
            spec.label
        );
        check_name("root label", &spec.label)?;
        if self
            .specs
            .iter()
            .any(|existing| existing.label == spec.label)
        {
            bail!("root `{}` already exists", spec.label);
        }
        if let Some(session) = spec.session_id.as_deref() {
            frank_fs::session_id::assert_valid_session_id(session)?;
            if self
                .specs
                .iter()
                .any(|existing| existing.session_id.as_deref() == Some(session))
            {
                bail!("session id `{session}` is already used by another root");
            }
        }
        self.specs.push(spec);
        Ok(())
    }
}

/// Takes the blocking exclusive lock on `<registry path>.lock`; the returned file holds it until dropped.
pub fn lock_roots(path: &Path) -> Result<File> {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(PathBuf::from(name))?;
    lock.lock()?;
    Ok(lock)
}

fn check_name(field: &str, value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if !valid {
        bail!("{field} `{value}` must be 1-64 ASCII letters, digits, `-` or `_`");
    }
    Ok(())
}

fn canonical_dir(label: &str, cwd: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(cwd)
        .with_context(|| format!("root `{label}` cwd {} does not exist", cwd.display()))?;
    if !canonical.is_dir() {
        bail!(
            "root `{label}` cwd {} is not a directory",
            canonical.display()
        );
    }
    Ok(canonical)
}
