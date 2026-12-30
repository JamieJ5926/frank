//! Profiles: the base instruction set every launch loads, and the named profile folder
//! (`profiles/<name>/`) that adds its own models, instructions, playbooks and skills on top.
//!
//! Root resolution and the switch-by-name path are lifted from old Frank's
//! `frank_agent/src/profile.rs` (earlier Frank b134a9536) and
//! `frank_chat/src/profile_live.rs`. The folder and `profile.toml` shapes are new: no donor has
//! one, so they follow the layout in a role-design note.
//!
//! Two roots, nearest first. The agent directory wins over the seed directory (`frank init` copies
//! the shipped seed into the agent directory), and a name in either replaces the same name in the
//! other. The base instruction set loads for every profile, because a profile adds to it and never
//! replaces it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::playbook_header::{self, Playbook};

/// Directory under the agent directory that holds `base/` and `profiles/`.
pub const PROFILES_DIR: &str = "profiles";
/// The always-loaded instruction set, a sibling of `profiles/`.
pub const BASE_DIR: &str = "base";
/// The shipped factory folder under `profiles/`: its `playbooks/` sit above the shipped base's when
/// `factory.enabled` is set, and read from the seed so a copy in the agent directory never goes stale.
pub const FACTORY_DIR: &str = "factory";
/// The model rows file inside one profile folder.
pub const PROFILE_FILE: &str = "profile.toml";
pub const INSTRUCTIONS_DIR: &str = "instructions";
pub const PLAYBOOKS_DIR: &str = "playbooks";
pub const SKILLS_DIR: &str = "skills";
/// The shipped profile, and the one `activeProfile` names until someone changes it.
pub const DEFAULT_PROFILE: &str = "default";
/// The profile `--safe` runs.
pub const SAFE_PROFILE: &str = "slim";

/// One profile as a launch uses it, after its `extends` chain is folded: the rows, the settings
/// patches and the folders of every profile in the chain, the profile itself last.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    /// Role folder name to its model rows, first resolvable row wins. A value is a catalog id, a
    /// `provider/id`, or an `@alias` that `modelRoles` resolves.
    pub models: BTreeMap<String, Vec<String>>,
    /// Playbook name to its model rows, read like `models`.
    pub playbooks: BTreeMap<String, Vec<String>>,
    /// The profiles this one resolves through, parents first, the profile itself last.
    pub chain: Vec<String>,
    /// The `[settings]` patches along the chain, in chain order, so a later patch wins.
    pub settings: Vec<SettingsPatch>,
    /// The newest non-empty `canary` along the chain, trimmed. None when no profile in it sets one.
    /// Left out of the serialized profile: `Selected::fingerprint` hashes that form, and a canary is
    /// a promote gate, not profile identity.
    #[serde(skip)]
    pub canary: Option<String>,
    /// The agent directory's folder for this profile, when it has one. Machine-local, so the
    /// fingerprint leaves it out.
    #[serde(skip)]
    pub dir: Option<PathBuf>,
    /// The folders of every profile in the chain, nearest first: the profile's own, then its last
    /// parent's. Machine-local.
    #[serde(skip)]
    pub dirs: Vec<PathBuf>,
}

/// One profile's `[settings]` table: a sparse patch over the settings, carried untyped because the
/// keys are `frank-settings`'s to validate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsPatch {
    /// The profile in the chain that wrote these keys.
    pub profile: String,
    /// The `profile.toml` they came from: a path under the agent directory, or `profiles/<name>/
    /// profile.toml` for a seed row.
    #[serde(skip)]
    pub file: String,
    pub table: toml::Table,
}

/// A model row value as written: one row, or a list tried in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Rows {
    One(String),
    Many(Vec<String>),
}

impl Rows {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(row) => vec![row],
            Self::Many(rows) => rows,
        }
    }
}

/// The rows `profile.toml` carries.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProfileFile {
    #[serde(default)]
    extends: Option<Rows>,
    #[serde(default)]
    models: BTreeMap<String, Rows>,
    #[serde(default)]
    playbooks: BTreeMap<String, Rows>,
    #[serde(default)]
    settings: toml::Table,
    #[serde(default)]
    canary: Option<String>,
}

