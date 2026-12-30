//! Dynamic agentic environment curation for one source tree. Lifted from
//! `earlier Frank/crates/frank_curation/src/lib.rs` (b134a9536). The profiles root,
//! layout and toolchain order arrive through `CurationOptions`; registry discovery,
//! toolchain probing, search and reports live in the sibling modules.

pub mod find;
pub mod registry;
pub mod report;
pub mod toolchain;

use std::path::{Path, PathBuf};

pub use find::{
    ArtifactClass, Citation, Finding, SearchReport, SearchRequest, SearchRoots, Verdict,
};
pub use registry::{LayerDir, Layout, RegistryKind, RegistryRef};
pub use toolchain::{Toolchain, ToolchainProbe};

/// Caller-named environment selection, before the tree fills the gaps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurationRequest {
    pub system: Option<String>,
    pub role: Option<String>,
    pub subrole: Option<String>,
    pub system_shared: Vec<String>,
    pub role_shared: Vec<String>,
    pub subrole_shared: Vec<String>,
}

/// The selection a curation run resolves, and the root it resolves under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub root: PathBuf,
    pub system_enabled: bool,
    pub system: String,
    pub role: Option<String>,
    pub subrole: Option<String>,
    pub system_shared: Vec<String>,
    pub role_shared: Vec<String>,
    pub subrole_shared: Vec<String>,
}

/// Why a discovered environment cannot be used as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    MissingLayer {
        layer: &'static str,
        expected: PathBuf,
    },
    AmbiguousLayer {
        layer: &'static str,
        candidates: Vec<String>,
    },
    UncontainedShared {
        entry: String,
        expected: PathBuf,
    },
    UnknownToolchain {
        name: String,
    },
}

impl Refusal {
    pub fn message(&self) -> String {
        match self {
            Self::MissingLayer { layer, expected } => {
                format!("missing {layer} layer: expected {}", expected.display())
            }
            Self::AmbiguousLayer { layer, candidates } => {
                format!("ambiguous {layer} layer: {}", candidates.join(", "))
            }
            Self::UncontainedShared { entry, expected } => {
                format!(
                    "shared entry escapes: {entry} (expected {})",
                    expected.display()
                )
            }
            Self::UnknownToolchain { name } => format!("unknown toolchain: {name}"),
        }
    }
}

/// The curated environment for one source tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurationPlan {
    pub source: PathBuf,
    pub selection: Selection,
    pub toolchains: Vec<ToolchainProbe>,
    pub registries: Vec<RegistryRef>,
    pub refusals: Vec<Refusal>,
}

impl CurationPlan {
    /// True when no refusal was recorded: the environment is verified usable.
    pub fn is_verified(&self) -> bool {
        self.refusals.is_empty()
    }
}

/// Run-wide inputs that come from settings at the call site, not from the tree.
#[derive(Debug, Clone, Copy)]
pub struct CurationOptions<'a> {
    pub layout: &'a Layout,
    pub toolchain_order: &'a [String],
}

/// Curate `source` with the profiles root named by `options.layout`.
pub fn curate(
    source: &Path,
    options: &CurationOptions<'_>,
    request: &CurationRequest,
) -> CurationPlan {
    let profiles_root = registry::system_root(source, options.layout);
    curate_with_profiles_root(source, &profiles_root, options, request)
}

