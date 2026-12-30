//! Where session files live and how they are named: the session directories, the file names, the
//! sanitized names and titles, the `.landed-base` sidecar, and the header and info reads of a file.

use super::*;
use crate::session::store_caps::{
    COMPRESSED_SUFFIX, PLAIN_SUFFIX, is_transcript, read_transcript, read_transcript_head,
};

/// `<sessions_root>/--<cwd>--`: the cwd without its leading separator, with `/`, `\`, and `:`
/// replaced by `-`. The cwd only names the directory; no session is filtered by it.
pub fn default_session_dir(cwd: &str, sessions_root: &Path) -> PathBuf {
    let encoded = cwd
        .strip_prefix(['/', '\\'])
        .unwrap_or(cwd)
        .replace(['/', '\\', ':'], "-");
    sessions_root.join(format!("--{encoded}--"))
}

/// The folders that hold the sessions of the project at `own`: `own` first, then every other
/// `root/--Y--` folder where a real path that encodes to `Y` is a symlink whose canonical target
/// encodes to `own`'s name. Each such symlink proves its folder belongs to this project, so every
/// linked folder is taken, sorted by name with no duplicates. The walk descends only along the
/// prefixes that match `Y`, never from `/`. When `own` is not named `--...--`, or no folder links
/// to it, the result is `[own]`.
pub fn linked_session_dirs(root: &Path, own: &Path) -> Vec<PathBuf> {
    let Some(own_encoded) = own
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(encoded_folder_name)
    else {
        return vec![own.to_path_buf()];
    };
    let mut linked: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            let name = entry.file_name();
            name.to_str()
                .and_then(encoded_folder_name)
                .is_some_and(|encoded| encoded != own_encoded && linked_to(encoded, own_encoded))
        })
        .map(|entry| entry.path())
        .collect();
    linked.sort();
    std::iter::once(own.to_path_buf()).chain(linked).collect()
}

/// The `Y` in a folder named `--Y--`, or `None` for any other name.
fn encoded_folder_name(name: &str) -> Option<&str> {
    name.strip_prefix("--")?.strip_suffix("--")
}

/// The cwd as a folder name: [`default_session_dir`]'s encoding, without the `--` wrapping.
fn encoded_cwd(cwd: &str) -> String {
    cwd.strip_prefix(['/', '\\'])
        .unwrap_or(cwd)
        .replace(['/', '\\', ':'], "-")
}

/// Whether a real path that `encoded` names is a symlink whose canonical target encodes to
/// `own_encoded`.
fn linked_to(encoded: &str, own_encoded: &str) -> bool {
    let parts: Vec<&str> = encoded.split('-').collect();
    let mut paths = Vec::new();
    walk_encoding(Path::new("/"), &parts, 0, &mut paths);
    paths.iter().any(|old| {
        fs::symlink_metadata(old).is_ok_and(|meta| meta.file_type().is_symlink())
            && fs::canonicalize(old).is_ok_and(|resolved| {
                resolved
                    .to_str()
                    .is_some_and(|text| encoded_cwd(text) == own_encoded)
            })
    })
}

/// Every existing path under `dir` whose components, joined by `-`, are `parts[from..]`. A
/// component may hold `-` itself, so each run of parts is tried as one component, and only real
/// directories (a symlink to one included) are walked. Reads directory entries only.
fn walk_encoding(dir: &Path, parts: &[&str], from: usize, found: &mut Vec<PathBuf>) {
    if from == parts.len() {
        found.push(dir.to_path_buf());
        return;
    }
    for end in from + 1..=parts.len() {
        let name = parts[from..end].join("-");
        if name.is_empty() {
            continue;
        }
        let next = dir.join(name);
        if next.is_dir() {
            walk_encoding(&next, parts, end, found);
        }
    }
}

/// The deepest subdirectory level [`session_dirs`] descends to.
const SESSION_WALK_DEPTH: usize = 4;

/// `root` and its subdirectories, descending at most [`SESSION_WALK_DEPTH`] levels, the child
/// transcript directories included: a directory named like the session file beside it holds that
/// session's child transcripts, and each child's calls are indexed from its own file, while the
/// copies the parent journals hold are counted only when no origin row exists ([`metrics::copies::is_copied`]).
pub fn session_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        if !dir.is_dir() {
            continue;
        }
        if depth < SESSION_WALK_DEPTH {
            for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    pending.push((entry.path(), depth + 1));
                }
            }
        }
        dirs.push(dir);
    }
    Ok(dirs)
}

/// The directories the `/resume` picker's all-projects scope reads: `current` first, then every
/// other directory under `root`, sorted by name. When `root` is `current` itself, that is `[current]`.
pub fn project_session_dirs(root: &Path, current: &Path) -> Vec<PathBuf> {
    if root == current {
        return vec![current.to_path_buf()];
    }
    let mut others: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path != current)
        .collect();
    others.sort();
    std::iter::once(current.to_path_buf())
        .chain(others)
        .collect()
}

