//! The loaded manifest for a role folder: one row per file the folder supplies, with the bytes it
//! contributes.
//!
//! No tokenizer here. `frank-loader` depends on `frank-types` and parsing crates only, so it builds
//! every row with `tokens: None` and the caller that owns a tokenizer fills them in (`frank-commands`
//! `role_show` does, from `frank_fmt::tokens`).
//!
//! Source: old Frank's `frank role show <role> --loaded` at earlier Frank b134a9536
//! (`frank_cli/src/role_show.rs` L413-592, the earlier loader's `root_prompt.rs` L8-523).

use std::fs;

use frank_types::loader::{LoadedManifest, LoadedMode, LoadedPart};

use crate::RoleFolder;
use crate::files::ROLE_FILES;

/// The manifest of `folder`, the kernel that resolved and one row per file the folder supplies, and
/// the text each row measured: `texts[i]` is the text behind `manifest.parts[i]`. One walk builds
/// both, so a file edited between two reads cannot pair one row's bytes with another row's text.
///
/// A folder reaches here only once its `agent.md` parsed, so the `agent.md` row is always present.
/// The scan already dropped any folder holding a file it could not read, so the `diagnostics` arm
/// here only fires if a file changes between that scan and this read.
pub fn role(folder: &RoleFolder) -> (LoadedManifest, Vec<Option<String>>) {
    let (layers, diagnostics) = rows(folder);
    let (parts, texts): (Vec<LoadedPart>, Vec<Option<String>>) = layers.into_iter().unzip();
    let mut manifest = LoadedManifest::new(kernel(folder), parts);
    manifest.diagnostics = diagnostics;
    (manifest, texts)
}

/// The rows of `folder` with the text each one measured, and the TOML files that could not be read.
fn rows(folder: &RoleFolder) -> (Vec<(LoadedPart, Option<String>)>, Vec<String>) {
    let body = folder.agent.body.clone();
    let mut layers = vec![(
        LoadedPart::new(
            "agent.md",
            agent_source(folder),
            body.len(),
            LoadedMode::Required,
        ),
        Some(body),
    )];
    let mut diagnostics = Vec::new();
    for file in ROLE_FILES.iter().filter(|file| **file != "agent.md") {
        match toml_text(folder, file) {
            Ok(Some((source, text))) => layers.push((
                LoadedPart::new(*file, source, text.len(), LoadedMode::Optional),
                Some(text),
            )),
            Ok(None) => {}
            Err(error) => diagnostics.push(error),
        }
    }
    (layers, diagnostics)
}

/// `kernel=<tier> source=<file>`, as the header line prints it. A tier no file set is the built-in
/// default, so its source says so rather than naming a file that is silent.
fn kernel(folder: &RoleFolder) -> String {
    let source = match folder.sources.field_path("kernel") {
        Some(path) => path.display().to_string(),
        None => "built-in".to_owned(),
    };
    format!(
        "{} source={source}",
        folder
            .spec
            .kernel
            .map_or_else(|| "-".to_owned(), |tier| format!("{tier:?}").to_lowercase())
    )
}

/// The row source for the seat body: the file the folder names, else the flat `agents/<name>.md`
/// file the role was read from, else the role folder's `agent.md`.
fn agent_source(folder: &RoleFolder) -> String {
    if let Some(path) = folder.sources.path("agent.md") {
        return path.display().to_string();
    }
    if !folder.dir.is_dir() {
        return folder.dir.display().to_string();
    }
    folder.dir.join("agent.md").display().to_string()
}

/// The text of one TOML layer and the row source that names it, or `None` when the folder does not
/// supply it. An empty layer adds no row.
fn toml_text(folder: &RoleFolder, file: &str) -> Result<Option<(String, String)>, String> {
    let Some(path) = folder.sources.path(file) else {
        return Ok(None);
    };
    let text =
        fs::read_to_string(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    Ok((!text.is_empty()).then(|| (path.display().to_string(), text)))
}
