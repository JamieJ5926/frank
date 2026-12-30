//! Cross-call cache behind `brief_check::known_lanes`: a length/mtime/content-hash fingerprint
//! of everything the fill reads, the entry store, and the append merge for rows appended since
//! a fill.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use frank_archive::session_archive::LaneRecord;

use super::brief_check::{
    KnownLane, LaneAim, REPEAT_WINDOW_DAYS, git, goal_of, known_lanes_uncached, target_paths,
};

/// The lines of a lane transcript the brief reader keeps: a session file's first user message is its
/// brief, which sits in the first few lines, and a running interview can be tens of megabytes.
const LANE_BRIEF_LINES: usize = 40;

/// One small file's cache fingerprint: length, last-modified time and an FNV-1a hash of its
/// whole content; a missing file is `(0, None, 0)`. Length+mtime alone miss a same-length,
/// same-mtime rewrite, which a ref file can do when a branch is updated in place within one
/// clock tick; these files hold a sha line or two, so hashing them whole costs nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    mtime: Option<SystemTime>,
    hash: u64,
}

/// A dormant transcript's stamp: length and last-modified time only. These files can be tens
/// of megabytes, so unlike the small ref files they are never content-hashed per call; the
/// length catches a same-mtime append that mtime alone missed.
pub(super) type DormantFingerprint = (u64, Option<SystemTime>);

/// How much of a TSV's head and tail a `TsvFingerprint` hashes.
const TSV_HEAD_BYTES: u64 = 64 * 1024;
const TSV_TAIL_BYTES: u64 = 64 * 1024;

/// One TSV's cache fingerprint: length, last-modified time and FNV-1a hashes of its first
/// `TSV_HEAD_BYTES` and last `TSV_TAIL_BYTES` bytes, so an in-place rewrite at the same length
/// anywhere in those ranges moves it while a pure append is still recognisable by length growth
/// alone (see `try_merge_known_lanes`). A rewrite outside those ranges that keeps length and
/// mtime is served stale until something forces a refill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TsvFingerprint {
    len: u64,
    mtime: Option<SystemTime>,
    head_hash: u64,
    tail_hash: u64,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn read_range(path: &Path, from: u64, to: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; usize::try_from(to.checked_sub(from)?).ok()?];
    let mut read = 0;
    while read < buf.len() {
        match file.read(&mut buf[read..]) {
            Ok(0) => return None,
            Ok(n) => read += n,
            Err(_) => return None,
        }
    }
    Some(buf)
}

fn tsv_fingerprint(path: &Path) -> TsvFingerprint {
    let Ok(metadata) = std::fs::metadata(path) else {
        return TsvFingerprint {
            len: 0,
            mtime: None,
            head_hash: 0,
            tail_hash: 0,
        };
    };
    let len = metadata.len();
    let tail_start = len.saturating_sub(TSV_TAIL_BYTES);
    let tail_hash =
        read_range(path, tail_start, len).map_or(u64::MAX ^ len, |bytes| fnv1a(&bytes));
    let head_end = len.min(TSV_HEAD_BYTES);
    let head_hash = read_range(path, 0, head_end).map_or(u64::MAX ^ len, |bytes| fnv1a(&bytes));
    TsvFingerprint {
        len,
        mtime: metadata.modified().ok(),
        head_hash,
        tail_hash,
    }
}

/// Everything `known_lanes_uncached` reads, stat-only (except the small symbolic-ref and
/// ref-file reads): both TSVs, the trunk ref file plus, for a `HEAD`-ending trunk, its symbolic
/// target and target file, `packed-refs`, and for a `HEAD` trunk the worktree `HEAD` file and
/// its symbolic target. `packed-refs` is fingerprinted (length, mtime, content hash) because a
/// packed trunk update that never touches the loose ref file must still miss the cache:
/// `git rev-list <trunk>` reads it. Nothing else: a writer's own new branch must not move the
/// fingerprint, because its TSV append already serves it through the merge. Accepted: a
/// branch created for a pre-existing row, or objects fetched, without a TSV or trunk change
/// is served stale until something forces a refill. An incomplete fill caches too, its
/// running lanes' transcript stamps kept in the dormant list; a hit also requires returned
/// transcripts to exist and settled skipped ones to stay absent.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KnownLanesFingerprint {
    tsvs: [TsvFingerprint; 2],
    trunk_ref: FileFingerprint,
    trunk_target: Option<(String, FileFingerprint)>,
    packed_refs: FileFingerprint,
    worktree_head: FileFingerprint,
    worktree_head_target: Option<(String, FileFingerprint)>,
}

