//! Runtime asset lookup and the shipped defaults.
//!
//! A bundled file is read from disk, nearest root first, so an edit takes effect without a
//! rebuild. The roots are the project's config directory, the agent directory, then the defaults
//! directory under the agent directory; their names come from `app.toml` rather than from
//! constants here. `seed_defaults` writes the shipped config files into the defaults directory on
//! first use and never overwrites an existing file, so a user's edit survives. Seat instruction
//! text is never seeded: it is read from the checkout or the installed tree, and a copy from the
//! binary would bring back a stale file.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context;
use frank_fs::path_utils::resolve_under;

use crate::Settings;
use crate::init::InitSettings;
use frank_config::app::AppDoc;

/// A relative asset that no root provides. `Display` lists every path tried, one per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetError {
    rel: String,
    tried: Vec<PathBuf>,
}

impl fmt::Display for AssetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "asset \"{}\" not found; tried:", self.rel)?;
        for (index, path) in self.tried.iter().enumerate() {
            if index > 0 {
                writeln!(formatter)?;
            }
            write!(formatter, "  {}", path.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for AssetError {}

/// The seed directory `frank init` copies from: `init.seedDir`, resolved like `update.binDir` (`~`
/// expands, a relative path is taken under the binary's directory, an absolute path is used as
/// written, nothing is canonicalized). Empty is an error, so a seed directory is always named.
pub fn seed_dir(settings: &Settings) -> anyhow::Result<PathBuf> {
    let configured = settings.get::<InitSettings>().seed_dir.trim();
    if configured.is_empty() {
        anyhow::bail!("init.seedDir is empty: set it to the seed folder, or leave the default");
    }
    resolve_under(&bin_dir()?, configured, "", "init.seedDir")
}

/// The seed installed beside the running binary: the default of `init.seedDir`, resolved as
/// [`seed_dir`] resolves it, whatever the settings say.
pub fn installed_seed_dir() -> anyhow::Result<PathBuf> {
    resolve_under(&bin_dir()?, crate::init::ROWS[0].default, "", "init.seedDir")
}

fn bin_dir() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("resolve the frank binary for init.seedDir")?;
    let dir = exe
        .parent()
        .context("the frank binary has no parent directory for init.seedDir")?;
    Ok(dir.to_path_buf())
}

/// The files shipped inside the binary for seeding, keyed by their `assets/`-relative path. The
/// bytes are the same files the build embeds for `include_str!`, so an edited config file is
/// seeded as the build carries it.
const SHIPPED: &[(&str, &[u8])] = &[
    (
        "config/app.toml",
        frank_config::app::APP_TOML.as_bytes(),
    ),
    (
        "config/keybindings.toml",
        include_bytes!("../../../assets/config/keybindings.toml"),
    ),
    (
        "config/models.toml",
        frank_ai::catalog::MODELS_TOML.as_bytes(),
    ),
    (
        "config/paths.toml",
        include_bytes!("../../../assets/config/paths.toml"),
    ),
    (
        "config/settings-defaults.toml",
        crate::DEFAULTS_TOML.as_bytes(),
    ),
];

/// Every asset the binary carries for seeding, in the order it ships them.
pub fn shipped() -> &'static [(&'static str, &'static [u8])] {
    SHIPPED
}

/// The asset roots, nearest first: `<cwd>/<projectConfigDir>`, the agent directory, then the
/// defaults directory under the agent directory. Existence is not checked.
pub fn roots(app: &AppDoc, agent_dir: &Path, cwd: &Path) -> Vec<PathBuf> {
    vec![
        cwd.join(&app.project_config_dir),
        agent_dir.to_owned(),
        defaults_dir(app, agent_dir),
    ]
}

/// The directory `seed_defaults` writes into: `defaultsDirName` under the agent directory.
pub fn defaults_dir(app: &AppDoc, agent_dir: &Path) -> PathBuf {
    agent_dir.join(&app.assets.defaults_dir_name)
}

/// True when `rel` is seat instruction text, by the prefixes in `[assets] seatPrefixes`. Seat
/// files are read from the checkout and are never written from the binary.
pub fn is_seat_instruction(app: &AppDoc, rel: &str) -> bool {
    app.assets
        .seat_prefixes
        .iter()
        .any(|prefix| rel.starts_with(prefix))
}

/// The first root where `<root>/<rel>` is a file.
pub fn path(rel: &str, roots: &[PathBuf]) -> Result<PathBuf, AssetError> {
    lookup(rel, roots, Path::is_file)
}

/// The files `seed_defaults` would touch: a shipped file whose default copy is missing, in
/// shipped order. A seat instruction is never listed.
pub fn seed_plan(app: &AppDoc, roots: &[PathBuf], agent_dir: &Path) -> Vec<PathBuf> {
    let defaults = defaults_dir(app, agent_dir);
    if roots.last() != Some(&defaults) {
        return Vec::new();
    }
    shipped()
        .iter()
        .map(|(rel, _)| *rel)
        .filter(|rel| !is_seat_instruction(app, rel))
        .map(|rel| defaults.join(rel))
        .filter(|target| !target.is_file())
        .collect()
}

/// Writes each missing shipped file under the defaults directory, creating parent directories.
/// Never overwrites an existing file. Returns the files it wrote.
pub fn seed_defaults(
    app: &AppDoc,
    roots: &[PathBuf],
    agent_dir: &Path,
) -> io::Result<Vec<PathBuf>> {
    let defaults = defaults_dir(app, agent_dir);
    if roots.last() != Some(&defaults) {
        return Ok(Vec::new());
    }
    let mut written = Vec::new();
    for (rel, bytes) in shipped() {
        if is_seat_instruction(app, rel) {
            continue;
        }
        let target = defaults.join(rel);
        if target.is_file() {
            continue;
        }
        fs::create_dir_all(target.parent().unwrap_or(&defaults))?;
        fs::write(&target, bytes)?;
        written.push(target);
    }
    Ok(written)
}

/// The text of a bundled file: the nearest root's copy, else the copy the binary carries, so a
/// read works on a clean machine and never has to write anything first. A root's copy that cannot
/// be read is an error, not a fallback, because a broken user file must not look like a missing one.
pub fn read_text(rel: &str, roots: &[PathBuf]) -> Result<String, AssetError> {
    match path(rel, roots) {
        Ok(path) => match fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(_) => Err(AssetError {
                rel: rel.to_owned(),
                tried: vec![path],
            }),
        },
        Err(error) => match shipped_text(rel) {
            Some(text) => Ok(text.to_owned()),
            None => Err(error),
        },
    }
}

/// The shipped copy of `rel` as text, when the binary carries one.
fn shipped_text(rel: &str) -> Option<&'static str> {
    SHIPPED
        .iter()
        .find(|(name, _)| *name == rel)
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
}

fn lookup(
    rel: &str,
    roots: &[PathBuf],
    accept: impl Fn(&Path) -> bool,
) -> Result<PathBuf, AssetError> {
    let mut tried: Vec<PathBuf> = roots.iter().map(|root| root.join(rel)).collect();
    match tried.iter().position(|candidate| accept(candidate)) {
        Some(index) => Ok(tried.swap_remove(index)),
        None => Err(AssetError {
            rel: rel.to_owned(),
            tried,
        }),
    }
}
