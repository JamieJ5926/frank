//! The installed skills' front matter the task checks read: `covers:` and `kind:` for a verifier's visual gate
//! (`land/visual.rs`), and `check_covers:` with `check_command:` for a writer's screen check (`brief_check_panel.rs`)
//! and for the run a verifier's PASS needs (`land/visual.rs`).
//! Every reader goes through here, so each skill is read the same way for each rule.
//!
//! Source: none (new code)

use std::path::Path;

use anyhow::Context as _;
use frank_loader::profile::{BASE_DIR, PROFILES_DIR, SKILLS_DIR};
use frank_loader::skills::{Diagnostic, Skill, SkillLimits, SkillSource};
use globset::Glob;
use serde_json::Value;

/// Each installed skill's name and parsed front matter, in the run's precedence. `Err` when the skill list does not
/// load. An `Err` entry is a skill file that cannot be read or parsed, and names it.
fn installed_fronts(cwd: &Path) -> anyhow::Result<Vec<anyhow::Result<(String, Value)>>> {
    let (skills, reported, max_bytes) = installed_skills(cwd)?;
    // The loader only reports a file it leaves out. A file it reports for another reason, such as a name
    // collision, reads here and adds nothing.
    let left_out = reported
        .into_iter()
        .filter(|report| report.path.is_file())
        .filter_map(|report| front_of(&report.path, max_bytes).err().map(Err));
    Ok(skills
        .into_iter()
        .map(|skill| front_of(&skill.file_path, max_bytes).map(|fields| (skill.name, fields)))
        .chain(left_out)
        .collect())
}

/// The front matter of the skill file at `path`, read as the loader reads it.
fn front_of(path: &Path, max_bytes: u64) -> anyhow::Result<Value> {
    let read = || -> anyhow::Result<Value> {
        anyhow::ensure!(std::fs::metadata(path)?.len() <= max_bytes, "larger than {max_bytes} bytes");
        let bytes = std::fs::read(path)?;
        Ok(frank_loader::frontmatter::parse(&String::from_utf8_lossy(&bytes))?.fields)
    };
    read().with_context(|| format!("skill file {}", path.display()))
}

/// The entries of the front matter list `key`: a comma-separated string or a YAML list, blank entries dropped.
/// `None` when the key is absent or holds another shape.
pub(super) fn list_of(fields: &Value, key: &str) -> Option<Vec<String>> {
    let list: Vec<String> = match fields.get(key)? {
        Value::String(list) => list.split(',').map(str::trim).map(str::to_owned).collect(),
        Value::Array(list) => list
            .iter()
            .filter_map(Value::as_str)
            .map(|entry| entry.trim().to_owned())
            .collect(),
        _ => return None,
    };
    Some(list.into_iter().filter(|entry| !entry.is_empty()).collect())
}

/// The name and `covers:` entries of each installed visual or animation skill. `Err` when any skill cannot be read,
/// since that one may be visual.
pub fn visual_skills(cwd: &Path) -> anyhow::Result<Vec<(String, Vec<String>)>> {
    let mut visual = Vec::new();
    for front in installed_fronts(cwd)? {
        let (name, fields) = front?;
        if matches!(
            fields.get("kind").and_then(Value::as_str),
            Some("visual" | "animation")
        ) && let Some(covers) = list_of(&fields, "covers")
        {
            visual.push((name, covers));
        }
    }
    Ok(visual)
}

/// One skill's screen check: the command that judges the screens, and the `check_covers:` paths it judges.
pub struct ScreenCheck {
    pub skill: String,
    pub command: String,
    pub covers: Vec<String>,
}

/// The screen checks the installed skills name: a skill with a `check_command:` string and a `check_covers:` list.
/// A skill that cannot be read is left out, and a skill list that does not load is reported and read as none; the
/// landing checks refuse both first, through `visual_skills`.
pub fn screen_checks(cwd: &Path) -> Vec<ScreenCheck> {
    installed_fronts(cwd)
        .unwrap_or_else(|error| {
            eprintln!("frank-daemon: skills not read for the task checks: {error:#}");
            Vec::new()
        })
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|(skill, fields)| {
            let command = fields.get("check_command")?.as_str()?.trim();
            if command.is_empty() {
                return None;
            }
            Some(ScreenCheck {
                skill,
                command: command.to_owned(),
                covers: list_of(&fields, "check_covers")?,
            })
        })
        .collect()
}

/// Whether one `covers:` entry names `path`: the file itself, a directory above it, or a glob.
pub fn covered(path: &str, covers: &[String]) -> bool {
    covers.iter().any(|entry| {
        let entry = entry.strip_prefix("./").unwrap_or(entry).trim_end_matches('/');
        path.strip_prefix(entry)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            || Glob::new(entry).is_ok_and(|glob| glob.compile_matcher().is_match(path))
    })
}

/// The project's, the agent directory's and the shipped base skills, in the run's precedence.
fn installed_skills(cwd: &Path) -> anyhow::Result<(Vec<Skill>, Vec<Diagnostic>, u64)> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let agent_dir = frank_config::app::process_agent_dir(&app)?;
    let project = cwd.join(&app.project_config_dir);
    let settings = frank_settings::load(
        &agent_dir.join(frank_settings::FILE),
        &project.join(frank_settings::FILE),
        false,
    )?
    .settings;
    let seed = frank_settings::assets::seed_dir(&settings)?;
    let sources = [
        SkillSource::Dir(project.join(&app.skills.dir_name)),
        SkillSource::Dir(agent_dir.join(&app.skills.dir_name)),
        SkillSource::Shipped(agent_dir.join(BASE_DIR).join(SKILLS_DIR)),
        SkillSource::Shipped(seed.join(PROFILES_DIR).join(BASE_DIR).join(SKILLS_DIR)),
    ];
    let limits = SkillLimits {
        name_max: app.skills.max_name_length,
        description_max: app.skills.max_description_length,
        file_bytes: app.skills.max_file_bytes,
    };
    let (skills, reported) = frank_loader::skills::load(&sources, &limits);
    Ok((skills, reported, limits.file_bytes))
}