/// One profile read from its file, before its `extends` are followed.
#[derive(Debug, Clone, Default)]
struct Raw {
    extends: Vec<String>,
    models: BTreeMap<String, Vec<String>>,
    playbooks: BTreeMap<String, Vec<String>>,
    settings: toml::Table,
    canary: Option<String>,
    /// The file the rows came from, a path or `builtin:<relative path>`.
    file: String,
    dir: Option<PathBuf>,
}

/// Why a profile did not load. Each variant names the profile or file it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    Parse {
        file: String,
        message: String,
    },
    NoFile {
        name: String,
        dir: PathBuf,
    },
    Cycle {
        chain: Vec<String>,
    },
    MissingParent {
        child: String,
        parent: String,
    },
    BrokenParent {
        child: String,
        parent: String,
        cause: Box<LoadError>,
    },
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse { file, message } => write!(f, "{file}: {message}"),
            Self::NoFile { name, dir } => write!(
                f,
                "profile `{name}` has no {PROFILE_FILE} in {}",
                dir.display()
            ),
            Self::Cycle { chain } => write!(
                f,
                "profile `{}` extends itself: {}",
                chain[0],
                chain.join(" -> ")
            ),
            Self::MissingParent { child, parent } => {
                write!(
                    f,
                    "profile `{child}` extends `{parent}`, which does not exist"
                )
            }
            Self::BrokenParent {
                child,
                parent,
                cause,
            } => write!(
                f,
                "profile `{child}` extends `{parent}`, which failed: {cause}"
            ),
        }
    }
}

impl std::error::Error for LoadError {}

impl Raw {
    fn parse(text: &str, file: String, dir: Option<PathBuf>) -> Result<Self, LoadError> {
        let parsed: ProfileFile = toml::from_str(text).map_err(|e| LoadError::Parse {
            file: file.clone(),
            message: e.to_string(),
        })?;
        let rows = |rows: BTreeMap<String, Rows>| {
            rows.into_iter()
                .map(|(key, rows)| (key, rows.into_vec()))
                .collect()
        };
        Ok(Self {
            extends: parsed.extends.map(Rows::into_vec).unwrap_or_default(),
            models: rows(parsed.models),
            playbooks: rows(parsed.playbooks),
            settings: parsed.settings,
            canary: parsed.canary,
            file,
            dir,
        })
    }
}

/// One instruction document: a shipped or user `.md` under an `instructions/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    /// File stem, the name the nearest directory replaces by.
    pub name: String,
    pub text: String,
    /// Where the text came from: its path under the agent directory, or its path under the seed
    /// directory. No absolute path is here, so the same instruction text fingerprints the same on
    /// every machine and a copied session keeps its snapshot.
    pub source: String,
}

/// Every profile the agent directory and the seed offer, plus the base instruction set.
/// `agent_dir` and `root` are `None` for [`Profiles::seed`].
#[derive(Debug, Clone, Default)]
pub struct Profiles {
    agent_dir: Option<PathBuf>,
    root: Option<PathBuf>,
    seed: PathBuf,
    base: Vec<Instruction>,
    /// Each profile that loaded, its `extends` chain folded.
    named: BTreeMap<String, Profile>,
    /// Why a name did not load, so a select reports its problem once and never invents a second
    /// one.
    reported: BTreeMap<String, LoadError>,
    /// Problems no one profile name owns: an unreadable profiles root, an unreadable base or seed
    /// instruction file. Every select reports them, since the base set loads for every profile.
    file_problems: Vec<String>,
}

/// One profile resolved for a session: its rows, its merged instruction set, and the directories
/// its skills and playbooks come from, nearest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Selected {
    pub name: String,
    pub profile: Profile,
    pub instructions: Vec<Instruction>,
    /// The profile chain's `skills/` folders, nearest first. The seed's `base/skills` is not here:
    /// the caller reads it last, so a user's skill of the same name wins.
    #[serde(skip)]
    pub skill_dirs: Vec<PathBuf>,
    /// The profile chain's `playbooks/` folders, the agent directory's, the seed's factory folder
    /// when the factory is enabled, and the seed's, nearest
    /// first.
    #[serde(skip)]
    pub playbook_dirs: Vec<PathBuf>,
    #[serde(skip)]
    pub diagnostics: Vec<String>,
}

impl Profile {
    /// The seed's playbook folders along the chain, own first, then `base`: each link's
    /// `profiles/<link>/playbooks`, then `profiles/base/playbooks`.
    pub fn seed_playbook_dirs(&self, seed: &Path) -> Vec<PathBuf> {
        let profiles = seed.join(PROFILES_DIR);
        self.chain
            .iter()
            .rev()
            .map(|link| profiles.join(link).join(PLAYBOOKS_DIR))
            .chain([profiles.join(BASE_DIR).join(PLAYBOOKS_DIR)])
            .collect()
    }
}

