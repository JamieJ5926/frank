//! Skill discovery, ported from pi's `core/skills.ts` (746d995).
//!
//! Problems with a skill are warnings, never errors: a bad file is reported as a [`Diagnostic`]
//! and either kept with the warning or skipped, as pi does.
//!
//! This module moved here so the loader owns every path-shaped input; the skill
//! walk is unchanged.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::Value;

use crate::brief::shipped_text;
use crate::frontmatter;

const SKILL_FILE: &str = "SKILL.md";
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];
const SKILL_COMMAND: &str = "/skill:";

/// What a `/skill:name` line sends in place of the skill: the whole SKILL.md body, or a reference
/// naming the skill and its path for the model to read on demand. pi inlines it; the donor
/// lists skills and has the model read them by path, which is cheaper per turn and keeps
/// the body out of every message that invokes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillInvocation {
    #[default]
    Reference,
    Inline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// As discovered, not canonicalized.
    pub file_path: PathBuf,
    pub base_dir: PathBuf,
    pub disable_model_invocation: bool,
}

impl Skill {
    /// The address a model opens this skill's file by: its path on disk.
    pub fn location(&self) -> String {
        self.file_path.display().to_string()
    }

    /// The folder the skill's references sit in.
    pub fn base_location(&self) -> String {
        self.base_dir.display().to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub path: PathBuf,
    pub message: String,
}

/// `Dir` is an auto-discovered folder, skipped when missing. `Path` is an explicit setting: a
/// directory loads like `Dir`, one `.md` file loads as a single skill, and a missing path is
/// reported. `Shipped` is a base skills folder, the agent directory's `base/skills` or the seed's
/// `profiles/base/skills`, which loads like `Dir`; a copy an earlier source made of one of its
/// skills wins without a collision warning.
#[derive(Debug, Clone)]
pub enum SkillSource {
    Dir(PathBuf),
    Path(PathBuf),
    Shipped(PathBuf),
}

#[derive(Debug, Clone, Copy)]
pub struct SkillLimits {
    pub name_max: usize,
    pub description_max: usize,
    /// The largest skill file read whole into memory. A skill body is sent into the model's
    /// context, so a larger file is reported, not loaded.
    pub file_bytes: u64,
}

/// Load skills from each source in order. The first skill with a given name wins; a later one
/// with the same name is dropped and reported as a collision, unless the dropped one is from a
/// `Shipped` source (the user's copy is the override, not a clash). A file already loaded under
/// another path (a symlink) is dropped silently.
pub fn load(sources: &[SkillSource], limits: &SkillLimits) -> (Vec<Skill>, Vec<Diagnostic>) {
    let mut skills: Vec<Skill> = Vec::new();
    let mut real_paths: HashSet<PathBuf> = HashSet::new();
    let mut diagnostics = Vec::new();
    let mut collisions = Vec::new();

    for source in sources {
        let shipped = matches!(source, SkillSource::Shipped(_));
        let (found, found_diagnostics) = match source {
            SkillSource::Dir(dir) | SkillSource::Shipped(dir) => scan_dir(dir, limits),
            SkillSource::Path(path) => scan_path(path, limits),
        };
        diagnostics.extend(found_diagnostics);
        for skill in found {
            let real =
                fs::canonicalize(&skill.file_path).unwrap_or_else(|_| skill.file_path.clone());
            if real_paths.contains(&real) {
                continue;
            }
            if skills.iter().any(|kept| kept.name == skill.name) {
                if !shipped {
                    collisions.push(Diagnostic {
                        path: skill.file_path,
                        message: format!("name \"{}\" collision", skill.name),
                    });
                }
            } else {
                real_paths.insert(real);
                skills.push(skill);
            }
        }
    }

    diagnostics.extend(collisions);
    (skills, diagnostics)
}

fn scan_dir(root: &Path, limits: &SkillLimits) -> (Vec<Skill>, Vec<Diagnostic>) {
    let mut scan = Scan {
        root,
        limits,
        ignores: Ignores::new(root),
        skills: Vec::new(),
        diagnostics: Vec::new(),
        visited: HashSet::new(),
    };
    scan.walk(root, true);
    (scan.skills, scan.diagnostics)
}

/// An explicit setting path: a directory is scanned like a `Dir` source, and one `.md` file loads
/// as a single skill. A missing path, or a file that is not markdown, is reported.
fn scan_path(path: &Path, limits: &SkillLimits) -> (Vec<Skill>, Vec<Diagnostic>) {
    let Ok(meta) = fs::metadata(path) else {
        return (
            Vec::new(),
            vec![Diagnostic {
                path: path.to_path_buf(),
                message: "skill path does not exist".to_owned(),
            }],
        );
    };
    if meta.is_dir() {
        return scan_dir(path, limits);
    }
    if !meta.is_file() || !path.to_string_lossy().ends_with(".md") {
        return (
            Vec::new(),
            vec![Diagnostic {
                path: path.to_path_buf(),
                message: "skill path is not a markdown file".to_owned(),
            }],
        );
    }
    let root = path.parent().unwrap_or(Path::new(""));
    let mut scan = Scan {
        root,
        limits,
        ignores: Ignores::new(root),
        skills: Vec::new(),
        diagnostics: Vec::new(),
        visited: HashSet::new(),
    };
    scan.load_file(path, true);
    (scan.skills, scan.diagnostics)
}

/// pi keeps one matcher per source walk: rules from each visited directory accumulate into it and
/// stay in force for everything visited after, siblings included.
struct Ignores {
    builder: GitignoreBuilder,
    matcher: Gitignore,
}

impl Ignores {
    fn new(root: &Path) -> Self {
        let mut builder = GitignoreBuilder::new(root);
        // node-ignore, which pi uses, matches case-insensitively by default.
        builder
            .case_insensitive(true)
            .expect("GitignoreBuilder::case_insensitive never fails");
        Self {
            builder,
            matcher: Gitignore::empty(),
        }
    }

