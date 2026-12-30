//! Projects as the panel feed resolves them once: which `panel.notes` rows make one project, the project a
//! folder belongs to, the name it shows and the colour it is drawn in. Every tab and the web portal read the
//! result the feed sends, so the rules live here and nowhere else.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use frank_types::fnv1a_64;

use crate::LaneInfo;

/// The xterm-256 indexes a project takes, all in the 6x6x6 colour cube (16..=231). Eight hues, none a seat or
/// playbook tag colour, so a project's colour never matches the heading drawn under it.
pub const PROJECT_PALETTE: [u8; 8] = [204, 208, 226, 46, 37, 33, 135, 171];

/// Notes folders checked directly under a project, in preference order.
pub const NOTES_DIRS: [&str; 2] = ["vault", "notes"];

/// One `panel.notes` row. A folder on its own hides the project; rows sharing notes are one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteRow {
    pub folder: PathBuf,
    pub notes: Option<PathBuf>,
    pub name: Option<String>,
}

/// A project folder, optionally followed by `=<notes folder>` and `=<name>`, `~/` expanded.
/// `None` when a path needs `HOME` and HOME is unset.
pub fn parse_note_row(row: &str) -> Option<NoteRow> {
    let mut sides = row.splitn(3, '=').map(str::trim);
    let folder = expand_home(sides.next()?)?;
    let notes = match sides.next() {
        Some(path) => Some(expand_home(path)?),
        None => None,
    };
    let name = sides
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    Some(NoteRow {
        folder,
        notes,
        name,
    })
}

/// Every parsable `panel.notes` row, in the order given.
pub fn parse_note_rows(rows: &[String]) -> Vec<NoteRow> {
    rows.iter().filter_map(|row| parse_note_row(row)).collect()
}

/// The project folders hidden by folder-only rows.
pub fn hidden_folders(rows: &[NoteRow]) -> Vec<PathBuf> {
    rows.iter()
        .filter(|row| row.notes.is_none())
        .map(|row| row.folder.clone())
        .collect()
}

/// A hidden folder also hides all its descendants, and any folder that resolves to the same place through a
/// symlink.
pub fn folder_hidden(hidden: &[PathBuf], folder: &str) -> bool {
    if hidden.is_empty() {
        return false;
    }
    let path = Path::new(folder);
    if hidden.iter().any(|hidden| path.starts_with(hidden)) {
        return true;
    }
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    hidden
        .iter()
        .any(|hidden| fs::canonicalize(hidden).is_ok_and(|hidden| real.starts_with(&hidden)))
}

/// The folder a lane works in: its project, else its session's working directory.
pub fn lane_folder(lane: &LaneInfo) -> Option<&str> {
    lane.project.as_deref().or(lane.session_cwd.as_deref())
}

/// The local folder a peer lane's project counts to: the non-empty `lane_folder` of the first
/// non-peer row up its `parent` chain. `None` for a local lane, or a peer chain with no local row.
pub fn home_folder<'a>(lanes: &'a [LaneInfo], lane: &'a LaneInfo) -> Option<&'a str> {
    if !lane.is_peer() {
        return None;
    }
    let mut parent = lane.parent.as_deref();
    for _ in 0..lanes.len() {
        let row = lanes.iter().find(|row| Some(row.id.as_str()) == parent)?;
        if !row.is_peer() {
            return lane_folder(row).filter(|folder| !folder.is_empty());
        }
        parent = row.parent.as_deref();
    }
    None
}

/// One project: its canonical folder, every folder that belongs to it, and the name a row gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub folder: String,
    pub folders: Vec<String>,
    pub name: Option<String>,
}