impl Selected {
    /// Lowercase hex sha256 of the canonical JSON of this selection: the name, the chain, the model
    /// and playbook rows, the settings patches and the instruction set. Directories and
    /// diagnostics are machine-local and stay out, so the same profile content fingerprints the
    /// same on every launch.
    pub fn fingerprint(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        Sha256::digest(&json)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The playbook `name`, from the nearest playbook folder that has it.
    pub fn playbook(&self, name: &str, diagnostics: &mut Vec<String>) -> Option<Playbook> {
        playbook_header::find(&self.playbook_dirs, name, diagnostics)
    }

    /// Every playbook by name, the nearest folder's first.
    pub fn playbooks(&self, diagnostics: &mut Vec<String>) -> BTreeMap<String, Playbook> {
        playbook_header::load(&self.playbook_dirs, diagnostics)
    }
}

impl Profiles {
    /// Read the base instructions and every profile row from `agent_dir`, and from `seed` where the
    /// agent directory has no profile of that name.
    pub fn load(agent_dir: &Path, seed: &Path) -> Self {
        let root = agent_dir.join(PROFILES_DIR);
        let mut file_problems = Vec::new();
        let (mut raw, mut reported) = seed_profiles(seed, &mut file_problems);
        for (name, read) in read_profiles(&root, &mut file_problems) {
            match read {
                Ok(held) => {
                    reported.remove(&name);
                    raw.insert(name, held);
                }
                Err(error) => {
                    reported.insert(name, error);
                }
            }
        }
        let base = base_instructions(Some(agent_dir), seed, &mut file_problems);
        Self::folded(
            Some(agent_dir.to_path_buf()),
            Some(root),
            seed.to_path_buf(),
            base,
            &raw,
            reported,
            file_problems,
        )
    }

    /// Only what the seed holds: its base instructions and profiles. It reads no agent-directory
    /// file, so no user file can change what it selects.
    pub fn seed(seed: &Path) -> Self {
        let mut file_problems = Vec::new();
        let (raw, reported) = seed_profiles(seed, &mut file_problems);
        let base = base_instructions(None, seed, &mut file_problems);
        Self::folded(
            None,
            None,
            seed.to_path_buf(),
            base,
            &raw,
            reported,
            file_problems,
        )
    }

    /// Folds every profile in `raw` through its `extends` chain. One that cannot fold is reported
    /// and offered by no list. One that folds through a parent that is reported (a user copy that
    /// failed, with the seed's row still standing) is reported too, naming the child.
    fn folded(
        agent_dir: Option<PathBuf>,
        root: Option<PathBuf>,
        seed: PathBuf,
        base: Vec<Instruction>,
        raw: &BTreeMap<String, Raw>,
        mut reported: BTreeMap<String, LoadError>,
        file_problems: Vec<String>,
    ) -> Self {
        let mut named = BTreeMap::new();
        for name in raw.keys() {
            match resolve(raw, &reported, name) {
                Ok(profile) => {
                    let broken = profile
                        .chain
                        .iter()
                        .find(|link| {
                            link.as_str() != name.as_str() && reported.contains_key(link.as_str())
                        })
                        .map(|parent| (parent.clone(), reported[parent.as_str()].clone()));
                    if let Some((parent, cause)) = broken {
                        reported
                            .entry(name.clone())
                            .or_insert(LoadError::BrokenParent {
                                child: name.clone(),
                                parent,
                                cause: Box::new(cause),
                            });
                    }
                    named.insert(name.clone(), profile);
                }
                Err(error) => {
                    reported.entry(name.clone()).or_insert(error);
                }
            }
        }
        Self {
            agent_dir,
            root,
            seed,
            base,
            named,
            reported,
            file_problems,
        }
    }

    /// The name of every profile that loaded, shipped and user, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.named.keys().map(String::as_str)
    }

    /// Every problem the load reported: the file problems first, then each profile's in name order.
    /// Each line names the file or the profiles involved.
    pub fn problems(&self) -> Vec<String> {
        self.file_problems
            .iter()
            .cloned()
            .chain(self.reported.values().map(ToString::to_string))
            .collect()
    }