    fn add_dir(&mut self, dir: &Path, root: &Path) {
        let relative = dir.strip_prefix(root).unwrap_or(Path::new(""));
        let prefix = if relative.as_os_str().is_empty() {
            String::new()
        } else {
            let posix = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            format!("{posix}/")
        };

        let mut added = false;
        for name in IGNORE_FILE_NAMES {
            let Ok(bytes) = fs::read(dir.join(name)) else {
                continue;
            };
            let content = String::from_utf8_lossy(&bytes);
            for line in content.split('\n') {
                let line = line.strip_suffix('\r').unwrap_or(line);
                if let Some(pattern) = prefix_pattern(line, &prefix) {
                    // A line the matcher rejects is skipped, as pi's add() failure is.
                    added |= self.builder.add_line(None, &pattern).is_ok();
                }
            }
        }
        if added && let Ok(matcher) = self.builder.build() {
            self.matcher = matcher;
        }
    }

    fn is_ignored(&self, relative: &Path, is_dir: bool) -> bool {
        self.matcher.matched(relative, is_dir).is_ignore()
    }
}

/// Anchors one ignore-file line under the directory it came from (pi's `prefixIgnorePattern`).
fn prefix_pattern(line: &str, prefix: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || (trimmed.starts_with('#') && !trimmed.starts_with("\\#")) {
        return None;
    }
    let (negated, pattern) = if let Some(rest) = line.strip_prefix('!') {
        (true, rest)
    } else if line.starts_with("\\!") {
        (false, &line[1..])
    } else {
        (false, line)
    };
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let body = format!("{prefix}{pattern}");
    Some(if negated { format!("!{body}") } else { body })
}

struct Scan<'a> {
    root: &'a Path,
    limits: &'a SkillLimits,
    ignores: Ignores,
    skills: Vec<Skill>,
    diagnostics: Vec<Diagnostic>,
    /// Canonical paths of every directory this walk has entered, so a symlink back into the tree
    /// is entered once, not again.
    visited: HashSet<PathBuf>,
}

