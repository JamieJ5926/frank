//! The skills a folder holds, as the Extensions tab lists them: `<root>/<name>/SKILL.md` and top-level
//! `<root>/*.md`. A symlinked folder is skipped, files are read in path order, and the first file to carry a
//! name keeps it. This is not `frank_loader::skills`, which follows symlinks and would change the rows.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The longest skill name a SKILL.md may carry, in bytes.
const MAX_NAME_LENGTH: usize = 64;
/// The longest skill description a SKILL.md may carry, in bytes.
const MAX_DESCRIPTION_LENGTH: usize = 1024;

/// One skill the scan kept: its frontmatter name, its one-line description and the file it was read from.
pub(crate) struct Skill {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) file: PathBuf,
}

/// The skills under `root`. `Err` only when `root` or one of its entries cannot be listed; a file that fails to
/// read or parse is skipped.
pub(crate) fn scan(root: &Path) -> io::Result<Vec<Skill>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            let manifest = root.join(&name).join("SKILL.md");
            if manifest.is_file() {
                files.push(manifest);
            }
        } else if file_type.is_file() && entry.path().extension().is_some_and(|ext| ext == "md") {
            files.push(root.join(&name));
        }
    }
    files.sort();
    let mut skills: Vec<Skill> = Vec::new();
    for file in files {
        let Some(skill) = load(root, &file) else {
            continue;
        };
        if skills.iter().all(|kept| kept.name != skill.name) {
            skills.push(skill);
        }
    }
    Ok(skills)
}

/// The skill in `file`, when it resolves inside `root`, reads, and parses.
fn load(root: &Path, file: &Path) -> Option<Skill> {
    let canonical_root = root.canonicalize().ok()?;
    let canonical_file = file.canonicalize().ok()?;
    if !canonical_file.starts_with(&canonical_root) {
        return None;
    }
    let text = fs::read_to_string(file).ok()?;
    let (name, description) = parse(&text)?;
    Some(Skill {
        name,
        description,
        file: file.to_path_buf(),
    })
}

/// The last `name` and the last `description` line of the frontmatter. `None` when the frontmatter is missing or
/// unterminated, either key is absent, or a value is longer than its limit.
fn parse(text: &str) -> Option<(String, String)> {
    let mut name = None;
    let mut description = None;
    for line in frontmatter(text)?.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        match key.trim() {
            "name" => name = Some(value.trim().to_owned()),
            "description" => description = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    let name = name?;
    let description = description?;
    (name.len() <= MAX_NAME_LENGTH && description.len() <= MAX_DESCRIPTION_LENGTH).then_some((name, description))
}

/// The text between the opening `---` line and the closing `---` line.
fn frontmatter(text: &str) -> Option<&str> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return None;
    }
    let mut consumed = first.len();
    for line in lines {
        let start = consumed;
        consumed += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some(&text[first.len()..start]);
        }
    }
    None
}