    /// Every profile the agent directory and the shipped tree offer, in name order. A folder under
    /// `profiles/` is one profile; adding a profile is adding that folder.
    pub fn all(&self) -> impl Iterator<Item = &Profile> {
        self.named.values()
    }

    /// Why `name` did not load, when it did not.
    pub fn error(&self, name: &str) -> Option<&LoadError> {
        self.reported.get(name)
    }

    /// Resolve `requested` without the factory folder; see [`Self::select_with_factory`].
    pub fn select(&self, requested: &str) -> Selected {
        self.select_with_factory(requested, false)
    }

    /// Resolve `requested`, falling back to [`DEFAULT_PROFILE`] with one diagnostic when it is
    /// not there or did not load. An empty name means the default. `factory` puts the seed's factory
    /// playbook folder above the shipped base's, after the agent directory's own.
    pub fn select_with_factory(&self, requested: &str, factory: bool) -> Selected {
        let name = requested.trim();
        let name = if name.is_empty() {
            DEFAULT_PROFILE
        } else {
            name
        };
        let mut diagnostics = self.file_problems.clone();
        let profile = match self.named.get(name) {
            Some(profile) => {
                diagnostics.extend(self.reported.get(name).map(ToString::to_string));
                profile.clone()
            }
            None if name == DEFAULT_PROFILE => {
                diagnostics.extend(self.reported.get(name).map(ToString::to_string));
                Profile {
                    name: DEFAULT_PROFILE.to_owned(),
                    chain: vec![DEFAULT_PROFILE.to_owned()],
                    ..Profile::default()
                }
            }
            None => {
                diagnostics.push(match self.reported.get(name) {
                    Some(error) => format!("{error}: using `{DEFAULT_PROFILE}`"),
                    None => {
                        let root = self.root.as_ref().unwrap_or(&self.seed).display();
                        format!(
                            "profile `{name}` not found under {root}: using `{DEFAULT_PROFILE}`; {}",
                            crate::seed::INIT_HINT
                        )
                    }
                });
                self.named
                    .get(DEFAULT_PROFILE)
                    .cloned()
                    .unwrap_or_else(|| Profile {
                        name: DEFAULT_PROFILE.to_owned(),
                        chain: vec![DEFAULT_PROFILE.to_owned()],
                        ..Profile::default()
                    })
            }
        };
        if !self.named.contains_key(DEFAULT_PROFILE) {
            let root = self.root.as_ref().unwrap_or(&self.seed).display();
            diagnostics.push(format!(
                "profile `{DEFAULT_PROFILE}` not found under {root}: using an empty profile; {}",
                crate::seed::INIT_HINT
            ));
        }
        let instructions = merge_instructions(
            &self.base,
            &profile,
            self.agent_dir.as_deref(),
            &self.seed,
            &mut diagnostics,
        );
        let skills: Vec<Option<PathBuf>> = profile
            .dirs
            .iter()
            .map(|dir| Some(dir.join(SKILLS_DIR)))
            .collect();
        let mut playbooks: Vec<Option<PathBuf>> = profile
            .dirs
            .iter()
            .map(|dir| Some(dir.join(PLAYBOOKS_DIR)))
            .collect();
        playbooks.push(self.agent_dir.as_ref().map(|dir| dir.join(PLAYBOOKS_DIR)));
        if factory {
            playbooks.push(Some(
                self.seed
                    .join(PROFILES_DIR)
                    .join(FACTORY_DIR)
                    .join(PLAYBOOKS_DIR),
            ));
        }
        playbooks.push(
            self.agent_dir
                .as_ref()
                .map(|dir| dir.join(BASE_DIR).join(PLAYBOOKS_DIR)),
        );
        playbooks.extend(profile.seed_playbook_dirs(&self.seed).into_iter().map(Some));
        let playbook_dirs = existing_dirs(&playbooks);
        Selected {
            name: profile.name.clone(),
            profile,
            instructions,
            skill_dirs: existing_dirs(&skills),
            playbook_dirs,
            diagnostics,
        }
    }
}

fn existing_dirs(candidates: &[Option<PathBuf>]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for candidate in candidates.iter().flatten() {
        if candidate.is_dir() && !dirs.contains(candidate) {
            dirs.push(candidate.clone());
        }
    }
    dirs
}