/// Key of `known_lanes_cache`: agent dir, repository, the trunk ref string
/// (`frank_settings::land::trunk_ref`), because a settings change that moved the trunk would
/// otherwise let the landed upgrade of a cached fill serve under the wrong trunk (the 14-day
/// cutoff needs no key part: `in_window` applies it), and the repo's `.git`
/// kind (`dot_git_kind`), because plain -> dangling symlink turns a cached plain fill's
/// `Ok([])` into a fresh fill's refusal; a normal repo keeps one kind, so hits are unaffected.
type KnownLanesCacheKey = (PathBuf, PathBuf, String, DotGitKind);

/// One cache entry: the fill's fingerprint, its lanes, the transcripts of the lanes it
/// returned (each to still exist), the transcripts of settled lanes skipped for want of an
/// mtime (each to stay absent), and running lanes left out for want of a transcript that
/// does not exist yet, or by the window, with their transcript stamp at fill (length+mtime; a hit or merge requires each stamp unchanged, else
/// an append that made one recent would be served wrong). See `known_lanes_uncached`.
#[derive(Clone)]
struct KnownLanesEntry {
    fingerprint: KnownLanesFingerprint,
    lanes: Vec<KnownLane>,
    transcripts: Vec<PathBuf>,
    absent_transcripts: Vec<PathBuf>,
    dormant_transcripts: Vec<(PathBuf, DormantFingerprint)>,
}

/// The cross-call `known_lanes` cache. Process-static by design: every `task` spawn in this
/// process would otherwise re-read the TSVs, every recent lane's transcript brief, and run
/// the git subprocesses `known_lanes_uncached` runs.
fn known_lanes_cache() -> &'static Mutex<HashMap<KnownLanesCacheKey, KnownLanesEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<KnownLanesCacheKey, KnownLanesEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_fingerprint(path: &Path) -> FileFingerprint {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let len = metadata.len();
            // Whole-file hash: ref files hold a sha line or two. `packed-refs` is the one
            // larger case; its changes are rare enough that hashing it per call still beats
            // running the git subprocesses a refill spawns, and a read failure folds the
            // length in instead of pretending the content is known.
            let hash = std::fs::read(path).map_or(u64::MAX ^ len, |bytes| fnv1a(&bytes));
            FileFingerprint {
                len,
                mtime: metadata.modified().ok(),
                hash,
            }
        }
        Err(_) => FileFingerprint {
            len: 0,
            mtime: None,
            hash: 0,
        },
    }
}

fn empty_file_fingerprint() -> FileFingerprint {
    FileFingerprint {
        len: 0,
        mtime: None,
        hash: 0,
    }
}

/// The directory `lanes_tsv_records_since` reads the lane TSVs from, resolved the same way it
/// resolves it: `daemon.dir` under the agent dir, falling back to `<agent_dir>/daemon`.
fn lanes_tsv_dir(agent_dir: &Path, settings: &frank_settings::Settings) -> PathBuf {
    let daemon = settings.get::<frank_settings::daemon::DaemonSettings>();
    frank_fs::path_utils::resolve_under(agent_dir, &daemon.dir, "daemon", "daemon.dir")
        .unwrap_or_else(|_| agent_dir.join("daemon"))
}

/// What one ancestor's `.git` entry is, without following it (`symlink_metadata`): a
/// dangling symlink reads `Symlink`, never `Absent`, so the walk stops there instead of
/// silently climbing to a parent repository.
fn dot_git_entry(ancestor: &Path) -> Option<(PathBuf, DotGitKind)> {
    let dot_git = dot_git_path(ancestor);
    let file_type = dot_git.symlink_metadata().ok()?.file_type();
    if file_type.is_dir() {
        return Some((dot_git, DotGitKind::Dir));
    }
    if file_type.is_file() {
        return Some((dot_git, DotGitKind::File));
    }
    if file_type.is_symlink() {
        return Some((dot_git, DotGitKind::Symlink));
    }
    Some((dot_git, DotGitKind::Other))
}

/// Resolve a symlinked `.git` once, to the dir it names; `None` when dangling or unresolvable.
fn resolve_symlinked_git_dir(dot_git: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(dot_git).ok()?;
    let resolved = if target.is_absolute() {
        target
    } else {
        dot_git.parent()?.join(target)
    };
    resolved.is_dir().then_some(resolved)
}

