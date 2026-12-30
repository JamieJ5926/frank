//! Lifted from earlier Frank `crates/frank_curation/src/registry.rs` @ b134a9536.
//! Directory and file names come from the caller's `Layout`; the donor's fixed
//! `profiles`/`skills`/`mcp.json` names are only its defaults.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryKind {
    ProfileRoot,
    ProfileLayer,
    SkillManifest,
    McpServer,
}

impl RegistryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProfileRoot => "profile-root",
            Self::ProfileLayer => "profile-layer",
            Self::SkillManifest => "skill-manifest",
            Self::McpServer => "mcp-server",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerDir {
    System,
    Role,
    Subrole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRef {
    pub kind: RegistryKind,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub profiles_dir: String,
    pub skills_dir: String,
    pub mcp_file: String,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            profiles_dir: "profiles".to_owned(),
            skills_dir: "skills".to_owned(),
            mcp_file: "mcp.json".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedEscape {
    pub entry: String,
    pub expected: PathBuf,
}

/// `<source>/<layout.profiles_dir>`
pub fn system_root(source: &Path, layout: &Layout) -> PathBuf {
    source.join(&layout.profiles_dir)
}

/// Finds registry artifacts in their defined kind and lexical path order.
pub fn discover(source: &Path, layout: &Layout) -> Vec<RegistryRef> {
    let mut found = Vec::new();
    let root = system_root(source, layout);

    if root.is_dir() {
        found.push(RegistryRef {
            kind: RegistryKind::ProfileRoot,
            path: root.clone(),
        });
    }

    for (dir, parent) in [(LayerDir::Role, "roles"), (LayerDir::Subrole, "subroles")] {
        found.extend(
            layer_candidates(&root, dir)
                .into_iter()
                .map(|stem| RegistryRef {
                    kind: RegistryKind::ProfileLayer,
                    path: root.join(parent).join(stem),
                }),
        );
    }

    let skills = source.join(&layout.skills_dir);
    let mut manifests = fs::read_dir(skills)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path().join("SKILL.md");
            path.is_file().then_some(path)
        })
        .collect::<Vec<_>>();
    manifests.sort();
    found.extend(manifests.into_iter().map(|path| RegistryRef {
        kind: RegistryKind::SkillManifest,
        path,
    }));

    let mcp = source.join(&layout.mcp_file);
    if mcp.is_file() {
        found.push(RegistryRef {
            kind: RegistryKind::McpServer,
            path: mcp,
        });
    }
    found
}

/// Layer stems that resolve under `root` for `dir`, sorted and deduped.
pub fn layer_candidates(root: &Path, dir: LayerDir) -> Vec<String> {
    let mut stems = BTreeSet::new();
    match dir {
        LayerDir::System => {
            let instructions = root.join("system").join("instructions");
            if let Ok(entries) = fs::read_dir(instructions) {
                for entry in entries.filter_map(Result::ok) {
                    let path = entry.path();
                    if path.extension().is_some_and(|ext| ext == "md")
                        && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                    {
                        stems.insert(stem.to_owned());
                    }
                }
            }
        }
        LayerDir::Role => collect_layer_dirs(root.join("roles"), &mut stems),
        LayerDir::Subrole => collect_layer_dirs(root.join("subroles"), &mut stems),
    }
    stems.into_iter().collect()
}

fn collect_layer_dirs(parent: PathBuf, stems: &mut BTreeSet<String>) {
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let Some(stem) = name.to_str() else { continue };
            let candidate = entry.path().join("instructions").join(format!("{stem}.md"));
            if candidate.is_file() {
                stems.insert(stem.to_owned());
            }
        }
    }
}

/// Builds the conventional instruction file path for a layer.
pub fn layer_file(root: &Path, layer: &str, stem: &str) -> PathBuf {
    match layer {
        "system" => root
            .join("system")
            .join("instructions")
            .join(format!("{stem}.md")),
        "role" => root
            .join("roles")
            .join(stem)
            .join("instructions")
            .join(format!("{stem}.md")),
        _ => root
            .join("subroles")
            .join(stem)
            .join("instructions")
            .join(format!("{stem}.md")),
    }
}

/// Resolves shared entries while refusing absolute or lexically escaping paths.
pub fn shared_entries(root: &Path, entries: &[String]) -> Result<Vec<PathBuf>, SharedEscape> {
    let shared = root.join("shared");
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = Path::new(entry);
        let mut depth = 0usize;
        let escapes = path.is_absolute()
            || path.components().any(|component| match component {
                Component::CurDir => false,
                Component::ParentDir => {
                    if depth == 0 {
                        true
                    } else {
                        depth -= 1;
                        false
                    }
                }
                Component::Normal(_) => {
                    depth += 1;
                    false
                }
                Component::RootDir | Component::Prefix(_) => true,
            });
        if escapes {
            return Err(SharedEscape {
                entry: entry.clone(),
                expected: shared,
            });
        }
        resolved.push(shared.join(path));
    }
    Ok(resolved)
}
