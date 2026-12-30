//! Path values from `assets/config/paths.toml`, so no machine path ships in the binary and a
//! machine can move one without a rebuild. Read nearest asset root first, with the `assets` module
//! resolving the roots. A value resolves the way every configured directory does
//! (`frank_fs::path_utils::resolve_under`): `~` or a `~/` prefix expands against the home
//! directory, an absolute value is used as written, and a relative one is under the agent
//! directory, which the caller passes in already resolved, so a moved agent directory moves them.

use std::path::{Path, PathBuf};

use crate::assets;
use frank_fs::path_utils::resolve_under;

/// The asset holding the path table, relative to an asset root.
pub const PATHS_ASSET: &str = "config/paths.toml";

/// The key for the sessions directory, the one the `sessionDirEnv` variable replaces.
pub const SESSION_DIR_KEY: &str = "sessionDir";

/// The keys `frank config paths` prints, in table order. Taken from the file itself, so a key
/// added to `paths.toml` is listed without a code change.
pub fn keys(roots: &[PathBuf]) -> Result<Vec<String>, String> {
    let (_, table) = read_table(roots)?;
    Ok(table.keys().cloned().collect())
}

/// The path stored under `key`, resolved against `agent_dir`. A missing key, a non-string or blank
/// value is an error naming the key and the file.
pub fn path_value(roots: &[PathBuf], agent_dir: &Path, key: &str) -> Result<PathBuf, String> {
    let (file, table) = read_table(roots).map_err(|error| format!("key \"{key}\": {error}"))?;
    let text = table
        .get(key)
        .and_then(toml::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("key \"{key}\" missing, blank, or not a string in {file}"))?;
    resolve_under(agent_dir, text, "", key).map_err(|error| format!("key \"{key}\": {error:#}"))
}

/// Every key with its path resolved against `agent_dir`, in table order.
pub fn resolved(roots: &[PathBuf], agent_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    keys(roots)?
        .into_iter()
        .map(|key| path_value(roots, agent_dir, &key).map(|path| (key, path)))
        .collect()
}

fn read_table(roots: &[PathBuf]) -> Result<(String, toml::Table), String> {
    let text = assets::read_text(PATHS_ASSET, roots).map_err(|error| error.to_string())?;
    let table: toml::Table =
        toml::from_str(&text).map_err(|error| format!("parse {PATHS_ASSET}: {error}"))?;
    Ok((PATHS_ASSET.to_owned(), table))
}
