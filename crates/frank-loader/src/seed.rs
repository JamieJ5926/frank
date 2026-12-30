//! The seed: the shipped seats, briefs and base profile that `frank init` copies into the agent
//! directory. The seed is a directory on disk, `assets/` in a checkout and the installed seed
//! elsewhere; nothing here is compiled into the binary.
//!
//! [`copy_missing`] fills the agent directory with what it lacks and never overwrites: each unit
//! whose destination exists is skipped whole. [`refresh`] replaces the seed's own `roles`,
//! `profiles`, `briefs`, `texts`, `adapters` and `templates` with a copy of another tree. [`refresh_shipped`] updates the
//! shipped seat files, base skills, playbooks and instructions and the `texts` folder in the agent
//! directory, recording the bytes it shipped in [`SHIPPED_DIR`]. An agent file is written only when its
//! record equals the file's bytes, so a file the user edited is never replaced, merged or removed. A file
//! the seed no longer ships is kept, with a `kept` label. A symbolic link is never written through or deleted.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::brief::{BRIEFS, ROLES};
use crate::profile::{
    BASE_DIR, INSTRUCTIONS_DIR, PLAYBOOKS_DIR, PROFILE_FILE, PROFILES_DIR, SKILLS_DIR,
};
use crate::rules::RULES_DIR;
use crate::seat::parse_agent;

/// The folders under the seed's `profiles/base/` that copy into the agent directory's `base/`.
const BASE_SUBDIRS: [&str; 3] = [SKILLS_DIR, PLAYBOOKS_DIR, INSTRUCTIONS_DIR];

/// The name every shipped principle skill folder starts with. Each one gets a rule link in `rules/`.
const PRINCIPLE_PREFIX: &str = "principle-";

/// The seed folders [`refresh`] replaces.
const REFRESHED: [&str; 6] = [
    ROLES,
    PROFILES_DIR,
    BRIEFS,
    TEXTS_DIR,
    ADAPTERS_DIR,
    TEMPLATES_DIR,
];

/// The folder of shipped prompt text the loader reads at run time, under the seed (`assets/texts/`)
/// and under the agent directory, where a user edits its copy.
pub const TEXTS_DIR: &str = "texts";

/// The seed folder of integration host rows, `hosts.toml`, that `frank init --host` reads.
pub const ADAPTERS_DIR: &str = "adapters";

/// The seed folder of report templates, `<name>.md`, that `lanes.reportTemplates` names.
const TEMPLATES_DIR: &str = "templates";

/// The agent directory's root folder that records the bytes last shipped to each file, at the same
/// relative path as the agent file. [`refresh_shipped`] replaces a file only when its record equals the
/// file's bytes. An empty record marks a file the user has edited: it never equals a real file, so the
/// file stays the user's.
pub const SHIPPED_DIR: &str = ".shipped";

/// What every missing-seat, missing-brief and missing-text error says to do. Plain `frank init` bails
/// while the seed folder is absent, so the second form is the remedy that works then.
pub const INIT_HINT: &str = "run `frank init`, or `frank init --seed-from <checkout>/assets` when the seed folder is missing";

/// Where [`refresh`] stages the new copy, inside the seed so each rename stays on one filesystem.
const STAGING: &str = ".refresh-staging";

/// The prefix of the folder each [`copy_missing`] run builds its units in before renaming them into
/// place. The folder sits in the agent directory's root, which no loader scans, so an interrupted copy
/// leaves nothing a loader reads. Each run names its own folder, so a run never removes another's, and
/// a run removes its own folder on every return, error or not.
const STAGE_DIR: &str = ".init-staging";

/// The one unit [`copy_missing`] builds at a time, inside its run's staging folder.
const STAGED_UNIT: &str = "unit";

/// Numbers the [`copy_missing`] runs of this process, so concurrent runs get different folders.
static STAGE_RUNS: AtomicU64 = AtomicU64::new(0);

/// Numbers the [`write_file`] calls of this process, so overlapping writes get different temp files.
static TEMP_WRITES: AtomicU64 = AtomicU64::new(0);