/// The worktree git dir and the common git dir of the checkout at `repo`, found by walking up to
/// its `.git` entry rather than by asking git: the fingerprint runs on every call, so it spawns
/// nothing. The entry is classified by `symlink_metadata` (never followed blindly): a dir is the
/// git dir (its `commondir` file names the common dir); a file is a worktree/submodule `gitdir:`
/// link; a symlink resolves once to the dir it names. A dangling symlink, an unreadable or
/// unparseable file, or any other entry stops the walk with `None`: that ancestor holds a
/// `.git` entry, so climbing to a parent repository would name a different repository's dirs.
/// A bare repository the checkout itself is both dirs. `None` outside any repository.
fn git_dirs_of(repo: &Path) -> Option<(PathBuf, PathBuf)> {
    for ancestor in repo.ancestors() {
        let Some((dot_git, kind)) = dot_git_entry(ancestor) else {
            continue;
        };
        return match kind {
            DotGitKind::Dir => Some((dot_git.clone(), common_dir_of(&dot_git))),
            DotGitKind::File => {
                let text = std::fs::read_to_string(&dot_git).ok()?;
                let target = text.trim().strip_prefix("gitdir:")?.trim();
                let git_dir = if Path::new(target).is_absolute() {
                    PathBuf::from(target)
                } else {
                    ancestor.join(target)
                };
                let common = common_dir_of(&git_dir);
                Some((git_dir, common))
            }
            DotGitKind::Symlink => resolve_symlinked_git_dir(&dot_git)
                .map(|git_dir| (git_dir.clone(), common_dir_of(&git_dir))),
            _ => None,
        };
    }
    (repo.join("refs/heads").is_dir() || repo.join("packed-refs").exists())
        .then(|| (repo.to_path_buf(), repo.to_path_buf()))
}

/// The common dir a git dir names in its `commondir` file, or the git dir itself.
fn common_dir_of(git_dir: &Path) -> PathBuf {
    if let Ok(text) = std::fs::read_to_string(git_dir.join("commondir")) {
        let named = text.trim();
        if !named.is_empty() {
            let path = Path::new(named);
            return if path.is_absolute() {
                path.to_path_buf()
            } else {
                git_dir.join(path)
            };
        }
    }
    git_dir.to_path_buf()
}

/// The fingerprint (see `KnownLanesFingerprint`): no parsing and no TSV-record call; the
/// small ref files are content-hashed whole, the TSVs head/tail-hashed; a fill does the
/// parsing, a hit is the common case.
fn known_lanes_fingerprint(
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    repo: &Path,
) -> KnownLanesFingerprint {
    let dir = lanes_tsv_dir(agent_dir, settings);
    let tsvs = [
        tsv_fingerprint(&dir.join(frank_types::LANES_ARCHIVE_FILE)),
        tsv_fingerprint(&dir.join("lanes.tsv")),
    ];
    let trunk = frank_settings::land::trunk_ref(settings);
    let empty = KnownLanesFingerprint {
        tsvs,
        trunk_ref: empty_file_fingerprint(),
        trunk_target: None,
        packed_refs: empty_file_fingerprint(),
        worktree_head: empty_file_fingerprint(),
        worktree_head_target: None,
    };
    let Some((git_dir, common)) = git_dirs_of(repo) else {
        return empty;
    };
    let trunk_path = if trunk.starts_with("refs/") {
        common.join(&trunk)
    } else if trunk.contains('/') {
        common.join("refs/remotes").join(&trunk)
    } else {
        common.join("refs/heads").join(&trunk)
    };
    let trunk_target = trunk_contains_head(&trunk).then(|| {
        let target = symbolic_target(&trunk_path);
        let fp = target
            .as_deref()
            .map(|name| file_fingerprint(&common.join(name)));
        target.zip(fp)
    }).flatten();
    let (worktree_head, worktree_head_target) = if trunk == "HEAD" { let head_path = git_dir.join("HEAD"); let target = symbolic_target(&head_path); let fp = target.as_deref().map(|name| file_fingerprint(&common.join(name))); (file_fingerprint(&head_path), target.zip(fp)) } else { (empty_file_fingerprint(), None) };
    KnownLanesFingerprint {
        tsvs: empty.tsvs,
        trunk_ref: file_fingerprint(&trunk_path),
        trunk_target,
        packed_refs: file_fingerprint(&common.join("packed-refs")),
        worktree_head,
        worktree_head_target,
    }
}

fn trunk_contains_head(trunk: &str) -> bool {
    trunk.rsplit('/').next() == Some("HEAD")
}

pub(super) fn dormant_stamp(path: &Path) -> (u64, Option<SystemTime>) {
    match std::fs::metadata(path) {
        Ok(metadata) => (metadata.len(), metadata.modified().ok()),
        Err(_) => (0, None),
    }
}