/// The stat fields `frank-runtime`'s `input_stamp` folds for a file: length, mtime and ctime, each to
/// the nanosecond. ctime is what catches a rewrite that keeps the mtime, which mtime alone misses.
type FileStamp = (u64, i64, i64, i64, i64);

fn file_stamp(file: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(file).ok()?;
    Some((meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()))
}

/// Parsed `profile.toml` files by path, each with the `FileStamp` it was read at. A lane turn loads
/// the profiles on every read, so a file whose stamp has not moved is reused instead of read and parsed
/// again; an edited file moves its stamp and is parsed at the next read. Only files that parsed are
/// kept, so a file that does not parse is reported from a fresh read every time.
static RAW_CACHE: LazyLock<Mutex<BTreeMap<PathBuf, (FileStamp, Raw)>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// The parsed file at `file` when it was read at `stamp`, the stamp it has now.
fn cached_raw(file: &Path, stamp: FileStamp) -> Option<Raw> {
    let cache = RAW_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache
        .get(file)
        .filter(|(cached, _)| *cached == stamp)
        .map(|(_, raw)| raw.clone())
}

fn remember_raw(file: &Path, stamp: FileStamp, raw: Raw) {
    RAW_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(file.to_path_buf(), (stamp, raw));
}

/// Every `profiles/<name>/profile.toml` under `root`, in name order, each as read or as the reason
/// it did not read. A root that exists but cannot be read as a directory is a file problem.
fn read_profiles(
    root: &Path,
    file_problems: &mut Vec<String>,
) -> Vec<(String, Result<Raw, LoadError>)> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            file_problems.push(
                LoadError::Parse {
                    file: root.display().to_string(),
                    message: e.to_string(),
                }
                .to_string(),
            );
            return Vec::new();
        }
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut profiles = Vec::new();
    for dir in dirs {
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let file = dir.join(PROFILE_FILE);
        // The stamp is taken before the read, so a write during the read leaves the entry stale and the next read re-reads it.
        let stamp = file_stamp(&file);
        let read = match stamp.and_then(|stamp| cached_raw(&file, stamp)) {
            Some(raw) => Ok(raw),
            None => match fs::read_to_string(&file) {
                Ok(text) => Raw::parse(&text, file.display().to_string(), Some(dir.clone()))
                    .inspect(|raw| {
                        if let Some(stamp) = stamp {
                            remember_raw(&file, stamp, raw.clone());
                        }
                    }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(LoadError::NoFile {
                    name: name.clone(),
                    dir: dir.clone(),
                }),
                Err(e) => Err(LoadError::Parse {
                    file: file.display().to_string(),
                    message: e.to_string(),
                }),
            },
        };
        profiles.push((name, read));
    }
    profiles
}

/// The seed's `profiles/<name>/profile.toml` rows, and the seed rows that did not parse. A seed row
/// has no folder of its own: its label is relative to the seed, so the same row fingerprints the
/// same on every machine. A folder with no `profile.toml` (`base/`) is not a broken row.
fn seed_profiles(
    seed: &Path,
    file_problems: &mut Vec<String>,
) -> (BTreeMap<String, Raw>, BTreeMap<String, LoadError>) {
    let mut named = BTreeMap::new();
    let mut broken = BTreeMap::new();
    for (name, read) in read_profiles(&seed.join(PROFILES_DIR), file_problems) {
        match read {
            Ok(mut raw) => {
                raw.file = format!("{PROFILES_DIR}/{name}/{PROFILE_FILE}");
                raw.dir = None;
                named.insert(name, raw);
            }
            Err(LoadError::NoFile { .. }) => {}
            Err(error) => {
                broken.insert(name, error);
            }
        }
    }
    (named, broken)
}

/// Follows `extends` from `name` and appends every profile it reaches to `order`, parents before
/// children and each once, so a diamond folds its shared parent first. `path` holds the profiles
/// being followed, which is how a cycle shows.
fn linearize(
    raw: &BTreeMap<String, Raw>,
    reported: &BTreeMap<String, LoadError>,
    name: &str,
    path: &mut Vec<String>,
    order: &mut Vec<String>,
) -> Result<(), LoadError> {
    if order.iter().any(|done| done == name) {
        return Ok(());
    }
    if let Some(start) = path.iter().position(|held| held == name) {
        let mut chain = path[start..].to_vec();
        chain.push(name.to_owned());
        return Err(LoadError::Cycle { chain });
    }
    path.push(name.to_owned());
    for parent in &raw[name].extends {
        if !raw.contains_key(parent) {
            return Err(match reported.get(parent) {
                Some(cause) => LoadError::BrokenParent {
                    child: name.to_owned(),
                    parent: parent.clone(),
                    cause: Box::new(cause.clone()),
                },
                None => LoadError::MissingParent {
                    child: name.to_owned(),
                    parent: parent.clone(),
                },
            });
        }
        linearize(raw, reported, parent, path, order)?;
    }
    path.pop();
    order.push(name.to_owned());
    Ok(())
}

