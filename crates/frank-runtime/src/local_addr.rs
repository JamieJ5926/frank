//! `skill://<name>[/<path>]` reads a skill's file. A bare `playbooks/<file>.md` read resolves through
//! the run's playbooks, by `AddrScheme::playbook_path`.
//! `rule://<name>` resolves a rule through `frank_loader::rules`: the rules the seat selected first, then the
//! `*.md` files in `addr.rulesDir`. `memory://<keyword>` reads the memory store by keyword, newest first; a bare
//! `memory://` lists the newest entries. Each is offered to `read` beside the child schemes.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use frank_fs::path_utils::resolve_to_cwd;
use frank_loader::playbook::PlaybookFile;
use frank_loader::rules::RuleFile;
use frank_loader::skills::Skill;
use frank_memory::memory::{MemoryStore, dir};
use frank_memory::tools::memory::render;
use frank_settings::addr::AddrSettings;
use frank_settings::memory::MemorySettings;
use frank_tool_trait::types::BoxFuture;
use frank_tools::env::AddrScheme;

/// The `skill://`, `rule://` and `memory://` schemes for one run. The seat's rules come from `rules`;
/// the rules directory and the memory store are resolved from the agent directory and settings.
pub(crate) fn schemes(
    skills: &Arc<[Skill]>,
    playbooks: &Arc<[PlaybookFile]>,
    rules: &Arc<[RuleFile]>,
    agent_dir: &Path,
    addr: &AddrSettings,
    memory: &MemorySettings,
) -> Result<Vec<Rc<dyn AddrScheme>>> {
    Ok(vec![
        Rc::new(SkillScheme {
            skills: Arc::clone(skills),
            playbooks: Arc::clone(playbooks),
        }),
        Rc::new(RuleScheme {
            role: Arc::clone(rules),
            agent_dir: agent_dir.to_path_buf(),
            rules_dir: addr.rules_dir.clone(),
        }),
        Rc::new(MemoryScheme {
            store: MemoryStore::new(&dir(agent_dir, memory)?),
            recall_limit: memory.recall_limit,
            resume_entries: memory.resume_entries,
        }),
    ])
}

struct SkillScheme {
    skills: Arc<[Skill]>,
    playbooks: Arc<[PlaybookFile]>,
}

struct RuleScheme {
    role: Arc<[RuleFile]>,
    agent_dir: PathBuf,
    rules_dir: String,
}

struct MemoryScheme {
    store: MemoryStore,
    recall_limit: usize,
    resume_entries: usize,
}

impl AddrScheme for SkillScheme {
    fn name(&self) -> &'static str {
        "skill"
    }

    fn source(&self, rest: &str) -> Result<Option<PathBuf>> {
        skill_path(&self.skills, rest).map(Some)
    }

    fn read<'a>(&'a self, rest: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { read_skill(&self.skills, rest) })
    }

    fn playbook_path(&self, path: &str) -> Option<PathBuf> {
        playbook_path(&self.playbooks, path)
    }
}

impl AddrScheme for RuleScheme {
    fn name(&self) -> &'static str {
        "rule"
    }

    fn source(&self, rest: &str) -> Result<Option<PathBuf>> {
        let dir = self.dir_rules()?;
        frank_loader::rules::rule_for(&self.role, &dir, &format!("rule://{rest}"))
            .map(|rule| Some(rule.source.clone()))
            .map_err(anyhow::Error::msg)
    }

    fn read<'a>(&'a self, rest: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let dir = self.dir_rules()?;
            frank_loader::rules::resolve_uri(&self.role, &dir, &format!("rule://{rest}"))
                .map_err(anyhow::Error::msg)
        })
    }
}

impl RuleScheme {
    /// The rules in `addr.rulesDir`. The read path has no warning channel, so a directory or file the
    /// loader could not read contributes no rule.
    fn dir_rules(&self) -> Result<Vec<RuleFile>> {
        let dir = rules_dir(&self.agent_dir, &self.rules_dir)?;
        Ok(frank_loader::rules::load_dir(&dir, &mut Vec::new()))
    }
}