fn dormant_unchanged(dormant: &[(PathBuf, DormantFingerprint)]) -> bool {
    dormant
        .iter()
        .all(|(path, stamp)| dormant_stamp(path) == *stamp)
}

fn symbolic_target(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.trim().strip_prefix("ref: ")?.trim().to_owned())
}

/// Undoes the daemon's TSV field escaping (backslash for tab/newline/carriage-return/backslash);
/// `None` on an unknown escape. Mirrors `frank_archive::session_archive::lanes_tsv` field decoding
/// for the appended tail only: the full-file reader stays the fill's one parser, and a tail line it
/// would drop or misread makes `parse_lane_row` return `None`, which is a merge miss, never a guess.
fn tsv_field_text(field: &str) -> Option<String> {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        out.push(match chars.next()? {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            '\\' => '\\',
            _ => return None,
        });
    }
    Some(out)
}

/// The optional TSV field form: `n` is absent, anything else is `s` plus escaped text.
fn tsv_field_opt(field: &str) -> Option<Option<String>> {
    if field == "n" {
        return Some(None);
    }
    Some(Some(tsv_field_text(field.strip_prefix('s')?)?))
}

/// One appended TSV line as a lane record plus its settle time in milliseconds, decoded at the
/// daemon's positional columns (the same indexes `lanes_tsv_records_since` uses), so the merge
/// applies the same window filter it does. `None` on any line the full reader would not decode
/// as a complete row (short row, bad escape).
fn parse_lane_row(line: &str) -> Option<(LaneRecord, Option<i64>)> {
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() <= 27 {
        return None;
    }
    let opt = |i: usize| f.get(i).and_then(|s| tsv_field_opt(s).flatten());
    let settled_ms = opt(38)
        .and_then(|s| s.parse::<u64>().ok())
        .and_then(|s| i64::try_from(s).ok())
        .and_then(|s| s.checked_mul(1000));
    Some((
        LaneRecord {
            id: tsv_field_text(f[0])?,
            label: opt(27),
            parent: opt(1),
            depth: f[2].parse().ok(),
            seat: tsv_field_text(f[3]),
            branch: opt(18),
            head: opt(19),
            state: tsv_field_text(f[5]),
            error: opt(9),
            report: opt(10),
            transcript: opt(16),
            profile: opt(41),
            write: opt(22).is_some(),
            revived_from: opt(31),
            started_at: opt(49).and_then(|s| s.parse().ok()),
            settled_at: opt(38).and_then(|s| s.parse().ok()),
        },
        settled_ms,
    ))
}

/// The appended rows of one TSV, parsed whole or not at all: an empty line is skipped, any other
/// undecodable line fails the merge (`None`);
/// the caller also requires the appended bytes to end at a newline, so a writer caught mid-row
/// is a miss, never a half-row.
fn parse_tsv_tail(bytes: &[u8]) -> Option<Vec<(LaneRecord, Option<i64>)>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        out.push(parse_lane_row(line)?);
    }
    Some(out)
}

/// The `.git` entry of the checkout at `dir`: the one place that names it.
fn dot_git_path(dir: &Path) -> PathBuf {
    dir.join(".git")
}

/// What the nearest `.git` entry at or above `repo` is, by `symlink_metadata` (no follow): a
/// dangling symlink reads `Symlink`, never `Absent`, so plain -> dangling changes the cache key
/// and the retry fills (and refuses) instead of hitting the plain fill. The same ancestor walk
/// `git_dirs_of` uses, so a subdirectory of a worktree reports the worktree's kind, never
/// `Absent` while an ancestor holds `.git`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DotGitKind {
    Absent,
    Dir,
    File,
    Symlink,
    Other,
}

fn dot_git_kind(repo: &Path) -> DotGitKind {
    for ancestor in repo.ancestors() {
        if let Some((_, kind)) = dot_git_entry(ancestor) {
            return kind;
        }
        // A bare repository is its own git dir, exactly as `git_dirs_of` falls back; keep it
        // from reading `Absent` (and so from reading plain) here.
        if ancestor.join("refs/heads").is_dir() || ancestor.join("packed-refs").exists() {
            return DotGitKind::Dir;
        }
    }
    DotGitKind::Absent
}

/// Whether neither `repo` nor any ancestor holds a `.git` entry, asked without following a
/// dangling link.
pub(super) fn dot_git_missing(repo: &Path) -> bool {
    dot_git_kind(repo) == DotGitKind::Absent
}

