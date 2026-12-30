/// One registered root, read from `~/.frank/roots.toml`. Mirrors
/// `RootSessionSpec` in `frank_chat::root_sessions`, so the file format stays
/// the same for both readers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RootEntry {
    pub label: String,
    #[serde(rename = "cwd")]
    pub project_dir: std::path::PathBuf,
    pub profile: String,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct RootsFile {
    #[serde(default, rename = "root")]
    roots: Vec<RootEntry>,
}

/// Parse every `[[root]]` entry in `path`, with no validation. A missing file
/// is an empty list. Label, session-id and profile checks, unique labels and
/// the session-id default stay in `frank_chat::root_sessions::RootRegistry`.
pub fn read_roots(path: &std::path::Path) -> anyhow::Result<Vec<RootEntry>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err)
                .map_err(|err: std::io::Error| anyhow::anyhow!("read {}: {err}", path.display()));
        }
    };
    let file: RootsFile =
        toml::from_str(&text).map_err(|err| anyhow::anyhow!("parse {}: {err}", path.display()))?;
    Ok(file.roots)
}