impl AddrScheme for MemoryScheme {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn source(&self, _rest: &str) -> Result<Option<PathBuf>> {
        Ok(None)
    }

    fn read<'a>(&'a self, rest: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { read_memory(&self.store, self.recall_limit, self.resume_entries, rest) })
    }
}

/// The rules directory: `addr.rulesDir` when set, else `rules/` in the agent directory.
fn rules_dir(agent_dir: &Path, configured: &str) -> Result<PathBuf> {
    if configured.is_empty() {
        Ok(agent_dir.join("rules"))
    } else {
        resolve_to_cwd(configured, agent_dir)
    }
}

/// The run playbook the bare canonical address `path` names: exactly `playbooks/<file>.md`, two
/// components, no `..` and no extra `/`. The first playbook of the sources with that stem wins, as at
/// load; its own path is returned, never a join onto a directory. Any other shape, and a stem no
/// playbook holds, is `None`, so the read falls through to ordinary file handling.
pub(crate) fn playbook_path(playbooks: &[PlaybookFile], path: &str) -> Option<PathBuf> {
    let relative = Path::new(path);
    let mut components = relative.components();
    let dir = components.next()?;
    let file = components.next()?;
    if components.next().is_some() {
        return None;
    }
    let (dir, file) = match (dir, file) {
        (std::path::Component::Normal(dir), std::path::Component::Normal(file)) => {
            (dir.to_str()?, file.to_str()?)
        }
        _ => return None,
    };
    if dir != frank_loader::profile::PLAYBOOKS_DIR {
        return None;
    }
    let stem = file.strip_suffix(".md")?;
    if stem.is_empty() || stem.contains('/') {
        return None;
    }
    playbooks
        .iter()
        .find(|playbook| playbook.name() == stem)
        .map(|playbook| playbook.path().to_path_buf())
}

/// The file `skill://<rest>` names: a skill's file, or a file under its folder.
pub(crate) fn skill_path(skills: &[Skill], rest: &str) -> Result<PathBuf> {
    if rest.is_empty() {
        bail!("skill:// requires a skill name: skill://<name>[/<path>]");
    }
    let (name, tail) = match rest.split_once('/') {
        Some((name, tail)) => (name, Some(tail)),
        None => (rest, None),
    };
    let skill = skills
        .iter()
        .find(|skill| skill.name == name)
        .ok_or_else(|| anyhow!("unknown skill `{name}`"))?;

    let Some(tail) = tail else {
        return Ok(skill.file_path.clone());
    };
    if tail.is_empty() {
        bail!(
            "skill://{name}/ names no file; give a path under {}",
            skill.base_dir.display()
        );
    }

    let relative = Path::new(tail);
    let escapes = relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir));
    if escapes {
        bail!(
            "skill `{name}` path `{tail}` escapes the skill dir {}",
            skill.base_dir.display()
        );
    }

    let target = skill.base_dir.join(relative);
    match target.canonicalize() {
        Ok(real) => {
            let base = skill
                .base_dir
                .canonicalize()
                .with_context(|| format!("resolving skill dir {}", skill.base_dir.display()))?;
            if !real.starts_with(&base) {
                bail!(
                    "skill `{name}` path `{tail}` resolves outside the skill dir {}",
                    skill.base_dir.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("resolving {}", target.display()));
        }
    }
    Ok(target)
}

fn read_skill(skills: &[Skill], rest: &str) -> Result<String> {
    let path = skill_path(skills, rest)?;
    let name = rest.split('/').next().unwrap_or(rest);
    let context = if rest.contains('/') {
        format!("reading {}", path.display())
    } else {
        format!("reading skill `{name}` at {}", path.display())
    };
    std::fs::read_to_string(&path).with_context(|| context)
}

fn read_memory(store: &MemoryStore, recall_limit: usize, resume_entries: usize, rest: &str) -> Result<String> {
    if rest.is_empty() {
        let entries = store.recall("", resume_entries)?;
        return Ok(render(&entries));
    }
    if rest.contains(['/', '\\']) || rest == "." || rest == ".." {
        bail!("memory:// names a keyword, not a path: {rest}");
    }
    let entries = store.recall(rest, recall_limit)?;
    Ok(render(&entries))
}