impl Scan<'_> {
    /// A directory holding `SKILL.md` is one skill and is not searched further. Otherwise its
    /// root-level `.md` files load (only at the source root) and its subdirectories are searched.
    fn walk(&mut self, dir: &Path, include_root_files: bool) {
        if !dir.exists() {
            return;
        }
        let Ok(canonical) = fs::canonicalize(dir) else {
            return;
        };
        if !self.visited.insert(canonical) {
            self.warn(
                dir,
                "symlink points at a directory already walked; skipped".to_owned(),
            );
            return;
        }
        self.ignores.add_dir(dir, self.root);
        let Ok(read) = fs::read_dir(dir) else {
            return;
        };
        // Node's readdirSync returns entries sorted by name; sorting keeps pi's order.
        let mut entries: Vec<fs::DirEntry> = read.flatten().collect();
        entries.sort_by_key(fs::DirEntry::file_name);

        for entry in entries
            .iter()
            .filter(|entry| entry.file_name() == SKILL_FILE)
        {
            let path = entry.path();
            if !is_file(&path) || self.is_ignored(&path, false) {
                continue;
            }
            self.load_file(&path, true);
            return;
        }

        for entry in &entries {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let path = entry.path();
            // Follows symlinks; a broken one fails here and is skipped.
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if self.is_ignored(&path, meta.is_dir()) {
                continue;
            }
            if meta.is_dir() {
                self.walk(&path, false);
                continue;
            }
            if !meta.is_file() || !include_root_files || !name.ends_with(".md") {
                continue;
            }
            self.load_file(&path, false);
        }
    }

    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let relative = path.strip_prefix(self.root).unwrap_or(path);
        self.ignores.is_ignored(relative, is_dir)
    }

    fn warn(&mut self, path: &Path, message: String) {
        self.diagnostics.push(Diagnostic {
            path: path.to_path_buf(),
            message,
        });
    }

    /// A `declared` file (`SKILL.md`, or one named in settings) reports its problems. A loose `.md`
    /// is a skill only with a description, and its other problems stay silent.
    fn load_file(&mut self, path: &Path, declared: bool) {
        let file_bytes = self.limits.file_bytes;
        if fs::metadata(path).is_ok_and(|meta| meta.len() > file_bytes) {
            self.warn(
                path,
                format!("skill file is larger than {file_bytes} bytes; not loaded"),
            );
            return;
        }
        let raw = match fs::read(path) {
            // Invalid UTF-8 decodes to U+FFFD, as pi's utf-8 read does.
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(err) => {
                self.warn(path, err.to_string());
                return;
            }
        };
        let fields = match frontmatter::parse(&raw) {
            Ok(parsed) => parsed.fields,
            Err(err) => {
                // A loose `.md` that is not a skill is silently ignored, not reported.
                if declared {
                    self.warn(path, err.to_string());
                }
                return;
            }
        };

        let described = fields
            .get("description")
            .and_then(Value::as_str)
            .filter(|description| !is_js_blank(description));
        if !declared && described.is_none() {
            return;
        }

        let skill_dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
        let parent_name = skill_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = fields
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map_or(parent_name, str::to_owned);

        for message in validate_description(described, self.limits.description_max) {
            self.warn(path, message);
        }
        for message in validate_name(&name, self.limits.name_max) {
            self.warn(path, message);
        }

        // Warnings above are kept either way. A declared skill with no description still loads,
        // described by its name; a loose `.md` without one returned early above.
        let description = described.map_or_else(|| name.clone(), str::to_owned);
        self.skills.push(Skill {
            name,
            description,
            file_path: path.to_path_buf(),
            base_dir: skill_dir,
            disable_model_invocation: fields
                .get("disable-model-invocation")
                .and_then(Value::as_bool)
                == Some(true),
        });
    }
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Blank as JS `trim()` sees it: Unicode White_Space, which is `char::is_whitespace`, minus
/// U+0085 plus U+FEFF.
fn is_js_blank(text: &str) -> bool {
    text.chars()
        .all(|c| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

/// JS `String.length` counts UTF-16 code units; the limits and messages use that count.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn validate_name(name: &str, max: usize) -> Vec<String> {
    let mut errors = Vec::new();
    let len = utf16_len(name);
    if len > max {
        errors.push(format!("name exceeds {max} characters ({len})"));
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        errors.push(
            "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)".into(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') {
        errors.push("name must not start or end with a hyphen".into());
    }
    if name.contains("--") {
        errors.push("name must not contain consecutive hyphens".into());
    }
    errors
}

fn validate_description(description: Option<&str>, max: usize) -> Vec<String> {
    match description {
        None => vec!["description is required".into()],
        Some(text) => {
            let len = utf16_len(text);
            if len > max {
                vec![format!("description exceeds {max} characters ({len})")]
            } else {
                Vec::new()
            }
        }
    }
}

/// Expands a `/skill:name args` message into the `<skill>` block pi sends in its place
/// (agent-session.ts:2172-2195), or into the reference block `invocation` selects. An unknown
/// skill name comes back unchanged. Other text goes to `playbook::expand`: a `/playbook:name`
/// message becomes the playbook prompt, an unknown playbook name is an error, and anything else
/// comes back unchanged.
pub fn expand_command<'a>(
    text: &'a str,
    skills: &[Skill],
    playbooks: &[crate::playbook::PlaybookFile],
    invocation: SkillInvocation,
    agent_dir: &Path,
    seed: &Path,
    factory: bool,
    research_online: bool,
) -> anyhow::Result<Cow<'a, str>> {
    let Some(command) = text.strip_prefix(SKILL_COMMAND) else {
        return crate::playbook::expand(text, playbooks, agent_dir, seed, factory, research_online);
    };
    let (name, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let Some(skill) = skills.iter().find(|candidate| candidate.name == name) else {
        return Ok(Cow::Borrowed(text));
    };
    let location = skill.location();
    let base_dir = skill.base_location();
    let block = match invocation {
        SkillInvocation::Inline => {
            let template = shipped_text(agent_dir, seed, "skill_invocation.md")?;
            let raw = fs::read_to_string(&skill.file_path)
                .with_context(|| format!("reading skill file {}", skill.file_path.display()))?;
            let body = frontmatter::js_trim(&frontmatter::parse(&raw)?.body).to_owned();
            // `{body}` goes last so braces inside the skill's own text are never substituted.
            template
                .replace("{name}", &skill.name)
                .replace("{location}", &location)
                .replace("{base_dir}", &base_dir)
                .replace("{body}", &body)
        }
        SkillInvocation::Reference => shipped_text(agent_dir, seed, "skill_reference.md")?
            .replace("{name}", &skill.name)
            .replace("{location}", &location)
            .replace("{description}", &skill.description)
            .replace("{base_dir}", &base_dir),
    };
    let args = frontmatter::js_trim(args);
    Ok(Cow::Owned(if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }))
}

/// What a role's folder selects from the skills on disk. `catalog` is what the role may resolve on
/// demand (`skill://name`, `/skill:name`); `listed` is what its prompt names, always a subset of
/// `catalog`. A skill outside `catalog` is loaded but invisible to that role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSkills {
    pub listed: Vec<Skill>,
    pub catalog: Vec<Skill>,
}

