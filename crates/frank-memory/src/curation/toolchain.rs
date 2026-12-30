//! Lifted from earlier Frank `crates/frank_curation/src/toolchain.rs` @ b134a9536.
//! The donor's fixed probe order is replaced by the caller's order; `ALL` is only the full set.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolchain {
    Rust,
    Node,
    Python,
    Go,
    Make,
}

impl Toolchain {
    pub const ALL: [Toolchain; 5] = [
        Toolchain::Rust,
        Toolchain::Node,
        Toolchain::Python,
        Toolchain::Go,
        Toolchain::Make,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Node => "node",
            Self::Python => "python",
            Self::Go => "go",
            Self::Make => "make",
        }
    }

    pub fn from_name(name: &str) -> Option<Toolchain> {
        Self::ALL
            .into_iter()
            .find(|toolchain| toolchain.as_str() == name)
    }

    /// The file whose presence at a source root is evidence of this toolchain.
    pub fn marker(self) -> &'static str {
        match self {
            Self::Rust => "Cargo.toml",
            Self::Node => "package.json",
            Self::Python => "pyproject.toml",
            Self::Go => "go.mod",
            Self::Make => "Makefile",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainProbe {
    pub toolchain: Toolchain,
    pub evidence: PathBuf,
}

/// Maps configured toolchain names to toolchains, refusing the first unknown name.
pub fn order_from_names(names: &[String]) -> Result<Vec<Toolchain>, String> {
    names
        .iter()
        .map(|name| Toolchain::from_name(name).ok_or_else(|| name.clone()))
        .collect()
}

/// Reports each toolchain in `order` whose marker file exists at `source`.
pub fn probe_source(source: &Path, order: &[Toolchain]) -> Vec<ToolchainProbe> {
    order
        .iter()
        .filter_map(|&toolchain| {
            let evidence = source.join(toolchain.marker());
            evidence.is_file().then_some(ToolchainProbe {
                toolchain,
                evidence,
            })
        })
        .collect()
}