/// `name` with its `extends` chain folded: parents first, a later row or key replacing an earlier
/// one, settings patches kept apart with the profile that wrote each.
fn resolve(
    raw: &BTreeMap<String, Raw>,
    reported: &BTreeMap<String, LoadError>,
    name: &str,
) -> Result<Profile, LoadError> {
    let mut order = Vec::new();
    linearize(raw, reported, name, &mut Vec::new(), &mut order)?;
    let mut profile = Profile {
        name: name.to_owned(),
        dir: raw[name].dir.clone(),
        ..Profile::default()
    };
    for link in &order {
        let held = &raw[link];
        profile.models.extend(held.models.clone());
        profile.playbooks.extend(held.playbooks.clone());
        if !held.settings.is_empty() {
            profile.settings.push(SettingsPatch {
                profile: link.clone(),
                file: held.file.clone(),
                table: held.settings.clone(),
            });
        }
        if let Some(canary) = held
            .canary
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            profile.canary = Some(canary.to_owned());
        }
        profile.dirs.extend(held.dir.clone());
    }
    profile.dirs.reverse();
    profile.chain = order;
    Ok(profile)
}

/// The files under `seed/profiles/<name>/` other than its `profile.toml`, relative to that folder,
/// sorted. Empty when the seed holds no profile of that name. `base/` holds no `profile.toml`, so
/// its skills are never listed as pieces of a profile named `base`.
pub fn seed_piece_paths(seed: &Path, name: &str) -> Vec<String> {
    let dir = seed.join(PROFILES_DIR).join(name);
    if !dir.join(PROFILE_FILE).is_file() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    collect_files(&dir, &dir, &mut paths);
    paths.retain(|path| path != PROFILE_FILE);
    paths.sort_unstable();
    paths
}

/// Every file under `dir`, as its path relative to `root`.
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if let Ok(relative) = path.strip_prefix(root) {
            out.push(relative.display().to_string());
        }
    }
}

/// The instruction set: the seed's base documents, then the agent directory's base documents, each
/// file name replacing the same name from a farther directory.
fn base_instructions(
    agent_dir: Option<&Path>,
    seed: &Path,
    problems: &mut Vec<String>,
) -> Vec<Instruction> {
    let mut merged: Vec<Instruction> = Vec::new();
    let seed_base = seed
        .join(PROFILES_DIR)
        .join(BASE_DIR)
        .join(INSTRUCTIONS_DIR);
    for instruction in read_instructions(&seed_base, Some(seed), problems) {
        push_instruction(&mut merged, instruction);
    }
    if let Some(agent_dir) = agent_dir {
        let dir = agent_dir.join(BASE_DIR).join(INSTRUCTIONS_DIR);
        for instruction in read_instructions(&dir, Some(agent_dir), problems) {
            push_instruction(&mut merged, instruction);
        }
    }
    merged
}

/// The seed's `instructions/*.md` of each profile in `chain`, parents first, so a nearer profile
/// replaces a farther one's name.
fn seed_profile_instructions(
    seed: &Path,
    chain: &[String],
    diagnostics: &mut Vec<String>,
) -> Vec<Instruction> {
    let mut merged = Vec::new();
    for link in chain {
        let dir = seed.join(PROFILES_DIR).join(link).join(INSTRUCTIONS_DIR);
        for instruction in read_instructions(&dir, Some(seed), diagnostics) {
            push_instruction(&mut merged, instruction);
        }
    }
    merged
}

fn merge_instructions(
    base: &[Instruction],
    profile: &Profile,
    agent_dir: Option<&Path>,
    seed: &Path,
    diagnostics: &mut Vec<String>,
) -> Vec<Instruction> {
    // The seed's profile tree is the farthest folder: base and the disk folders replace it on a name.
    let mut merged = seed_profile_instructions(seed, &profile.chain, diagnostics);
    for instruction in base {
        push_instruction(&mut merged, instruction.clone());
    }
    for dir in profile.dirs.iter().rev() {
        let dir = dir.join(INSTRUCTIONS_DIR);
        for instruction in read_instructions(&dir, agent_dir, diagnostics) {
            push_instruction(&mut merged, instruction);
        }
    }
    merged
}