/// Curate `source` while resolving profile layers under an explicit root.
/// Registries and toolchains are still discovered relative to `source`.
pub fn curate_with_profiles_root(
    source: &Path,
    profiles_root: &Path,
    options: &CurationOptions<'_>,
    request: &CurationRequest,
) -> CurationPlan {
    let root = profiles_root.to_path_buf();
    let mut refusals = Vec::new();
    let order = resolve_toolchain_order(options.toolchain_order, &mut refusals);
    let toolchains = toolchain::probe_source(source, &order);
    let registries = registry::discover(source, options.layout);

    let (system_enabled, system) = match &request.system {
        Some(name) => {
            let expected = registry::layer_file(&root, "system", name);
            if !expected.is_file() {
                refusals.push(Refusal::MissingLayer {
                    layer: "system",
                    expected,
                });
            }
            (true, name.clone())
        }
        None => {
            let expected = registry::layer_file(&root, "system", "default");
            if expected.is_file() {
                (true, "default".to_owned())
            } else {
                (false, String::new())
            }
        }
    };

    let role = resolve_layer(
        &root,
        "role",
        LayerDir::Role,
        request.role.as_deref(),
        &mut refusals,
    );
    let subrole = resolve_layer(
        &root,
        "subrole",
        LayerDir::Subrole,
        request.subrole.as_deref(),
        &mut refusals,
    );

    for entries in [
        &request.system_shared,
        &request.role_shared,
        &request.subrole_shared,
    ] {
        if let Err(registry::SharedEscape { entry, expected }) =
            registry::shared_entries(&root, entries)
        {
            refusals.push(Refusal::UncontainedShared { entry, expected });
        }
    }

    CurationPlan {
        source: source.to_path_buf(),
        selection: Selection {
            root,
            system_enabled,
            system,
            role,
            subrole,
            system_shared: request.system_shared.clone(),
            role_shared: request.role_shared.clone(),
            subrole_shared: request.subrole_shared.clone(),
        },
        toolchains,
        registries,
        refusals,
    }
}

/// An unknown name is refused one entry at a time. The probe then runs in
/// `Toolchain::ALL` order so the tree still prints.
fn resolve_toolchain_order(names: &[String], refusals: &mut Vec<Refusal>) -> Vec<Toolchain> {
    match toolchain::order_from_names(names) {
        Ok(order) => order,
        Err(_) => {
            for name in names {
                if Toolchain::from_name(name).is_none() {
                    refusals.push(Refusal::UnknownToolchain { name: name.clone() });
                }
            }
            Toolchain::ALL.to_vec()
        }
    }
}

fn resolve_layer(
    root: &Path,
    layer: &'static str,
    dir: LayerDir,
    requested: Option<&str>,
    refusals: &mut Vec<Refusal>,
) -> Option<String> {
    if let Some(name) = requested {
        let expected = registry::layer_file(root, layer, name);
        if !expected.is_file() {
            refusals.push(Refusal::MissingLayer { layer, expected });
        }
        return Some(name.to_owned());
    }

    let candidates = registry::layer_candidates(root, dir)
        .into_iter()
        .filter(|stem| registry::layer_file(root, layer, stem).is_file())
        .collect::<Vec<_>>();
    match candidates.len() {
        0 => None,
        1 => candidates.into_iter().next(),
        _ => {
            refusals.push(Refusal::AmbiguousLayer { layer, candidates });
            None
        }
    }
}

/// The text `frank curation` prints for a plan. Every line ends in a newline.
pub fn tree(plan: &CurationPlan) -> String {
    let sel = &plan.selection;
    let mut out = String::new();
    out.push_str(&format!("source: {}\n", plan.source.display()));
    out.push_str(&format!("profiles root: {}\n", sel.root.display()));
    let system = if sel.system_enabled {
        sel.system.as_str()
    } else {
        "off"
    };
    out.push_str(&format!("system: {system}\n"));
    out.push_str(&format!(
        "role: {}\n",
        sel.role.as_deref().unwrap_or("none")
    ));
    out.push_str(&format!(
        "subrole: {}\n",
        sel.subrole.as_deref().unwrap_or("none")
    ));
    let shared = sel
        .system_shared
        .iter()
        .chain(&sel.role_shared)
        .chain(&sel.subrole_shared)
        .map(String::as_str)
        .collect::<Vec<_>>();
    let shared_line = if shared.is_empty() {
        "none".to_owned()
    } else {
        shared.join(", ")
    };
    out.push_str(&format!("shared: {shared_line}\n"));

    out.push_str("toolchains:\n");
    if plan.toolchains.is_empty() {
        out.push_str("  none\n");
    }
    for probe in &plan.toolchains {
        out.push_str(&format!(
            "  {} ({})\n",
            probe.toolchain.as_str(),
            probe.evidence.display()
        ));
    }

    out.push_str("registries:\n");
    if plan.registries.is_empty() {
        out.push_str("  none\n");
    }
    for registry in &plan.registries {
        out.push_str(&format!(
            "  {} {}\n",
            registry.kind.as_str(),
            registry.path.display()
        ));
    }

    if !plan.refusals.is_empty() {
        out.push_str("refusals:\n");
        for refusal in &plan.refusals {
            out.push_str(&format!("  {}\n", refusal.message()));
        }
    }
    out
}
