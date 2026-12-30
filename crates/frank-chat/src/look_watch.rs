//! The files the chat's look is read from, and whether any of them moved since the last look.
//!
//! The look comes from the global and project settings layers, settings fragments, the active
//! profile's `[settings]` and the theme files under `<agent dir>/themes/`. The chat and the standalone
//! column poll this set so an edit to any of them repaints without a restart. The set is one value,
//! so which theme the `theme` key names does not matter: every theme file is watched, and a
//! settings edit that switches the name is a settings edit. Every profile's `profile.toml` is
//! watched for the same reason.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use frank_loader::profile::PROFILE_FILE;

/// One watched file as the last poll saw it. A file that is absent has no `modified`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    fn of(path: PathBuf) -> Self {
        let meta = std::fs::metadata(&path).ok();
        Self {
            modified: meta.as_ref().and_then(|meta| meta.modified().ok()),
            len: meta.map_or(0, |meta| meta.len()),
            path,
        }
    }
}

/// The settings files, theme directory and profiles directory the look is read from, with the
/// stamps of the last poll.
pub(super) struct LookFiles {
    settings: [PathBuf; 2],
    themes: PathBuf,
    profiles: PathBuf,
    seen: Vec<Stamp>,
}

impl LookFiles {
    pub(super) fn new(
        global: PathBuf,
        project: PathBuf,
        themes: PathBuf,
        profiles: PathBuf,
    ) -> Self {
        let mut files = Self {
            settings: [global, project],
            themes,
            profiles,
            seen: Vec::new(),
        };
        files.seen = files.stamps();
        files
    }

    /// Whether a watched file was created, deleted or rewritten since the last call. The set the
    /// call saw is kept, so the same change is reported once.
    pub(super) fn changed(&mut self) -> bool {
        let now = self.stamps();
        let moved = now != self.seen;
        self.seen = now;
        moved
    }

    /// Takes the files as they are now without reporting a change, for a write the chat made and
    /// applied itself.
    pub(super) fn absorb(&mut self) {
        self.seen = self.stamps();
    }

    fn stamps(&self) -> Vec<Stamp> {
        let mut stamps: Vec<Stamp> = self
            .settings
            .iter()
            .flat_map(|path| [path.clone(), path.with_extension("yaml"), path.with_extension("yml")])
            .map(Stamp::of)
            .collect();
        let fragments = frank_settings::settings_d::settings_d_files(&self.settings[0]);
        stamps.extend(fragments.unwrap_or_default().into_iter().map(Stamp::of));
        stamps.extend(theme_files(&self.themes).into_iter().map(Stamp::of));
        stamps.extend(profile_files(&self.profiles).into_iter().map(Stamp::of));
        stamps
    }
}

/// The `profile.toml` of each entry in `dir`, by path, present or not. A directory that cannot be
/// read has none.
fn profile_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(PROFILE_FILE))
        .collect();
    files.sort();
    files
}

/// The `.toml` files directly in `dir`, by path. A directory that cannot be read has none.
fn theme_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    files.sort();
    files
}