/// The projects `rows` make. Rows that share a notes folder are one project, in the order their notes folder first
/// appears. Only the rows whose folder `exists` says is there count; a group none of whose folders is there makes no
/// project. The first existing folder is the project's own folder.
pub fn note_projects(rows: &[NoteRow], exists: impl Fn(&str) -> bool) -> Vec<Project> {
    let mut groups: Vec<(PathBuf, Vec<&NoteRow>)> = Vec::new();
    for row in rows {
        let Some(notes) = &row.notes else { continue };
        let notes = fs::canonicalize(notes).unwrap_or_else(|_| notes.clone());
        let at = groups.iter().position(|(path, _)| *path == notes);
        match at {
            Some(at) => groups[at].1.push(row),
            None => groups.push((notes, vec![row])),
        }
    }
    groups
        .into_iter()
        .filter_map(|(_, members)| {
            let present: Vec<&NoteRow> = members
                .into_iter()
                .filter(|row| exists(&row.folder.to_string_lossy()))
                .collect();
            let leader = present.first()?;
            let mut folders: Vec<String> = Vec::new();
            for row in &present {
                let folder = row.folder.to_string_lossy().into_owned();
                if !folders.contains(&folder) {
                    folders.push(folder);
                }
            }
            let name = present
                .iter()
                .find_map(|row| row.name.clone().filter(|name| !name.is_empty()));
            Some(Project {
                folder: leader.folder.to_string_lossy().into_owned(),
                folders,
                name,
            })
        })
        .collect()
}

/// A Markdown file named in `panel.planFiles` or named as a plan or index.
pub fn is_plan_or_index(file: &str, plan_files: &[String]) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.ends_with(".md")
        && (lower.contains("index")
            || lower.contains("plan")
            || plan_files
                .iter()
                .any(|plan| plan.eq_ignore_ascii_case(file)))
}

/// What one listing of a project's notes folder found: the folder, the name its index states, and the plan file whose
/// parked line is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotesFound {
    pub dir: PathBuf,
    pub name: Option<String>,
    pub plan: Option<PathBuf>,
}

/// The first notes directory directly holding a plan or index. Path checks follow symlinks.
pub fn notes_dir_of(folder: &Path, plan_files: &[String]) -> Option<PathBuf> {
    notes_found(folder, plan_files).map(|found| found.dir)
}

/// The first notes directory directly holding a plan or index, read from one listing of the notes folder: its stated
/// index name, and the plan file to read for the parked line (the first `plan_files` entry there, else the first plan
/// or index by name). Path checks follow symlinks.
pub fn notes_found(folder: &Path, plan_files: &[String]) -> Option<NotesFound> {
    for name in NOTES_DIRS {
        let dir = folder.join(name);
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut plans = Vec::new();
        let mut indexes = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let file = entry.file_name().to_string_lossy().into_owned();
            if is_plan_or_index(&file, plan_files) {
                plans.push(path.clone());
            }
            let lower = file.to_ascii_lowercase();
            if lower.ends_with(".md") && lower.contains("index") {
                indexes.push(path);
            }
        }
        if !plans.is_empty() {
            indexes.sort();
            let plan = plan_files_in(&dir, plan_files).into_iter().next();
            return Some(NotesFound {
                dir,
                name: stated_index_in(&indexes),
                plan,
            });
        }
    }
    None
}

/// The plan files to read under a notes folder given directly: every `plan_files` entry present there, in that order;
/// when none is present, the first plan or index by name. The Plan tab, the parked mark and the discovery of a notes
/// folder all read this one rule, so a folder shows the same plan through each.
pub fn plan_files_in(dir: &Path, plan_files: &[String]) -> Vec<PathBuf> {
    let listed: Vec<PathBuf> = plan_files
        .iter()
        .map(|file| dir.join(file))
        .filter(|path| path.is_file())
        .collect();
    if !listed.is_empty() {
        return listed;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut plans: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && is_plan_or_index(
                    &path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    plan_files,
                )
        })
        .collect();
    plans.sort();
    plans.into_iter().take(1).collect()
}

/// The first plan file `plan_files_in` gives under `dir`: the parked mark reads it.
pub fn plan_in(dir: &Path, plan_files: &[String]) -> Option<PathBuf> {
    plan_files_in(dir, plan_files).into_iter().next()
}

/// How much of a plan file is read for its parked line: it sits at the top.
const PLAN_HEAD_BYTES: u64 = 8 * 1024;

/// Whether the plan file at `path` carries a `**Parked` line before its first table or second heading. A file that
/// cannot be read is not parked.
pub fn plan_is_parked(path: &Path) -> bool {
    let mut bytes = Vec::new();
    if fs::File::open(path)
        .ok()
        .and_then(|file| file.take(PLAN_HEAD_BYTES).read_to_end(&mut bytes).ok())
        .is_none()
    {
        return false;
    }
    parked_text(&String::from_utf8_lossy(&bytes))
}