/// Validates a session name and returns it unchanged. Refuses an empty name, one longer than
/// `max_len` bytes, `.`, `..`, any name containing `..`, `/`, `\` or NUL, a leading `.`, and a
/// name with no ASCII alphanumeric. The error names the refused input.
/// Source: old Frank `crates/frank_session/src/sessions.rs:278-317`.
pub fn sanitize_session_name(name: &str, max_len: usize) -> Result<String, String> {
    if name.is_empty() {
        return Err("session name is empty".to_owned());
    }
    if name.len() > max_len {
        return Err(format!(
            "session name is longer than {max_len} bytes: {name:?}"
        ));
    }
    if name.contains("..") || name.contains(['/', '\\', '\0']) {
        return Err(format!(
            "session name has a path separator or '..': {name:?}"
        ));
    }
    if name.starts_with('.') {
        return Err(format!("session name starts with '.': {name:?}"));
    }
    if !name.bytes().any(|byte| byte.is_ascii_alphanumeric()) {
        return Err(format!(
            "session name needs an ASCII alphanumeric: {name:?}"
        ));
    }
    Ok(name.to_owned())
}

/// Makes a session title one line and caps it at `max_chars` characters. CR and LF runs become one
/// space, the ends are trimmed, and a blank title is refused.
/// Source: old Frank `crates/frank_session/src/titles.rs`.
pub fn sanitize_session_title(text: &str, max_chars: usize) -> Result<String, String> {
    let title: String = flatten_breaks(text).chars().take(max_chars).collect();
    let title = title.trim_end().to_owned();
    if title.is_empty() {
        return Err(format!("session title is blank: {text:?}"));
    }
    Ok(title)
}

/// The run-start record the session's first tool build wrote, in the sidecar beside the session
/// file (`<stem>.landed-base`, one file `delete_session_files` removes with the session): the land
/// line's tip (empty when it did not resolve), then optional lines with the git common dir and the
/// checked-out branch ref. A lane
/// chat rebuild or resume reads it back instead of re-reading git, so a lane that landed its own
/// work mid-run is not refused AlreadyLanded when its chat rebuilds. `None` only when the
/// sidecar is absent or unreadable; a present empty sidecar reads back as `Some("")`, the record
/// that nothing resolved at the run's start.
pub fn read_landed_base(session_file: &Path) -> Option<String> {
    let sidecar = landed_base_path(session_file)?;
    // A present empty sidecar reads back as an empty record: it says nothing resolved at the
    // run's start, which a later build must not overwrite with a fresh resolve. Only the end is
    // trimmed: a leading newline is an empty sha line.
    Some(fs::read_to_string(sidecar).ok()?.trim_end().to_owned())
}

/// Persists the run-start record `base` (sha line, then optional common dir and branch ref lines;
/// `None` writes it empty) as the session's landed-base sidecar. The first build writes it; every
/// later build reads it.
pub fn write_landed_base(session_file: &Path, base: Option<&str>) -> Result<()> {
    let Some(sidecar) = landed_base_path(session_file) else {
        return Ok(());
    };
    frank_fs::durable_write::durable_write_private(&sidecar, base.unwrap_or("").as_bytes())
        .with_context(|| format!("writing {}", sidecar.display()))
}

fn landed_base_path(session_file: &Path) -> Option<PathBuf> {
    let stem = session_file.file_stem()?.to_str()?;
    Some(session_file.with_file_name(format!("{stem}.landed-base")))
}

pub(super) fn session_file_path(dir: &Path, header: &SessionHeader) -> PathBuf {
    let timestamp = session_timestamp_name(&header.timestamp);
    dir.join(format!("{timestamp}_{}.jsonl", header.id))
}

/// The timestamp as a file name holds it: `:` and `.` become `-`. [`session_file_path`] and the
/// handoff note names (`session::handoff_note::file_name`) both escape the same way.
pub(crate) fn session_timestamp_name(timestamp: &str) -> String {
    timestamp.replace([':', '.'], "-")
}

/// Whether `name` is shaped like a name [`session_file_path`] writes: `<timestamp>_<id>.jsonl`,
/// where the header's timestamp starts with a digit and holds no `_`. Another `.jsonl` beside the
/// sessions, such as the children ledger `agents.jsonl`, is not a session file.
pub fn is_session_file_name(name: &str) -> bool {
    session_file_name_id(name).is_some()
}

/// The id part of a name shaped as [`is_session_file_name`] describes.
fn session_file_name_id(name: &str) -> Option<&str> {
    name.strip_suffix(COMPRESSED_SUFFIX)
        .or_else(|| name.strip_suffix(PLAIN_SUFFIX))
        .and_then(|stem| stem.split_once('_'))
        .filter(|(timestamp, id)| {
            timestamp.starts_with(|c: char| c.is_ascii_digit()) && !id.is_empty()
        })
        .map(|(_, id)| id)
}