/// Whether `repo` is a plain checkout: `git rev-parse --git-dir` answers nothing, no `.git`.
fn is_plain_checkout(repo: &Path) -> bool {
    super::brief_check::git(repo, &["rev-parse", "--git-dir"]).is_none() && dot_git_missing(repo)
}

/// The served lanes still inside the repeat window at `now_ms`. A cache entry can outlive
/// the cutoff, so every hit and merge serve filters by the window again (one comparison
/// per lane); a fill filters itself.
fn in_window(lanes: Vec<KnownLane>, now_ms: i64) -> Vec<KnownLane> {
    let window = now_ms - REPEAT_WINDOW_DAYS * 86_400_000;
    lanes.into_iter().filter(|lane| lane.started_ms >= window).collect()
}

/// Whether a record belongs to `repo` without its transcript: its branch is among `repo`'s branches
/// or its head is one of `repo`'s commits. The one membership test both the fill and the merge use,
/// including for transcriptless records that cannot be read to decide.
pub(super) fn record_belongs(
    record: &LaneRecord,
    branches: &BTreeSet<String>,
    commits: &BTreeSet<String>,
) -> bool {
    record
        .branch
        .as_deref()
        .is_some_and(|branch| branches.contains(branch))
        || record
            .head
            .as_deref()
            .is_some_and(|head| commits.iter().any(|commit| same_sha(commit, head)))
}