/// Copies every seed unit the agent directory lacks, and returns one label per unit copied, such as
/// `roles/reviewer`, `briefs/bug-fix.md`, `base/skills/blast-radius` or `profiles/lean`.
///
/// The units are: each entry of `roles/` (a seat folder, or a licence file), each
/// file of `briefs/`, each entry of `profiles/base/{skills,playbooks,instructions}/`, and each folder
/// of `profiles/` other than `base` that holds a `profile.toml`. A unit whose destination already
/// exists is skipped whole, so a seat folder the user holds is never touched, even where it lacks a file the seed has. A seat the
/// user declares in a flat `<agents_dir>/*.md` file, by that file's frontmatter `name`, is skipped
/// too: under one root a folder beats a flat file, so copying the seat would demote the user's own.
/// Seat folders copy into `roles_dir`, the `rolesDir` setting. A missing seed folder copies nothing.
pub fn copy_missing(
    seed: &Path,
    agent_dir: &Path,
    roles_dir: &str,
    agents_dir: &str,
) -> io::Result<Vec<String>> {
    let flat = flat_seat_names(&agent_dir.join(agents_dir))?;
    let stage = agent_dir.join(format!(
        "{STAGE_DIR}-{}-{}",
        std::process::id(),
        STAGE_RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    let outcome = (|| -> io::Result<Vec<String>> {
        remove_path(&stage)?;
        fs::create_dir_all(&stage)?;
        let staged = stage.join(STAGED_UNIT);
        let mut copied = Vec::new();
        for entry in entries(&seed.join(ROLES))? {
            let name = file_name(&entry);
            if entry.is_dir() && flat.contains(&name) {
                continue;
            }
            copy_unit(
                &entry,
                &agent_dir.join(roles_dir).join(&name),
                &agent_dir.join(SHIPPED_DIR).join(roles_dir).join(&name),
                &format!("{roles_dir}/{name}"),
                &staged,
                None,
                &mut copied,
            )?;
        }
        for entry in entries(&seed.join(BRIEFS))? {
            let name = file_name(&entry);
            copy_unit(
                &entry,
                &agent_dir.join(BRIEFS).join(&name),
                &agent_dir.join(SHIPPED_DIR).join(BRIEFS).join(&name),
                &format!("{BRIEFS}/{name}"),
                &staged,
                None,
                &mut copied,
            )?;
        }
        for sub in BASE_SUBDIRS {
            for entry in entries(&seed.join(PROFILES_DIR).join(BASE_DIR).join(sub))? {
                let name = file_name(&entry);
                copy_unit(
                    &entry,
                    &agent_dir.join(BASE_DIR).join(sub).join(&name),
                    &agent_dir.join(SHIPPED_DIR).join(BASE_DIR).join(sub).join(&name),
                    &format!("{BASE_DIR}/{sub}/{name}"),
                    &staged,
                    None,
                    &mut copied,
                )?;
            }
        }
        for entry in entries(&seed.join(PROFILES_DIR))? {
            let name = file_name(&entry);
            // A folder with no profile.toml (`base/`, `factory/`) is not a user profile: it is not installed.
            if name == BASE_DIR || !entry.is_dir() || !entry.join(PROFILE_FILE).is_file() {
                continue;
            }
            copy_unit(
                &entry,
                &agent_dir.join(PROFILES_DIR).join(&name),
                &agent_dir.join(SHIPPED_DIR).join(PROFILES_DIR).join(&name),
                &format!("{PROFILES_DIR}/{name}"),
                &staged,
                Some(PLAYBOOKS_DIR),
                &mut copied,
            )?;
        }
        Ok(copied)
    })();
    let cleaned = remove_path(&stage);
    let copied = outcome?;
    cleaned?;
    Ok(copied)
}

/// The lock file [`seed_if_unseeded`] holds in the agent directory while it seeds.
const SEED_LOCK: &str = ".seed.lock";

/// The marker [`seed_if_unseeded`] writes in the agent directory before it copies and removes after the
/// copy and refresh both finish. Its presence means a seed did not finish, so the next run resumes it.
const SEEDING: &str = ".seeding";

/// Seeds an agent directory that has never been seeded, the way `frank init` does without `--seed-from`:
/// [`copy_missing`], then [`refresh_shipped`]. The directory needs seeding when it holds a [`SEEDING`]
/// marker, or when neither its [`SHIPPED_DIR`] folder nor its `roles_dir` exists. Nothing is done when
/// `seed` is not a folder or the directory is already seeded, and such a directory gets no lock file. A run
/// that finds it needing a seed holds an exclusive lock on `SEED_LOCK` and checks again, so two runs that
/// start together seed it once. A run that crashed partway leaves the marker, and the next run repeats both
/// steps: [`copy_missing`] skips each unit already copied and [`refresh_shipped`] converges on the same files.
pub fn seed_if_unseeded(
    seed: &Path,
    agent_dir: &Path,
    roles_dir: &str,
    agents_dir: &str,
) -> io::Result<()> {
    if !seed.is_dir() || !needs_seed(agent_dir, roles_dir) {
        return Ok(());
    }
    fs::create_dir_all(agent_dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(agent_dir.join(SEED_LOCK))?;
    lock.lock()?;
    if needs_seed(agent_dir, roles_dir) {
        let marker = agent_dir.join(SEEDING);
        fs::write(&marker, [])?;
        copy_missing(seed, agent_dir, roles_dir, agents_dir)?;
        refresh_shipped(seed, agent_dir, roles_dir, agents_dir)?;
        fs::remove_file(&marker)?;
    }
    Ok(())
}

/// Whether the agent directory holds an unfinished seed, or has neither a shipped record folder nor a
/// roles folder.
fn needs_seed(agent_dir: &Path, roles_dir: &str) -> bool {
    exists_here(&agent_dir.join(SEEDING))
        || (!exists_here(&agent_dir.join(SHIPPED_DIR)) && !exists_here(&agent_dir.join(roles_dir)))
}

/// Replaces the seed's `roles`, `profiles`, `briefs`, `texts`, `adapters` and `templates` with copies
/// of the same folders in `from`. A folder `from` lacks becomes empty. When `seed` and `from` are the
/// same directory, nothing changes. `from` must hold at least one of those folders other than
/// `templates`, so a mistyped path is an error and leaves the seed as it was.
pub fn refresh(seed: &Path, from: &Path) -> io::Result<()> {
    if let (Ok(seed_real), Ok(from_real)) = (fs::canonicalize(seed), fs::canonicalize(from))
        && seed_real == from_real
    {
        return Ok(());
    }
    // `templates` alone does not make a seed: refreshing from such a folder would empty the others.
    if !REFRESHED
        .iter()
        .filter(|name| **name != TEMPLATES_DIR)
        .any(|name| from.join(name).is_dir())
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} has no {ROLES}, {PROFILES_DIR}, {BRIEFS}, {TEXTS_DIR} or {ADAPTERS_DIR} folder, so it is not a seed",
                from.display()
            ),
        ));
    }
    fs::create_dir_all(seed)?;
    let staging = seed.join(STAGING);
    remove_path(&staging)?;
    for name in REFRESHED {
        copy_dir(&from.join(name), &staging.join(name))?;
    }
    for name in REFRESHED {
        let target = seed.join(name);
        let old = seed.join(format!(".{name}.old"));
        remove_path(&old)?;
        if exists_here(&target) {
            fs::rename(&target, &old)?;
        }
        fs::rename(staging.join(name), &target)?;
        remove_path(&old)?;
    }
    remove_path(&staging)
}

