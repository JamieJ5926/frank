//! The loaded manifest of a role: one row per file the role supplies, with its exact token count.
//! `frank role show --loaded` and the daemon's panel feed both build it through
//! [`manifest`], so the numbers match by construction for every role, `root` included.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::prompt;
use crate::runtime::setup::Setup;
use crate::shared::Shared;
use anyhow::Result;
use frank_fmt::tokens::{TokenCache, path_stamp};
use frank_loader::RoleRoots;
use frank_types::loader::LoadedManifest;

use crate::loaded_root::root_manifest;

/// What a manifest is built from: the role roots and agent directory every role reads, and, for
/// the `root` seat, the `Setup` its prompt blocks come from.
pub struct Host {
    roots: RoleRoots,
    agent_dir: PathBuf,
    setup: Arc<Setup>,
    shared: RefCell<Option<Arc<Shared>>>,
}

impl Host {
    /// A host for every role including `root`. The root manifest builds its `Shared` from the
    /// setup the first time it is asked for.
    pub fn new(setup: Arc<Setup>) -> Self {
        Self {
            roots: setup.role_roots(),
            agent_dir: setup.agent_dir.clone(),
            setup,
            shared: RefCell::new(None),
        }
    }

    /// The merged settings of the setup this host was built from: the copy the daemon's lane runtime
    /// opens its hub from, so a reader of the hub's settings sees the same values the hub uses.
    pub fn settings(&self) -> &frank_settings::Settings {
        &self.setup.loaded.settings
    }

    /// The `Shared` the root prompt is built from, reloaded from its files when one exists, so a
    /// settings or skills edit since the last build reaches the next one.
    fn shared(&self, setup: &Arc<Setup>) -> Result<Arc<Shared>> {
        if let Some(shared) = self.shared.borrow().as_ref() {
            shared.reload();
            return Ok(Arc::clone(shared));
        }
        let shared = Arc::new(Shared::load(Arc::clone(setup))?);
        *self.shared.borrow_mut() = Some(Arc::clone(&shared));
        Ok(shared)
    }

    fn skill_files(&self) -> Vec<PathBuf> {
        self.shared
            .borrow()
            .as_ref()
            .map_or_else(Vec::new, |shared| {
                shared
                    .generation()
                    .skills
                    .iter()
                    .map(|skill| skill.file_path.clone())
                    .collect()
            })
    }

    fn generation_id(&self) -> u64 {
        self.shared
            .borrow()
            .as_ref()
            .map_or(0, |shared| shared.generation().id)
    }
}

impl std::fmt::Debug for Host {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Host")
            .field("roots", &self.roots)
            .field("agent_dir", &self.agent_dir)
            .finish_non_exhaustive()
    }
}

/// The loaded manifest of role `name`, the one function every surface calls. A name with no role
/// folder gives an empty manifest whose diagnostics are `unknown_role_problems`. `root` is the
/// prompt blocks the root seat loads, as `frank prompt dump` prints them.
pub fn manifest(host: &Host, name: &str) -> LoadedManifest {
    if name == "root" {
        return root_of(host);
    }
    role_manifest(&host.roots, &host.agent_dir, name)
}

fn root_of(host: &Host) -> LoadedManifest {
    let setup = &host.setup;
    let mut problems = Vec::new();
    let folders = frank_loader::scan(&host.roots, &mut problems);
    // The nearest entry named `root` decides, and a skipped one hides the farther folders, as `Seats::load` does.
    let nearest = folders.iter().rev().find(|entry| match entry {
        Ok(folder) => folder.name == "root",
        Err(skipped) => skipped.name == "root",
    });
    let kernel = match nearest {
        Some(Ok(folder)) => Some(folder),
        Some(Err(skipped)) => return diagnosed(skipped.reason.clone()),
        None => None,
    };
    let built = host
        .shared(setup)
        .and_then(|shared| root_manifest(&shared.generation().setup, &shared, kernel));
    match built {
        Ok(mut manifest) => {
            manifest.recount_totals();
            manifest
        }
        Err(error) => diagnosed(format!("{error:#}")),
    }
}

fn diagnosed(problem: String) -> LoadedManifest {
    let mut manifest = LoadedManifest::new("-", Vec::new());
    manifest.diagnostics.push(problem);
    manifest
}

/// Fills every part's token count from the file cache under `agent_dir` and saves what it counted.
///
/// `texts[i]` is the text behind `manifest.parts[i]`, from `frank_loader::manifest::role`. A part
/// that already has a count keeps it, and a part with no text keeps `None`. A part whose source is
/// a file is keyed by that path and its stamp. Any other part, such as a shipped role's row, is
/// keyed by its label with a zero modification time and the text's length.
fn fill_tokens(
    agent_dir: &Path,
    manifest: &mut LoadedManifest,
    texts: &[Option<String>],
) -> Result<()> {
    let mut cache = TokenCache::load(agent_dir);
    for (part, text) in manifest.parts.iter_mut().zip(texts) {
        let Some(text) = text else { continue };
        if part.tokens.is_some() {
            continue;
        }
        let path = Path::new(&part.source);
        part.tokens = Some(if path.is_file() {
            let (modified, len) = path_stamp(path)?;
            cache.count_text(&part.source, modified, len, text)
        } else {
            cache.count_text(&part.source, 0, part.bytes as u64, text)
        });
    }
    cache.save()?;
    manifest.recount_totals();
    Ok(())
}