/// The append merge: extend a cached fill with only TSV rows appended since it (the common case between spawns; `lanes.tsv` folds shrink, never grow). `None` unless: only a TSV grew by append with prefix unchanged over the hashed tail (`TSV_TAIL_BYTES`; an older rewrite beside an append stays stale); every non-TSV fingerprint field identical; appended bytes parse whole and name no returned lane (a settle row for one is a miss); no appended in-repo running row transcriptless/brief-empty (such a row is a miss); and dormant running transcripts unchanged. Appended rows run the fill's pipeline; settled transcriptless rows join absent exactly as a fill records them. Git only about appended rows.
fn try_merge_known_lanes(
    cached: &KnownLanesEntry,
    fingerprint: &KnownLanesFingerprint,
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    repo: &Path,
    now_ms: i64,
) -> Option<KnownLanesEntry> {
    let mut rest = cached.fingerprint.clone();
    rest.tsvs = fingerprint.tsvs.clone();
    if rest != *fingerprint {
        return None;
    }
    if !dormant_unchanged(&cached.dormant_transcripts) { return None; }
    let dir = lanes_tsv_dir(agent_dir, settings);
    let paths = [
        dir.join(frank_types::LANES_ARCHIVE_FILE),
        dir.join("lanes.tsv"),
    ];
    let mut tail: Vec<(LaneRecord, Option<i64>)> = Vec::new();
    for index in 0..2 {
        let (old, new) = (&cached.fingerprint.tsvs[index], &fingerprint.tsvs[index]);
        if new.len < old.len {
            return None;
        }
        if new.len == old.len {
            if new != old {
                return None;
            }
            continue;
        }
        if old.len > 0 {
            let from = old.len - old.len.min(TSV_TAIL_BYTES);
            if fnv1a(&read_range(&paths[index], from, old.len)?) != old.tail_hash {
                return None;
            }
        }
        let appended = read_range(&paths[index], old.len, new.len)?;
        if !appended.is_empty() && !appended.ends_with(b"\n") {
            return None;
        }
        tail.extend(parse_tsv_tail(&appended)?);
    }
    if tail.is_empty() {
        return Some(KnownLanesEntry {
            fingerprint: fingerprint.clone(),
            ..cached.clone()
        });
    }
    let window = now_ms - REPEAT_WINDOW_DAYS * 86_400_000;
    // Mirror the fill: `lanes_tsv_records_since` drops rows settled before the window first,
    // then `known_lanes_uncached` dedups by id keeping the last surviving row, so a running
    // row followed by an old settled row for the same id keeps the running row. A returned
    // lane named by any appended row (even a filtered one) is still a miss, falling back to
    // the fill, whose rescan drops the returned row with it.
    let cached_ids: BTreeSet<&str> = cached.lanes.iter().map(|lane| lane.id.as_str()).collect();
    let mut appended: BTreeMap<String, LaneRecord> = BTreeMap::new();
    for (record, settled_ms) in tail {
        if cached_ids.contains(record.id.as_str()) {
            return None;
        }
        if settled_ms.is_some_and(|settled| settled < window) {
            continue;
        }
        appended.insert(record.id.clone(), record);
    }
    let fresh: Vec<LaneRecord> = appended.into_values().collect();
    // A plain checkout holds no git history: branches, commits and landed are empty sets
    // there, never an error, so appended rows simply belong nowhere (the fill's behavior).
    let plain = is_plain_checkout(repo);
    let branches = match branches_at(repo) {
        Err(_) if plain => BTreeSet::new(),
        other => other.ok()?,
    };
    let heads: Vec<String> = fresh.iter().filter_map(|record| record.head.clone()).collect();
    let commits = match commits_at(repo, &heads) {
        Err(_) if plain => BTreeSet::new(),
        other => other.ok()?,
    };
    let landed = match landed_commits_at(repo, &frank_settings::land::trunk_ref(settings), now_ms) {
        Err(_) if plain => BTreeSet::new(),
        other => other.ok()?,
    };
    let mut lanes = cached.lanes.clone();
    let mut transcripts = cached.transcripts.clone();
    let mut absent = cached.absent_transcripts.clone();
    let mut dormant = cached.dormant_transcripts.clone();
    for record in fresh {
        if !record.write {
            continue;
        }
        let Some(aim) = aim_of(&record) else {
            continue;
        };
        let in_repo = record_belongs(&record, &branches, &commits);
        let Some(started_ms) = lane_started_ms(&record) else {
            if aim == LaneAim::Running {
                if in_repo {
                    return None;
                }
            } else if let Some(transcript) =
                record.transcript.as_deref().filter(|path| !path.is_empty())
            {
                absent.push(PathBuf::from(transcript));
            }
            continue;
        };
        if started_ms < window {
            if aim == LaneAim::Running && let Some(transcript) = record.transcript.as_deref().filter(|path| !path.is_empty()) { let stamp = std::fs::metadata(transcript).map(|meta| (meta.len(), meta.modified().ok())); if let Ok(stamp) = stamp { dormant.push((PathBuf::from(transcript), stamp)); } }
            continue;
        }
        if !in_repo { continue; }
        let brief = record
            .transcript
            .as_deref()
            .map(Path::new)
            .and_then(lane_brief)
            .unwrap_or_default();
        let was_running = aim == LaneAim::Running;
        let aim = match aim {
            LaneAim::Ready
                if record
                    .head
                    .as_deref()
                    .is_some_and(|head| landed.iter().any(|commit| same_sha(commit, head))) =>
            {
                LaneAim::Landed
            }
            other => other,
        };
        let goal = goal_of(&brief);
        let targets = target_paths(&brief)
            .into_iter()
            .map(|target| target.path)
            .collect::<BTreeSet<_>>();
        if goal.is_empty() && targets.is_empty() {
            if was_running {
                return None;
            }
            continue;
        }
        if let Some(transcript) = record.transcript.as_deref().filter(|path| !path.is_empty()) {
            let path = PathBuf::from(transcript);
            absent.retain(|gone| gone != &path);
            dormant.retain(|(gone, _)| gone != &path);
            transcripts.push(path);
        }
        lanes.push(KnownLane {
            id: record.id,
            parent: record.parent,
            seat: record.seat,
            state: record.state.unwrap_or_default(),
            branch: record.branch,
            head: record.head,
            aim,
            goal,
            targets,
            started_ms,
        });
    }
    lanes.sort_by_key(|lane| lane.started_ms);
    Some(KnownLanesEntry {
        fingerprint: fingerprint.clone(),
        lanes,
        transcripts,
        absent_transcripts: absent,
        dormant_transcripts: dormant,
    })
}