/// What [`refresh_shipped`] did: one label per file it copied or updated, one `kept <path>: ...` label
/// per file it left alone (a file the user edited, a symbolic link, or a file the seed no longer ships),
/// and each agent file that differs from the seed and was left alone, as (agent file, seed file).
pub struct Shipped {
    pub labels: Vec<String>,
    pub kept: Vec<(PathBuf, PathBuf)>,
}

/// Refreshes the shipped files in the agent directory from the seed, one file at a time. The files
/// are each seat file (agent `roles_dir/`, except a seat the flat `agents_dir` file of the same name
/// declares, as [`copy_missing`] also skips it), each `profiles/base/{skills,playbooks,instructions}`
/// file (agent `base/<sub>/`) and each `texts` file (agent `texts/`). The installer never merges a
/// file and never deletes one. Per file: a missing agent file is copied with its record and labelled
/// `copied`. A symbolic link is kept. With no record, an agent file equal to the seed gets the record,
/// and any other is kept. With a record equal to the agent file, the file is replaced by the seed's
/// bytes, the record advances, and it is labelled `updated` (a file equal to the seed is left alone).
/// With a record that differs from the agent file, the user edited the file, so it is theirs for good:
/// the record is emptied (the marker, which never equals a real file) if it is not already, and the
/// agent file is kept when it differs from the seed. A user takes the shipped copy back by deleting the
/// agent file. A file the seed no longer ships is kept, record and file both, with a `kept` label.
/// Each write goes through a temp file in the same folder, then a rename.
pub fn refresh_shipped(
    seed: &Path,
    agent_dir: &Path,
    roles_dir: &str,
    agents_dir: &str,
) -> io::Result<Shipped> {
    let flat = flat_seat_names(&agent_dir.join(agents_dir))?;
    let mut trees: Vec<(PathBuf, PathBuf)> = vec![(seed.join(ROLES), PathBuf::from(roles_dir))];
    trees.extend(BASE_SUBDIRS.iter().map(|sub| {
        (
            seed.join(PROFILES_DIR).join(BASE_DIR).join(sub),
            PathBuf::from(BASE_DIR).join(sub),
        )
    }));
    trees.push((seed.join(TEXTS_DIR), PathBuf::from(TEXTS_DIR)));
    let mut shipped = Shipped {
        labels: Vec::new(),
        kept: Vec::new(),
    };
    for (tree, prefix) in &trees {
        let mut rels = Vec::new();
        shipped_files(tree, Path::new(""), &mut rels)?;
        for rel in rels {
            let flat_seat = prefix.as_path() == Path::new(roles_dir)
                && rel
                    .iter()
                    .next()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| flat.contains(name));
            if flat_seat {
                continue;
            }
            refresh_one(
                &tree.join(&rel),
                &prefix.join(&rel),
                agent_dir,
                &mut shipped,
            )?;
        }
    }
    for (tree, prefix) in &trees {
        let mut recorded = Vec::new();
        shipped_files(
            &agent_dir.join(SHIPPED_DIR).join(prefix),
            Path::new(""),
            &mut recorded,
        )?;
        for rel in recorded {
            retire_recorded(tree, prefix, &rel, agent_dir, &mut shipped);
        }
    }
    link_principle_rules(seed, agent_dir, &mut shipped)?;
    Ok(shipped)
}