/// The transcript files in `dir`, plain or compressed, with their modified times, most recently
/// modified first. A file without a modified time, or that is not a regular file, is skipped.
pub fn jsonl_files(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    jsonl_files_named(dir, |_| true)
}

/// [`jsonl_files`] narrowed to the file names `keep` accepts. A name ruled out is never stat'd. The
/// one scan of a session directory.
fn jsonl_files_named(dir: &Path, keep: impl Fn(&OsStr) -> bool) -> Vec<(PathBuf, SystemTime)> {
    let mut files: Vec<(PathBuf, SystemTime)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            is_transcript(&name.to_string_lossy()) && keep(&name)
        })
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let is_file = meta.is_file()
                || (meta.file_type().is_symlink()
                    && fs::metadata(entry.path()).is_ok_and(|m| m.is_file()));
            if !is_file {
                return None;
            }
            Some((entry.path(), meta.modified().ok()?))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.1));
    files
}

/// The transcript file paths directly in `dir`, plain or compressed, in directory order. Reads
/// names only: no file is opened.
pub fn transcript_paths(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| is_transcript(&entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .collect()
}

/// The session files in `dir` with their headers, most recently modified first. A file with no
/// valid header is skipped.
pub(super) fn session_files(dir: &Path) -> impl Iterator<Item = (PathBuf, SessionHeader)> {
    jsonl_files(dir)
        .into_iter()
        .filter_map(|(path, _)| read_header(&path).map(|header| (path, header)))
}

/// [`session_files`] narrowed by name to the files that can belong to session `id`: a session file
/// name must hold exactly `id`, and any other name is kept. A name ruled out is never stat'd or
/// opened.
pub(super) fn session_files_for(
    dir: &Path,
    id: &str,
) -> impl Iterator<Item = (PathBuf, SessionHeader)> {
    jsonl_files_named(dir, |name| {
        name.to_str()
            .and_then(session_file_name_id)
            .is_none_or(|named| named == id)
    })
    .into_iter()
    .filter_map(|(path, _)| read_header(&path).map(|header| (path, header)))
}

/// The header on a file's first non-blank line, when it has one.
pub fn read_header(path: &Path) -> Option<SessionHeader> {
    let line = read_transcript_head(path).ok()??;
    serde_json::from_str::<SessionHeader>(&line)
        .ok()
        .filter(|header| header.kind == "session")
}

pub(crate) fn session_info(path: &Path, header: SessionHeader) -> Option<SessionInfo> {
    let bytes = read_transcript(path).ok()?;
    // The row describes the file after its migration, so a pi v1/v2 file lists its real messages
    // on the first listing instead of an empty preview.
    let bytes = migrate_pi_session_lines(&bytes)
        .ok()
        .flatten()
        .unwrap_or(bytes);
    let content = String::from_utf8_lossy(&bytes);
    let entries: Vec<SessionEntry> = content
        .lines()
        .skip(1)
        .filter_map(|line| parse_entry(line).ok())
        .collect();
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(info_from_entries(path, header, &entries, modified))
}

/// The first message of a session that holds none.
pub(crate) const NO_MESSAGES: &str = "(no messages)";

/// The row for a file already read: `entries` are its entries in file order and `modified` its
/// mtime. Reads nothing.
pub(crate) fn info_from_entries<'a>(
    path: &Path,
    header: SessionHeader,
    entries: impl IntoIterator<Item = &'a SessionEntry>,
    modified: SystemTime,
) -> SessionInfo {
    let mut message_count = 0;
    let mut first_message = None;
    let mut has_conversation = false;
    for entry in entries {
        has_conversation |= kind_of(entry).is_conversation();
        match entry {
            SessionEntry::Message(entry) => {
                message_count += 1;
                if first_message.is_none()
                    && let Message::User(user) = &entry.message
                {
                    first_message = Some(user_message_text(&user.content));
                }
            }
            SessionEntry::BashExecution(entry) if !entry.run.exclude_from_context => {
                message_count += 1;
                first_message.get_or_insert_with(|| entry.run.model_text());
            }
            _ => {}
        }
    }
    let kind = classify(&header, has_conversation);
    let modified: DateTime<Utc> = modified.into();
    SessionInfo {
        path: path.display().to_string(),
        id: header.id,
        created: header.timestamp,
        modified: modified.to_rfc3339_opts(SecondsFormat::Millis, true),
        message_count,
        first_message: first_message.unwrap_or_else(|| NO_MESSAGES.to_owned()),
        kind,
    }
}

pub fn millis_from_iso8601(timestamp: &str) -> u64 {
    DateTime::parse_from_rfc3339(timestamp).map_or(0, |time| {
        u64::try_from(time.timestamp_millis()).unwrap_or(0)
    })
}

