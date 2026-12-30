//! Runtime asset lookup and the values the panel reads from the `paths.toml` table. Model-facing text
//! and config files ship under `assets/` next to the binary and are read from disk, nearest root first,
//! so an edit takes effect without a rebuild. Nothing here is compiled in: an asset the roots do not hold
//! is an error that names every path tried.

use std::fmt;
use std::path::{Path, PathBuf};

/// Names Frank's agent tree.
const AGENT_DIR_ENV: &str = "FRANK_AGENT_DIR";
/// Names the Frank home whose `defaults/` holds shipped assets.
const AGENT_HOME_ENV: &str = "FRANK_AGENT_HOME";
/// Overrides the shipped defaults root when set and non-empty.
const DEFAULTS_DIR_ENV: &str = "FRANK_DEFAULTS_DIR";
/// The subdirectory of the binary's `assets/` holding the vendored old-Frank tree: its file names are
/// old-Frank's (`config/kernel.toml`, `profiles/...`) and the workspace `assets/` tree holds the v3 files
/// under other names.
const SHIPPED_ASSET_DIR: &str = "old-frank";
/// The table of path values, `config/paths.toml` in the shipped assets.
const PATHS_TABLE: &str = "paths.toml";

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

/// `$FRANK_AGENT_DIR` when set and non-empty; otherwise `$FRANK_AGENT_HOME` when set and non-empty;
/// otherwise `~/.frank/agent`. Never `~/.omp`.
pub fn agent_dir() -> PathBuf {
    agent_dir_from(
        env_non_empty(AGENT_DIR_ENV),
        env_non_empty(AGENT_HOME_ENV),
        &home_dir(),
    )
}

/// Nearest first: `<cwd>/.frank`, `agent_dir()`, the defaults directory under `$FRANK_DEFAULTS_DIR` when
/// set and non-empty, else `${FRANK_AGENT_HOME:-~/.frank/agent}/defaults`, then the directory the install
/// ships beside the binary ([`shipped_asset_dir`]). Existence is not checked here.
fn asset_roots() -> Vec<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut roots = roots_from(
        &cwd,
        agent_dir(),
        defaults_dir_from(
            env_non_empty(DEFAULTS_DIR_ENV),
            env_non_empty(AGENT_HOME_ENV),
            &home_dir(),
        ),
    );
    roots.extend(shipped_asset_dir());
    roots
}

/// The asset directory the install ships beside the binary, `<dir of the executable>/assets/old-frank`.
/// A build that has no such directory beside it (a `cargo run`, or a prefix install that did not copy it)
/// resolves nothing from here.
fn shipped_asset_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("assets").join(SHIPPED_ASSET_DIR))
}

/// The first root where `<root>/<rel>` is a file.
pub fn asset_path(rel: &str) -> Result<PathBuf, AssetError> {
    lookup(rel, &asset_roots())
}

/// The path stored under `key` in `config/paths.toml`. A leading `~/` expands against `$HOME`.
pub fn path_value(key: &str) -> Result<PathBuf, String> {
    expand(key, &text_value(key)?)
}

/// The path stored under `key`, or `None` when the key is absent. A present but blank or non-string value
/// is still an error; only absence is optional.
pub fn path_value_opt(key: &str) -> Result<Option<PathBuf>, String> {
    let (_file, table) =
        read_table(PATHS_TABLE).map_err(|error| format!("key \"{key}\": {error}"))?;
    match table.get(key) {
        None => Ok(None),
        Some(_) => path_value(key).map(Some),
    }
}

/// The non-blank string stored under `key` in `config/paths.toml`. A missing key, a non-string or blank
/// value, or a missing asset is an error naming the key and file; there is no default.
fn text_value(key: &str) -> Result<String, String> {
    let (file, table) = read_table(PATHS_TABLE).map_err(|error| format!("key \"{key}\": {error}"))?;
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("key \"{key}\" missing, blank, or not a string in {}", file.display())
        })
}

/// The table `file` (`paths.toml` or `devices.toml`) in effect, parsed: `<cwd>/.frank/<file>`, then
/// `$HOME/.frank/<file>`, then the shipped `config/<file>` asset. The winning file is taken whole.
pub fn read_table(file: &str) -> Result<(PathBuf, toml::Value), String> {
    let path = table_file(file)?;
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let table: toml::Value =
        toml::from_str(&text).map_err(|error| format!("parse {}: {error}", path.display()))?;
    Ok((path, table))
}

fn table_file(file: &str) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project = cwd.join(".frank").join(file);
    if project.is_file() {
        return Ok(project);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        let user = Path::new(&home).join(".frank").join(file);
        if user.is_file() {
            return Ok(user);
        }
    }
    asset_path(&format!("config/{file}")).map_err(|error| error.to_string())
}

/// `value` as a path: a leading `~/` expands against `$HOME`. `key` names the value in the error.
pub fn expand(key: &str, value: &str) -> Result<PathBuf, String> {
    match value.strip_prefix("~/") {
        Some(rest) => {
            let home = std::env::var("HOME")
                .map_err(|_| format!("key \"{key}\": $HOME unset, cannot expand ~/"))?;
            Ok(PathBuf::from(home).join(rest))
        }
        None => Ok(PathBuf::from(value)),
    }
}

/// The first root where `rel` is a file; otherwise an error naming every path tried.
fn lookup(rel: &str, roots: &[PathBuf]) -> Result<PathBuf, AssetError> {
    let mut tried: Vec<PathBuf> = roots.iter().map(|root| root.join(rel)).collect();
    match tried.iter().position(|candidate| candidate.is_file()) {
        Some(index) => Ok(tried.swap_remove(index)),
        None => Err(AssetError {
            rel: rel.to_owned(),
            tried,
        }),
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    non_empty(std::env::var(name).ok())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| String::from(".")))
}

fn agent_dir_from(explicit: Option<String>, agent_home: Option<String>, home: &Path) -> PathBuf {
    if let Some(dir) = non_empty(explicit) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = non_empty(agent_home) {
        return PathBuf::from(dir);
    }
    home.join(".frank/agent")
}

fn defaults_dir_from(
    defaults_override: Option<String>,
    agent_home: Option<String>,
    home: &Path,
) -> PathBuf {
    if let Some(dir) = non_empty(defaults_override) {
        return PathBuf::from(dir);
    }
    let frank_home = match non_empty(agent_home) {
        Some(dir) => PathBuf::from(dir),
        None => home.join(".frank/agent"),
    };
    frank_home.join("defaults")
}

fn roots_from(cwd: &Path, agent_dir: PathBuf, defaults: PathBuf) -> Vec<PathBuf> {
    vec![cwd.join(".frank"), agent_dir, defaults]
}