/// Links each shipped `principle-*` skill from `rules/` to its `SKILL.md`, so the rule and the skill
/// are one file. A missing link is created; a symbolic link is pointed at the shipped skill when it
/// points elsewhere. A regular file at the rule's path is the user's own rule: it is left whole and
/// labelled `kept` with its path.
fn link_principle_rules(seed: &Path, agent_dir: &Path, shipped: &mut Shipped) -> io::Result<()> {
    for skill in entries(&seed.join(PROFILES_DIR).join(BASE_DIR).join(SKILLS_DIR))? {
        let name = file_name(&skill);
        if !(skill.join("SKILL.md").is_file() && name.starts_with(PRINCIPLE_PREFIX)) {
            continue;
        }
        let rule_rel = Path::new(RULES_DIR).join(format!("{name}.md"));
        let dst = agent_dir.join(&rule_rel);
        let target = Path::new("..")
            .join(BASE_DIR)
            .join(SKILLS_DIR)
            .join(&name)
            .join("SKILL.md");
        if !exists_here(&dst) {
            symlink_at(&dst, &target)?;
            shipped
                .labels
                .push(format!("linked {}", rule_rel.display()));
        } else if fs::symlink_metadata(&dst).is_ok_and(|meta| meta.file_type().is_symlink()) {
            if fs::read_link(&dst).is_ok_and(|current| current == target) {
                continue;
            }
            symlink_at(&dst, &target)?;
            shipped
                .labels
                .push(format!("relinked {}", rule_rel.display()));
        } else {
            shipped.labels.push(format!(
                "kept {}: your own rule, not a link to the shipped skill; left in place",
                rule_rel.display()
            ));
        }
    }
    Ok(())
}