/// Whether a plan file's head carries a `**Parked` line before its first table or second heading.
pub fn parked_text(head: &str) -> bool {
    let mut headings = 0;
    for line in head.lines() {
        if line.starts_with('|') {
            return false;
        }
        if line.starts_with('#') {
            headings += 1;
            if headings == 2 {
                return false;
            }
            continue;
        }
        if line.starts_with("**Parked") {
            return true;
        }
    }
    false
}

/// Only frontmatter in the first readable Markdown index can state a project name, never a heading.
pub fn stated_index_name(notes: &Path) -> Option<String> {
    let mut indexes: Vec<_> = fs::read_dir(notes)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            name.ends_with(".md") && name.contains("index") && path.is_file()
        })
        .collect();
    indexes.sort();
    stated_index_in(&indexes)
}

fn stated_index_in(indexes: &[PathBuf]) -> Option<String> {
    let bytes = indexes.iter().find_map(|path| {
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take(8 * 1024)
            .read_to_end(&mut bytes)
            .ok()?;
        Some(bytes)
    })?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut name = None;
    for line in lines {
        if line.trim() == "---" {
            return name;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if name.is_none() && matches!(key.trim(), "name" | "project") {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(value)
                .trim();
            if !value.is_empty() {
                name = Some(value.to_owned());
            }
        }
    }
    None
}

/// The folder's base name with underscores and whitespace runs shown as single spaces.
pub fn readable_name(folder: &str) -> String {
    basename(folder)
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The project `folder` belongs to and the name it shows, as (canonical key, display name). `folder` belongs to the
/// project one of whose folders is its folder or an ancestor of it, the deepest such folder deciding when several
/// do. A folder in no project keys by itself. The project name wins over `label`, then the key's readable folder
/// name is the fallback. An empty folder has no project.
pub fn resolve_project(
    folder: &str,
    label: Option<&str>,
    projects: &[Project],
) -> (String, String) {
    if folder.is_empty() {
        return (String::new(), "no project".to_owned());
    }
    let held = projects
        .iter()
        .flat_map(|project| {
            project
                .folders
                .iter()
                .filter(move |own| Path::new(folder).starts_with(own.as_str()))
                .map(move |own| (Path::new(own.as_str()).components().count(), project))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, project)| project);
    let label = label.map(str::to_owned).filter(|label| !label.is_empty());
    match held {
        Some(project) => {
            let name = project
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .or(label)
                .unwrap_or_else(|| readable_name(&project.folder));
            (project.folder.clone(), name)
        }
        None => (
            folder.to_owned(),
            label.unwrap_or_else(|| readable_name(folder)),
        ),
    }
}

/// The colour index of project `key`, one of `PROJECT_PALETTE`. `listed` is every project key, sorted: each takes its
/// FNV-1a hash slot of the palette, or the next free slot after it, in sorted order, so two projects never share a
/// colour while the palette has a spare.
pub fn colour_index(key: &str, listed: &BTreeSet<&str>) -> u8 {
    let slots = PROJECT_PALETTE.len();
    let home = |name: &str| (fnv1a_64(name.as_bytes()) % slots as u64) as usize;
    let mut taken = [false; PROJECT_PALETTE.len()];
    for &other in listed {
        let chosen = (0..slots)
            .map(|step| (home(other) + step) % slots)
            .find(|&slot| !taken[slot])
            .unwrap_or(home(other));
        if other == key {
            return PROJECT_PALETTE[chosen];
        }
        taken[chosen] = true;
    }
    PROJECT_PALETTE[home(key)]
}

/// The `#rrggbb` of an xterm-256 index in the 6x6x6 colour cube: each channel is 0, else `55 + 40 * level`.
pub fn colour_hex(index: u8) -> String {
    let cube = index - 16;
    let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
    format!(
        "#{:02x}{:02x}{:02x}",
        level(cube / 36),
        level(cube / 6 % 6),
        level(cube % 6)
    )
}

/// The last component of `path`, or `path` itself when it has none.
fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

/// `path` with a leading `~/` expanded to the home directory; `None` when it needs `HOME` and HOME is unset.
pub fn expand_home(path: &str) -> Option<PathBuf> {
    match path.strip_prefix('~').and_then(|rest| rest.strip_prefix('/')) {
        Some(rest) => Some(PathBuf::from(std::env::var_os("HOME")?).join(rest)),
        None => Some(PathBuf::from(path)),
    }
}
