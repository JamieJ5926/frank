//! The loaded manifest: what a role or the root seat actually loaded, part by part.
//!
//! The CLI (`frank role show <name> --loaded`), the daemon feed and the side panel all show the
//! same rows, so the rows are one wire type and each surface only decides how to draw them. A
//! token count the harness has not measured is absent, never zero: the loader builds the manifest
//! without a tokenizer and the caller that owns one fills `tokens` in.

use serde::{Deserialize, Serialize};

/// Whether a part had to be there for the role to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoadedMode {
    /// The role cannot run without it.
    Required,
    /// It loads when present and its absence is not a problem.
    Optional,
}

impl LoadedMode {
    /// The column text, as the CLI prints it.
    pub fn as_str(self) -> &'static str {
        match self {
            LoadedMode::Required => "required",
            LoadedMode::Optional => "optional",
        }
    }
}

/// One part of a loaded manifest: a role file, a prompt section or a supplied block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedPart {
    /// The part's name, such as `agent.md`, `skills` or `role.toml`.
    pub name: String,
    /// The file or asset that supplied it, as a path or an asset label.
    pub source: String,
    /// Bytes of the text the part contributes.
    pub bytes: usize,
    /// What the part had to be.
    pub mode: LoadedMode,
    /// Exact token count, absent until a caller that owns a tokenizer fills it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<usize>,
}

impl LoadedPart {
    /// A part whose text the caller has measured only by its byte length.
    pub fn new(
        name: impl Into<String>,
        source: impl Into<String>,
        bytes: usize,
        mode: LoadedMode,
    ) -> Self {
        LoadedPart {
            name: name.into(),
            source: source.into(),
            bytes,
            mode,
            tokens: None,
        }
    }
}

/// The byte and token totals of a manifest. Tokens are absent until every part has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedTotals {
    /// Summed bytes of every part.
    pub bytes: usize,
    /// Summed tokens of every part, absent unless every part carries a count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<usize>,
}

/// Everything one seat loaded: the kernel tier it resolved, every part, its totals, and any load
/// problem that did not stop it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedManifest {
    /// The resolved kernel tier and where it came from, as `tier source=<file>`.
    pub kernel: String,
    /// Every part, in the order the model reads them.
    pub parts: Vec<LoadedPart>,
    /// The sums over `parts`.
    pub totals: LoadedTotals,
    /// Problems that did not stop the load, one sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

impl LoadedManifest {
    /// A manifest of `parts` under `kernel`, with totals summed and tokens absent.
    pub fn new(kernel: impl Into<String>, parts: Vec<LoadedPart>) -> Self {
        let mut manifest = LoadedManifest {
            kernel: kernel.into(),
            parts,
            totals: LoadedTotals::default(),
            diagnostics: Vec::new(),
        };
        manifest.recount_totals();
        manifest
    }

    /// Re-sums the totals from the parts. Token totals exist only when every part has a count.
    pub fn recount_totals(&mut self) {
        self.totals.bytes = self.parts.iter().map(|part| part.bytes).sum();
        self.totals.tokens = self
            .parts
            .iter()
            .map(|part| part.tokens)
            .collect::<Option<Vec<usize>>>()
            .map(|tokens| tokens.into_iter().sum());
    }
}
