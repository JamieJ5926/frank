//! Central registry of root sessions, stored at `~/.frank/roots.toml`.
//!
//! A root is a long-lived chat session bound to one project directory and one
//! profile. The registry owns only the durable description of each root. It
//! never touches a session journal: removing a root drops its entry and leaves
//! the journal on disk.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Durable description of one root session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSessionSpec {
    /// Unique, filename-safe name shown in the root chooser.
    pub label: String,
    /// Canonical project directory the root runs in.
    pub cwd: PathBuf,
    /// Profile name the root runs with.
    pub profile: String,
    /// Journal identity. Defaults to `label` and is persisted on add.
    pub session_id: Option<String>,
}

/// In-memory view of `roots.toml`. Labels and session ids are unique.
#[derive(Clone, Debug, Default)]
pub struct RootRegistry {
    specs: Vec<RootSessionSpec>,
}
#[derive(Serialize)]
struct RootsDoc<'a> {
    #[serde(rename = "root")]
    roots: &'a [RootSessionSpec],
}

impl RootRegistry {
    /// Load the registry at `path`. A missing file is an empty registry.
    pub fn load(path: &Path) -> Result<Self> {
        let mut registry = Self::default();
        for entry in crate::panel_data::session::read_roots(path)? {
            registry.insert_checked(RootSessionSpec {
                label: entry.label,
                cwd: entry.project_dir,
                profile: entry.profile,
                session_id: entry.session_id,
            })?;
        }
        Ok(registry)
    }

    /// Every root, in insertion order.
    pub fn specs(&self) -> &[RootSessionSpec] {
        &self.specs
    }

    /// The root with `label`, if present.
    pub fn get(&self, label: &str) -> Option<&RootSessionSpec> {
        self.specs.iter().find(|spec| spec.label == label)
    }

    /// Add a root. The cwd must exist and is stored canonicalized. A missing
    /// `session_id` becomes the label.
    pub fn add(&mut self, mut spec: RootSessionSpec) -> Result<()> {
        spec.cwd = canonical_dir(&spec.label, &spec.cwd)?;
        self.insert_checked(spec)
    }

    /// Remove the root with `label`. The journal named by its session id is
    /// left on disk.
    pub fn remove(&mut self, label: &str) -> Result<()> {
        let index = self
            .specs
            .iter()
            .position(|spec| spec.label == label)
            .with_context(|| format!("no root named `{label}`"))?;
        self.specs.remove(index);
        Ok(())
    }

    /// Write the registry to `path` atomically: temp file, fsync, rename, then
    /// fsync the parent directory.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string(&RootsDoc { roots: &self.specs })
            .context("serialize root registry")?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
        let file_name = path.file_name().context("roots path has no file name")?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(
            ".{}.tmp-{}-{nanos}",
            file_name.to_string_lossy(),
            std::process::id()
        ));
        let written = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)?;
            std::fs::File::open(parent)?.sync_all()
        })();
        if let Err(err) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("write {}", path.display()));
        }
        Ok(())
    }

    /// The canonical registry location, `$HOME/.frank/roots.toml`.
    pub fn default_path() -> Result<PathBuf> {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .context("HOME is not set; cannot locate ~/.frank/roots.toml")?;
        Ok(PathBuf::from(home).join(".frank").join("roots.toml"))
    }

    fn insert_checked(&mut self, mut spec: RootSessionSpec) -> Result<()> {
        check_name("root label", &spec.label)?;
        if self.specs.iter().any(|existing| existing.label == spec.label) {
            bail!("root `{}` already exists", spec.label);
        }
        let profile = spec.profile.trim();
        if profile.is_empty() {
            bail!("root `{}` profile must not be empty", spec.label);
        }
        spec.profile = profile.to_owned();
        let session_id = spec.session_id.get_or_insert_with(|| spec.label.clone());
        check_name("session id", session_id)?;
        if self
            .specs
            .iter()
            .any(|existing| existing.session_id.as_deref() == Some(session_id.as_str()))
        {
            bail!("session id `{session_id}` is already used by another root");
        }
        self.specs.push(spec);
        Ok(())
    }
}

fn check_name(field: &str, value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        bail!("{field} `{value}` must be 1-64 ASCII letters, digits, `-` or `_`");
    }
    Ok(())
}

fn canonical_dir(label: &str, cwd: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(cwd)
        .with_context(|| format!("root `{label}` cwd {} does not exist", cwd.display()))?;
    if !canonical.is_dir() {
        bail!("root `{label}` cwd {} is not a directory", canonical.display());
    }
    Ok(canonical)
}