/// The diagnostics for a name that resolves to no role: the directory named `name` when it exists
/// without an `agent.md`, then the unknown-role line.
///
/// The loader skips such a directory without a word, because a folder with no seat body is not a
/// role, so the diagnostic names the likely cause of an unknown name instead of a bare "unknown
/// role".
pub fn unknown_role_problems(roots: &RoleRoots, name: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(dir) = missing_agent_dir(roots, name) {
        problems.push(format!("{}: missing agent.md", dir.display()));
    }
    problems.push(format!("unknown role: {name}"));
    problems.push(frank_loader::seed::INIT_HINT.to_owned());
    problems
}

fn missing_agent_dir(roots: &RoleRoots, name: &str) -> Option<PathBuf> {
    roots
        .project
        .iter()
        .chain(std::iter::once(&roots.agent_dir))
        .map(|base| base.join(&roots.roles).join(name))
        .find(|dir| dir.is_dir() && !dir.join("agent.md").is_file())
}

/// The loaded manifest of the non-root role `name`, with its token counts filled.
fn role_manifest(roots: &RoleRoots, agent_dir: &Path, name: &str) -> LoadedManifest {
    let mut problems = Vec::new();
    let folders = frank_loader::scan(roots, &mut problems);
    // The nearest entry named `name` decides, and a skipped one hides the farther folders, as `Seats::load` does.
    let nearest = folders.iter().rev().find(|entry| match entry {
        Ok(folder) => folder.name == name,
        Err(skipped) => skipped.name == name,
    });
    let folder = match nearest {
        Some(Ok(folder)) => folder,
        Some(Err(skipped)) => return diagnosed(skipped.reason.clone()),
        None => {
            let mut manifest = LoadedManifest::new("-", Vec::new());
            manifest.diagnostics = unknown_role_problems(roots, name);
            return manifest;
        }
    };
    let (mut manifest, texts) = frank_loader::manifest::role(folder);
    if let Err(error) = fill_tokens(agent_dir, &mut manifest, &texts) {
        for part in &mut manifest.parts {
            part.tokens = None;
        }
        manifest.recount_totals();
        manifest.diagnostics.push(format!("{error:#}"));
    }
    manifest
}

/// The stat of every file a role's manifest reads, in a fixed order: for each base, the role's
/// folder files, its flat agent file named after the role and the flat directory itself, then the
/// file each built part names as its source. A flat agent file takes its role name from its
/// frontmatter, so the part sources and the directory stamp are what see an edit or a new file under
/// another filename. `None` marks a file that does not exist. The `root` seat adds the files its
/// prompt reads: the override files, both settings files, the skills directories and every skill
/// file, the context files, and the generation it was built from.
type Fingerprint = Vec<Option<(u64, u64)>>;

fn fingerprint(host: &Host, name: &str, sources: &[PathBuf]) -> Fingerprint {
    let roots = &host.roots;
    let mut stamps: Fingerprint = roots
        .project
        .iter()
        .chain(std::iter::once(&roots.agent_dir))
        .flat_map(|base| {
            let role_dir = base.join(&roots.roles).join(name);
            let flat_dir = base.join(&roots.agents);
            frank_loader::ROLE_FILES
                .iter()
                .map(move |file| role_dir.join(file))
                .chain([flat_dir.join(format!("{name}.md")), flat_dir])
        })
        .chain(sources.iter().cloned())
        .map(|path| path_stamp(&path).ok())
        .collect();
    if name == "root" {
        let setup = &host.setup;
        let bases = setup
            .project_config()
            .into_iter()
            .chain(std::iter::once(setup.agent_dir.clone()));
        let root_dir = |dir: &Path| dir.join(&host.roots.roles).join(frank_tool_api::ROOT_ROLE);
        let overrides = bases.flat_map(|dir| {
            let seat = root_dir(&dir);
            [
                seat.join(prompt::ROOT_SYSTEM_FILE),
                seat.join(prompt::ROOT_APPEND_FILE),
                dir.join(prompt::SYSTEM_FILE),
                dir.join(prompt::APPEND_FILE),
                dir.join(frank_settings::FILE),
                dir.join(&setup.app.skills.dir_name),
            ]
        });
        let context = setup.context_files().into_iter().map(|file| file.path);
        stamps.extend(
            overrides
                .chain(context)
                .chain(host.skill_files())
                .map(|path| path_stamp(&path).ok()),
        );
        stamps.push(Some((host.generation_id(), 0)));
    }
    stamps
}

fn part_sources(manifest: &LoadedManifest) -> Vec<PathBuf> {
    manifest
        .parts
        .iter()
        .map(|part| PathBuf::from(&part.source))
        .filter(|path| path.is_file())
        .collect()
}

/// Loaded manifests memoized per role name. A role's manifest is
/// rebuilt only when a file it reads changes its stamp, so a publish of an unchanged role counts
/// no tokens. A manifest whose token fill failed, or a root manifest that failed to build, is not
/// kept, so the next call tries again.
#[derive(Debug, Default)]
pub struct LoadedCache {
    entries: HashMap<String, (Fingerprint, LoadedManifest)>,
    recounts: usize,
}

impl LoadedCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&mut self, host: &Host, name: &str) -> LoadedManifest {
        if let Some((held, manifest)) = self.entries.get(name)
            && *held == fingerprint(host, name, &part_sources(manifest))
        {
            return manifest.clone();
        }
        let manifest = manifest(host, name);
        self.recounts += 1;
        let counted = manifest.parts.iter().all(|part| part.tokens.is_some());
        let built = name != "root" || !manifest.parts.is_empty();
        if counted && built {
            let stamps = fingerprint(host, name, &part_sources(&manifest));
            self.entries
                .insert(name.to_owned(), (stamps, manifest.clone()));
        }
        manifest
    }

    /// How many times the manifest was built, that is how many times a count ran.
    pub fn recounts(&self) -> usize {
        self.recounts
    }
}