/// Every lane a launch in `repo` is weighed against (see `known_lanes_uncached`), served from the cache when the fingerprint is unchanged for this agent dir, repo, trunk ref and `.git` kind, returned transcripts exist, settled-skipped stay absent and dormant running stamps unchanged; or merged forward when only TSVs grew by appends. Fingerprint runs every call, so a new lane's TSV append is seen at once; a brief amended in place, a branch created for a pre-existing row, fetched objects with no trunk/TSV change, or a TSV rewrite before the hashed tail beside an append, is served stale until a refill (e.g. an appended row naming a returned lane, a trunk/packed-refs/HEAD-trunk change, a TSV shrink, a moved dormant stamp, a map clear). An incomplete fill caches with its running lanes' stamps (a moved stamp is a miss); map cleared whole past 32 entries.
pub fn known_lanes(
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    repo: &Path,
    now_ms: i64,
) -> std::io::Result<Vec<KnownLane>> {
    let fingerprint = known_lanes_fingerprint(agent_dir, settings, repo);
    let key = (
        agent_dir.to_path_buf(),
        repo.to_path_buf(),
        frank_settings::land::trunk_ref(settings),
        dot_git_kind(repo),
    );
    let cached = {
        let cache = known_lanes_cache()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.get(&key).cloned()
    };
    if let Some(entry) = cached {
        let usable = entry.transcripts.iter().all(|path| path.exists())
            && entry.absent_transcripts.iter().all(|path| !path.exists())
            && dormant_unchanged(&entry.dormant_transcripts);
        if usable {
            if entry.fingerprint == fingerprint {
                return Ok(in_window(entry.lanes, now_ms));
            }
            let merged = try_merge_known_lanes(
                &entry,
                &fingerprint,
                agent_dir,
                settings,
                repo,
                now_ms,
            );
            if let Some(merged) = merged {
                let lanes = merged.lanes.clone();
                let mut cache = known_lanes_cache()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                cache.insert(key, merged);
                return Ok(in_window(lanes, now_ms));
            }
        }
    }
    let (lanes, cached_transcripts, absent_transcripts, dormant_transcripts, watch) =
        known_lanes_uncached(agent_dir, settings, repo, now_ms)?;
    let mut cache = known_lanes_cache()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if cache.len() > 32 {
        cache.clear();
    }
    cache.insert(
        key,
        KnownLanesEntry {
            fingerprint,
            lanes: lanes.clone(),
            transcripts: cached_transcripts,
            absent_transcripts,
            // The incomplete running lanes' stamps ride the dormant list: a hit or merge
            // misses once any of them moves, so the fill that sees the lane complete runs.
            dormant_transcripts: dormant_transcripts.into_iter().map(|(path, mtime)| { let stamp = std::fs::metadata(&path).map(|meta| (meta.len(), meta.modified().ok())); (path, stamp.unwrap_or((0, Some(mtime)))) }).chain(watch).collect(),
        },
    );
    Ok(lanes)
}

/// Whether two shas name the same commit: equal, or one an abbreviation of the other.
pub(super) fn same_sha(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long.as_bytes()
        .get(..short.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(short.as_bytes()))
}

/// What a lane row is: running, or a write lane whose report opens `READY`. A cancelled, failed or
/// budget-ended lane is neither: it built nothing that landed.
pub(super) fn aim_of(record: &LaneRecord) -> Option<LaneAim> {
    let state = record.state.as_deref().unwrap_or_default();
    if state == "running" {
        return Some(LaneAim::Running);
    }
    let report = record.report.as_deref()?;
    let first = report.lines().map(str::trim).find(|line| !line.is_empty())?;
    (first == "READY" || first.starts_with("READY ")).then_some(LaneAim::Ready)
}

/// The lane's own clock: its transcript's last write in milliseconds, `None` when the file is gone.
pub(super) fn lane_started_ms(record: &LaneRecord) -> Option<i64> {
    let path = record.transcript.as_deref()?;
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    i64::try_from(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

/// The first user text of a lane's session file within its first `LANE_BRIEF_LINES` lines; `None` when the file is gone or has no user message yet.
pub(super) fn lane_brief(transcript: &Path) -> Option<String> {
    use std::io::BufRead;

    let mut reader = std::io::BufReader::new(std::fs::File::open(transcript).ok()?);
    let mut line = String::new();
    for _ in 0..LANE_BRIEF_LINES {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            line.clear();
            continue;
        };
        let user = entry
            .get("message")
            .and_then(|message| message.get("role"))
            .and_then(serde_json::Value::as_str)
            == Some("user");
        if !user {
            line.clear();
            continue;
        }
        let content = entry.get("message").and_then(|message| message.get("content"))?;
        let mut text = String::new();
        match content {
            serde_json::Value::String(whole) => text.push_str(whole),
            serde_json::Value::Array(blocks) => {
                for block in blocks {
                    if let Some(part) = block.get("text").and_then(serde_json::Value::as_str) {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                }
            }
            _ => return None,
        }
        return (!text.trim().is_empty()).then_some(text);
    }
    None
}

/// The branch names `repo` holds, as a short ref name without `refs/heads/`.
pub(super) fn branches_at(repo: &Path) -> std::io::Result<BTreeSet<String>> {
    let stdout = git(repo, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .ok_or_else(|| {
            std::io::Error::other(format!("git for-each-ref failed in {}", repo.display()))
        })?;
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect())
}

/// The `shas` `repo` holds as commits. One `git cat-file --batch-check` reads every sha, so a
/// hundred lane rows cost one git process, not a hundred.
pub(super) fn commits_at(repo: &Path, shas: &[String]) -> std::io::Result<BTreeSet<String>> {
    use std::io::Write;
    use std::process::Stdio;

    let mut input = String::new();
    for sha in shas {
        let sha = sha.trim();
        if sha.len() >= 7 && sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
            input.push_str(sha);
            input.push('\n');
        }
    }
    if input.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| std::io::Error::other(format!("git cat-file failed to spawn in {}: {error}", repo.display())))?;
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.wait_with_output();
        return Err(std::io::Error::other(format!("git cat-file stdin missing in {}", repo.display())));
    };
    // Git can fill stdout before it reads the last input. Drain both pipes while feeding stdin.
    let writer = match std::thread::Builder::new().spawn(move || {
        stdin.write_all(input.as_bytes())
    }) {
        Ok(writer) => writer,
        Err(error) => {
            let _ = child.wait_with_output();
            return Err(std::io::Error::other(format!("git cat-file writer setup failed in {}: {error}", repo.display())));
        }
    };
    let output = child.wait_with_output();
    let written = writer.join();
    let output = output.map_err(|error| std::io::Error::other(format!("git cat-file failed in {}: {error}", repo.display())))?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!("git cat-file failed in {}: {}", repo.display(), String::from_utf8_lossy(&output.stderr).trim())));
    }
    let written = written.map_err(|_| std::io::Error::other(format!("git cat-file writer panicked in {}", repo.display())))?;
    written.map_err(|error| std::io::Error::other(format!("git cat-file input failed in {}: {error}", repo.display())))?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let sha = fields.next()?;
            (fields.next()? == "commit").then(|| sha.to_owned())
        })
        .collect())
}