/// What a seat names decides its skills. A seat that names neither `autoloadSkills` nor
/// `skillsCatalog` gets none. With no catalog key the catalog is the autoload set. The catalog
/// is what the role may resolve on demand, and the autoload list narrows `listed` within it.
/// Unknown names produce warnings, except an autoload or catalog entry written `name?`: a skill the
/// user may have installed, which is selected when found and is silent when not.
pub fn for_role(
    all: &[Skill],
    autoload: Option<&[String]>,
    catalog: Option<&[String]>,
    warnings: &mut Vec<String>,
) -> RoleSkills {
    let catalog = match catalog {
        Some(names) => select(all, names, warnings),
        None => select(all, autoload.unwrap_or(&[]), &mut Vec::new()),
    };
    let listed = match autoload {
        Some(names) => select(&catalog, names, warnings),
        None => catalog.clone(),
    };
    RoleSkills { listed, catalog }
}

/// The skill name in an autoload or catalog entry: the trailing `?` of an optional one is not part
/// of it.
pub fn entry_name(entry: &str) -> &str {
    entry.strip_suffix('?').unwrap_or(entry)
}

/// Clones of the skills `names` keeps, in `all`'s order. Unknown names are warned once each, in
/// the order `names` lists them, except an optional `name?`.
fn select(all: &[Skill], names: &[String], warnings: &mut Vec<String>) -> Vec<Skill> {
    let mut warned = HashSet::new();
    for name in names {
        if name.ends_with('?') {
            continue;
        }
        let known = all.iter().any(|skill| &skill.name == name);
        if !known && warned.insert(name) {
            warnings.push(format!("warning: role skills names no skill \"{name}\""));
        }
    }
    all.iter()
        .filter(|skill| names.iter().any(|name| entry_name(name) == skill.name))
        .cloned()
        .collect()
}