/// Makes a symbolic link at `dst` that points at `target`, through a temp link beside it, then renames
/// it over `dst`. Any link or file already at `dst` is replaced by the rename.
fn symlink_at(dst: &Path, target: &Path) -> io::Result<()> {
    let parent = dst.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| named(parent, error))?;
    let temp = parent.join(format!(
        ".{}.{}.{}.frank-tmp",
        file_name(dst),
        std::process::id(),
        TEMP_WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) =
        std::os::unix::fs::symlink(target, &temp).and_then(|()| fs::rename(&temp, dst))
    {
        remove_path(&temp).ok();
        return Err(named(dst, error));
    }
    Ok(())
}

/// Reports one recorded file the seed no longer ships as kept, and touches neither the file nor its
/// record: the installer deletes no agent file. A file already gone has nothing to report.
fn retire_recorded(
    tree: &Path,
    prefix: &Path,
    rel: &Path,
    agent_dir: &Path,
    shipped: &mut Shipped,
) {
    if exists_here(&tree.join(rel)) {
        return;
    }
    let agent_rel = prefix.join(rel);
    if !exists_here(&agent_dir.join(&agent_rel)) {
        return;
    }
    shipped.labels.push(format!(
        "kept {}: no longer shipped by the seed; left in place",
        agent_rel.display()
    ));
}

/// The files the seed's shipped trees hold, relative to `root`, in sorted order.
pub(crate) fn shipped_files(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in entries(&root.join(rel))? {
        let child = rel.join(file_name(&entry));
        if entry.is_dir() {
            shipped_files(root, &child, out)?;
        } else {
            out.push(child);
        }
    }
    Ok(())
}

/// Applies the refresh rule to one file. `agent_rel` is the file's path under the agent directory,
/// which is also its path under [`SHIPPED_DIR`] for the record. The agent file is written only when
/// its record equals its bytes; a file the user edited (its record differs) is never written, merged
/// or removed. An empty record is the marker of such an edit and never equals a real file.
fn refresh_one(
    src: &Path,
    agent_rel: &Path,
    agent_dir: &Path,
    shipped: &mut Shipped,
) -> io::Result<()> {
    let dst = agent_dir.join(agent_rel);
    let record = agent_dir.join(SHIPPED_DIR).join(agent_rel);
    let seed_bytes = fs::read(src).map_err(|error| named(src, error))?;
    let mode = fs::metadata(src)
        .map_err(|error| named(src, error))?
        .permissions();
    if fs::symlink_metadata(&dst).is_ok_and(|meta| meta.file_type().is_symlink()) {
        shipped.kept.push((dst, src.to_path_buf()));
        return Ok(());
    }
    if !exists_here(&dst) {
        write_file(&dst, &seed_bytes, &mode)?;
        write_file(&record, &seed_bytes, &mode)?;
        shipped
            .labels
            .push(format!("copied {}", agent_rel.display()));
        return Ok(());
    }
    let agent_bytes = fs::read(&dst).map_err(|error| named(&dst, error))?;
    let Some(record_bytes) = read_optional(&record)? else {
        if agent_bytes == seed_bytes {
            write_file(&record, &seed_bytes, &mode)?;
        } else {
            shipped.kept.push((dst, src.to_path_buf()));
        }
        return Ok(());
    };
    if record_bytes.is_empty() || record_bytes != agent_bytes {
        if !record_bytes.is_empty() {
            write_file(&record, &[], &mode)?;
        }
        if agent_bytes != seed_bytes {
            shipped.kept.push((dst, src.to_path_buf()));
        }
        return Ok(());
    }
    if agent_bytes == seed_bytes {
        return Ok(());
    }
    write_file(&dst, &seed_bytes, &mode)?;
    write_file(&record, &seed_bytes, &mode)?;
    shipped
        .labels
        .push(format!("updated {}", agent_rel.display()));
    Ok(())
}

/// The bytes at `path`, or `None` when nothing is there.
fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(named(path, error)),
    }
}