/// Whether `show-ref` listed `name` itself and not a ref whose trailing path parts match it.
fn lists_ref(stdout: &[u8], name: &str) -> bool {
    String::from_utf8_lossy(stdout)
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(name))
}

/// Whether `trunk` names no ref in `repo`, asked only after `git rev-list` refused to walk it:
/// a trunk ref that does not exist is an empty landed set, while a broken ref or any git failure
/// still returns its error. The names are git's own short-name lookup order for a ref
/// (gitrevisions, "Specifying revisions"). A `refs/` name is asked of `git show-ref <name>`,
/// which matches trailing path parts, so exit 0 means the ref exists only when the listed
/// refname equals the candidate name exactly; it exits 1 when no ref has that name (a loose
/// ref file blocking the path exits 1 too, where `--exists` reports an error), and exits
/// otherwise only for a broken ref or repository. A bare name may be a pseudo-ref outside
/// `refs/` (HEAD), so it is asked of `git show-ref --exists`: exit 0 means the ref exists, 2
/// means no such ref, and anything else is a git failure.
fn trunk_ref_missing(repo: &Path, trunk: &str) -> std::io::Result<bool> {
    let mut names = vec![trunk.to_owned()];
    if !trunk.starts_with("refs/") {
        for prefix in ["refs", "refs/tags", "refs/heads", "refs/remotes"] {
            names.push(format!("{prefix}/{trunk}"));
        }
        names.push(format!("refs/remotes/{trunk}/HEAD"));
    }
    for name in names {
        let canonical = name.starts_with("refs/");
        let mut command = Command::new("git");
        command.arg("-C").arg(repo);
        if canonical {
            command.args(["show-ref", &name]);
        } else {
            command.args(["show-ref", "--exists", &name]);
        }
        let output = command.output().map_err(|error| {
            std::io::Error::other(format!("git show-ref failed to run in {}: {error}", repo.display()))
        })?;
        let missing = if canonical { 1 } else { 2 };
        let code = output.status.code();
        if code == Some(0) {
            if !canonical || lists_ref(&output.stdout, &name) {
                return Ok(false);
            }
            continue;
        }
        if code == Some(missing) {
            continue;
        }
        return Err(std::io::Error::other(format!(
            "git show-ref {name} failed in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(true)
}

/// The commits the trunk gained in the window, so a READY lane whose head is one of them has landed.
pub(super) fn landed_commits_at(repo: &Path, trunk: &str, now_ms: i64) -> std::io::Result<BTreeSet<String>> {
    let since = format!("--since={}", (now_ms - REPEAT_WINDOW_DAYS * 86_400_000) / 1000);
    let Some(stdout) = git(repo, &["rev-list", &since, trunk]) else {
        if trunk_ref_missing(repo, trunk)? {
            return Ok(BTreeSet::new());
        }
        return Err(std::io::Error::other(format!("git rev-list failed in {}", repo.display())));
    };
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect())
}