/// Replace the entry with the same name in place, else append, so a nearer directory wins without
/// reordering the set.
fn push_instruction(merged: &mut Vec<Instruction>, instruction: Instruction) {
    match merged.iter_mut().find(|held| held.name == instruction.name) {
        Some(held) => *held = instruction,
        None => merged.push(instruction),
    }
}

/// Every `.md` file directly under `dir`, in file name order. A file that cannot be read as UTF-8
/// text is left out and reported in `diagnostics`, so the same-named file of a farther folder does
/// not stand in for it silently.
fn read_instructions(
    dir: &Path,
    agent_dir: Option<&Path>,
    diagnostics: &mut Vec<String>,
) -> Vec<Instruction> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) => {
                    diagnostics.push(
                        LoadError::Parse {
                            file: path.display().to_string(),
                            message: e.to_string(),
                        }
                        .to_string(),
                    );
                    return None;
                }
            };
            Some(Instruction {
                name: path.file_name()?.to_str()?.to_owned(),
                text,
                source: instruction_source(agent_dir, &path),
            })
        })
        .collect()
}

/// The label for an instruction read from `path`: its path under `agent_dir`, so a selection holds
/// no machine-local path. A path outside the agent directory keeps its own form, which is a label
/// and not a file anything reads back.
fn instruction_source(agent_dir: Option<&Path>, path: &Path) -> String {
    match agent_dir.and_then(|root| path.strip_prefix(root).ok()) {
        Some(relative) => relative.display().to_string(),
        None => path.display().to_string(),
    }
}

/// The agent directory's file holding the last profile that launched cleanly.
pub const LAST_GOOD_FILE: &str = "state/last-good-profile";

/// A selected profile frozen as data: its name, rows and instruction text, with the sha-256 of that
/// content. `--safe --last-good` runs from this record alone, so a profile file edited or broken
/// after the launch it recorded cannot change what it runs. The same selection always serialises
/// to the same bytes, so recording it twice leaves one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LastGood {
    pub sha256: String,
    pub name: String,
    #[serde(default)]
    pub models: BTreeMap<String, Rows>,
    #[serde(default)]
    pub playbooks: BTreeMap<String, Rows>,
    #[serde(default)]
    pub instructions: Vec<Instruction>,
}

impl LastGood {
    /// Freezes `selected`.
    pub fn of(selected: &Selected) -> Self {
        let rows = |rows: &BTreeMap<String, Vec<String>>| {
            rows.iter()
                .map(|(key, rows)| (key.clone(), Rows::Many(rows.clone())))
                .collect()
        };
        let mut record = Self {
            sha256: String::new(),
            name: selected.name.clone(),
            models: rows(&selected.profile.models),
            playbooks: rows(&selected.profile.playbooks),
            instructions: selected.instructions.clone(),
        };
        record.sha256 = record.content_sha();
        record
    }

    /// The record as the text `state/last-good-profile` holds.
    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("a last-good record is plain strings and tables")
    }

    /// Reads a record and checks its sha-256, so a torn or hand-edited file is refused.
    pub fn parse(text: &str) -> Result<Self, String> {
        let record: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        if record.sha256 != record.content_sha() {
            return Err("its sha256 does not match its content".to_owned());
        }
        Ok(record)
    }

    /// The record as a selection. It names no skill or playbook directory and carries no
    /// diagnostic.
    pub fn selected(&self) -> Selected {
        let rows = |rows: &BTreeMap<String, Rows>| {
            rows.iter()
                .map(|(key, rows)| (key.clone(), rows.clone().into_vec()))
                .collect()
        };
        Selected {
            name: self.name.clone(),
            profile: Profile {
                name: self.name.clone(),
                models: rows(&self.models),
                playbooks: rows(&self.playbooks),
                chain: vec![self.name.clone()],
                ..Profile::default()
            },
            instructions: self.instructions.clone(),
            ..Selected::default()
        }
    }

    fn content_sha(&self) -> String {
        let mut body = self.clone();
        body.sha256.clear();
        let digest = Sha256::digest(body.to_toml().as_bytes());
        format!("{digest:x}")
    }
}