/// Writes `bytes` to `path` through a temp file beside it, then renames it into place. The file gets
/// `mode`, the shipped file's permissions, so a shipped script stays executable. A symbolic link at
/// `path` is refused, not written through or replaced, so the user's link keeps its target.
pub(crate) fn write_file(path: &Path, bytes: &[u8], mode: &fs::Permissions) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is a symbolic link; refusing to write through it",
                path.display()
            ),
        ));
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| named(parent, error))?;
    let temp = parent.join(format!(
        ".{}.{}.{}.frank-tmp",
        file_name(path),
        std::process::id(),
        TEMP_WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::write(&temp, bytes).and_then(|()| fs::set_permissions(&temp, mode.clone()));
    if let Err(error) = written.and_then(|()| fs::rename(&temp, path)) {
        remove_path(&temp).ok();
        return Err(named(path, error));
    }
    Ok(())
}

/// The entries directly under `dir`, sorted. A missing directory has none.
fn entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for entry in read {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

/// The seat names the flat `<agents_dir>/*.md` files declare. The loader names a flat seat by its
/// frontmatter `name`, not by its file name, so this reads the same way. A file that does not read
/// or parse names nothing here; the loader reports it when it loads the seats.
fn flat_seat_names(dir: &Path) -> io::Result<HashSet<String>> {
    let mut names = HashSet::new();
    for path in entries(dir)? {
        if !(path.extension().is_some_and(|ext| ext == "md") && path.is_file()) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let mut ignored = Vec::new();
        if let Ok(agent) = parse_agent(&text, &path.display().to_string(), &mut ignored) {
            names.insert(agent.name);
        }
    }
    Ok(names)
}

/// The same error kind as `error`, with `path` named in its message.
pub(crate) fn named(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether anything sits at `path`, a file, a folder or a link, dangling links included.
fn exists_here(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Removes whatever sits at `path`, and does nothing when nothing does.
fn remove_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Copies one unit to `dst` unless `dst` already exists, and records `label` when it copies. The
/// copy is built at `staged` and renamed into place, so a failed copy never leaves a half-written unit
/// that a later run would skip. An interrupted process can leave its staging folder, which no loader reads. `skip`
/// names a child of a folder unit that is left out of the copy.
///
/// `record` is the unit's shipped record under [`SHIPPED_DIR`]. A unit copied here was absent, so a
/// record left for it is stale: it is forgotten before the rename, and the following [`refresh_shipped`]
/// records the copied bytes, so the unit keeps receiving shipped updates. A unit skipped above keeps its
/// record.
fn copy_unit(
    src: &Path,
    dst: &Path,
    record: &Path,
    label: &str,
    staged: &Path,
    skip: Option<&str>,
    copied: &mut Vec<String>,
) -> io::Result<()> {
    if exists_here(dst) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_path(staged)?;
    let result = if src.is_dir() {
        copy_dir(src, staged)
    } else {
        fs::copy(src, staged).map(|_| ())
    };
    let result = result.and_then(|()| match skip {
        Some(child) => remove_path(&staged.join(child)),
        None => Ok(()),
    });
    if let Err(error) = result {
        remove_path(staged).ok();
        return Err(error);
    }
    forget_record(record, skip)?;
    fs::rename(staged, dst)?;
    copied.push(label.to_owned());
    Ok(())
}

/// Removes the shipped record at `record` for a unit being copied. A folder unit's record is a folder,
/// removed whole, except the `skip` child: that child is not copied, so its record stays.
fn forget_record(record: &Path, skip: Option<&str>) -> io::Result<()> {
    let is_folder = fs::symlink_metadata(record).is_ok_and(|meta| meta.is_dir());
    match skip {
        Some(child) if is_folder => {
            for entry in entries(record)? {
                if file_name(&entry) != child {
                    remove_path(&entry)?;
                }
            }
            Ok(())
        }
        _ => remove_path(record),
    }
}

/// Copies the tree at `src` to `dst`, creating `dst` even when `src` is missing or empty.
fn copy_dir(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in entries(src)? {
        let target = dst.join(file_name(&entry));
        if entry.is_dir() {
            copy_dir(&entry, &target)?;
        } else {
            fs::copy(&entry, &target)?;
        }
    }
    Ok(())
}
