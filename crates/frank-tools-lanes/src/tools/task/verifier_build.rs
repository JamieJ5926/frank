//! The build a verifier brief names, checked before its child spawns, and only while `factory.enabled` is on. A verifier must
//! name an existing executable and the head sha it checks, or the phrase `SHIPS_NOTHING` with an existing directory. With
//! the factory off a verifier brief may name any result, so no build is checked. A brief that passes names the
//! scripted pair of each executable it names under `$LAND_STATE/scripted`; the spawn holds those pairs once the batch
//! is admitted, so a pair in use is not pruned while the verifier runs.
//!
//! `missing_inputs` is the narrower check: it runs whatever `task.briefCheck` and `factory.enabled` say, and a build
//! or head the brief does name has to exist.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::Duration;

use frank_archive::session_archive::head_sha_of;
use frank_proc::process_groups::{GroupGuard, Pgid};
use regex::Regex;

use super::brief_check::TOKEN_TRIM;
use super::params::{TaskItem, non_empty, repo_dir};
use super::verifier_head::verifier_head;

/// The system scratch folder, which holds the land state when `LAND_STATE` names none.
const SCRATCH_ROOT: &str = "/tmp";

/// An absolute path in a brief, up to the first character that ends or templates it.
const PATH_PATTERN: &str = r#"(?m)(?:^|[\s`'"(])(/[^\s`'"<>()\[\]{},;*|$]+)"#;
/// The forms that state the path after them as a build: a label that opens its statement and ends in a colon, `is` or
/// `are` (`Built binary:`, `The build is in`), or a built pair (`built pair at`). A build noun inside a sentence (`which
/// puts the binary at`) says what something does, not what the verifier is given. Group 1 is what stands before the path.
const BUILD_PATTERN: &str = r#"(?i)(?:(?:^|,)\s*(?:(?:[-*+>#]+|\d+\.)\s+)?[*_`]*(?:(?:the|a|your|this|after|candidate|head|gated|exact|built|prebuilt|scripted|frank|debug|release|new)\b[\s*_`-]*)*\b(?:builds?|binary|binaries|artifact|pair|executable)\b(?:[\s*_]|\([^()]*\)|\b(?:of|that|this|the|exact|exactly|same|first|head|sha|at|in|[0-9a-f]{7,40})\b)*?(?::|\bis\b|\bare\b)|\b(?:built|prebuilt|scripted)\b(?: head)? pair\b)([^/\n]{0,60})$"#;
/// All that may stand between the two for the path to be certainly the build: punctuation, a parenthesis and the words
/// that join a label to its path. Any other word (a verb, a flag, an output, a checkout) leaves a doubt.
const CERTAIN_PATTERN: &str = r#"(?i)^(?:[\s:`'"]|\([^()]*\)|\b(?:is|are|at|in|of|it|from|that|this|the|exact|exactly|same|first|head|sha|for|after|candidate|built|already|prebuilt|scripted|pair|batch|lead|content|code|[0-9a-f]{7,40})\b)*$"#;
/// An instruction to make the build (`After `make dist``, `Run `cargo build``): a path later in its sentence is what
/// the child will produce, not what it is given.
const MADE_PATTERN: &str = r#"(?i)(?:^|[,;:]\s)\s*(?:(?:[-*+>#]+|\d+\.)\s+)?(?:(?:and|first|then|you|please)\s+)*(?:(?:after|run|execute|build|compile)\b.*?(?:`make\b|\bmake (?:all|build|dist|release)\b|\bcargo (?:\+\S+ )?(?:build|install)\b|\b(?:npm|pnpm|yarn|bun)(?: run)? build\b|\b(?:go|docker|just) build\b|\bcmake --build\b)|(?:build|compile) (?:it|them|first)\b)"#;
/// A build to compare with, which is not the one under test.
const BASE_PATTERN: &str = r#"(?i)\b(?:base|baseline|old|older|earlier|previous|broken|contrast|comparison|control|installed)\b"#;
/// The brief itself says the build is still to come, or what to do without it.
const PENDING_PATTERN: &str = r#"(?i)\(new\)|\b(?:being|will be) (?:re|pre)?built\b|\b(?:re|pre)?building\b|\b(?:re|pre)build\b|\bwait|\buntil\b|\bmay\b|\bexpected\b|\bonce\b|\bif (?:it is |they are |one is |none |not\b|absent|missing|present)|\bnot there yet\b|\bstarted its build\b"#;
/// The brief says the check needs no build.
const NO_BUILD_PATTERN: &str = r#"(?i)the diff ships nothing the binary builds|\bno build (?:is )?needed\b|\bneeds? no build\b"#;
/// A sha named as a head: the word `head`, then the sha, as `head_sha_of` reads it.
const HEAD_PATTERN: &str = r"(?i)\bhead\b[^0-9a-f\n]{0,25}\b([0-9a-f]{7,40})\b";
/// The path is read on another machine.
const REMOTE_PATTERN: &str = r#"(?i)\bssh\b|\b(?:on|from) (?:another|the other|a remote|the remote|a peer) (?:machine|host|peer)\b"#;

static PATH: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(PATH_PATTERN));
static BUILD: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(BUILD_PATTERN));
static CERTAIN: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(CERTAIN_PATTERN));
static MADE: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(MADE_PATTERN));
static BASE: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(BASE_PATTERN));
static PENDING: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(PENDING_PATTERN));
static NO_BUILD: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(NO_BUILD_PATTERN));
static HEAD: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(HEAD_PATTERN));
static REMOTE: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(REMOTE_PATTERN));

fn pattern(text: &str) -> Option<Regex> {
    Regex::new(text).ok()
}

/// Whether `text` matches `regex`. A pattern that did not compile matches nothing.
fn matches(regex: Option<&Regex>, text: &str) -> bool {
    regex.is_some_and(|regex| regex.is_match(text))
}

/// What a verifier item names that is not there.
pub(super) enum MissingInput {
    /// The child could only end blocked, so the item is refused.
    Refuse(String),
    /// A build that may still arrive, or one of several: the child starts and the caller is told.
    Note(String),
}

/// The build or head a verifier `item` names that does not exist. The head is judged from the item's own words, since
/// the call's shared `context` may name another item's; the build from both. `dir` is the directory its child runs in.
/// An item on a named machine is not judged: its paths and commits are that machine's. `machines` are the names of the
/// other machines the settings list.
pub(super) fn missing_inputs(item: &TaskItem, context: Option<&str>, dir: &Path, machines: &[String], fetch_limit: Duration) -> Option<MissingInput> {
    if non_empty(item.machine.as_deref()).is_some() {
        return None;
    }
    let own = [&item.goal, &item.target, &item.change, &item.acceptance, &item.task]
        .into_iter()
        .filter_map(|text| text.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    let brief = context.map_or_else(|| own.clone(), |context| format!("{context}\n{own}"));
    if let Some(sha) = unknown_head(item, &own, &brief, dir, fetch_limit) {
        return Some(MissingInput::Refuse(format!(
            "the verifier brief names head {sha}, which is no commit in {} or its origin; name the sha `git rev-parse` prints",
            dir.display()
        )));
    }
    missing_build(&brief, machines)
}

/// The builds `brief` names that do not exist. Refused when none it names exists and none can still arrive: the pairs
/// under the scripted root are a cache that a prebuild fills while verifiers already run, so a missing one is a note.
fn missing_build(brief: &str, machines: &[String]) -> Option<MissingInput> {
    let builds = named_builds(brief, machines);
    if builds.is_empty() {
        return None;
    }
    // A path with a space in it is cut at the space, so it exists when a longer reading of it does.
    let whole = absolute_paths(brief);
    let exists = |build: &str| {
        Path::new(build).exists()
            || whole.iter().any(|path| path.to_string_lossy().starts_with(&format!("{build} ")) && path.exists())
    };
    let missing: Vec<&str> = builds.iter().copied().filter(|&build| !exists(build)).collect();
    let first = *missing.first()?;
    let root = scripted_root();
    if missing.len() == builds.len() && !missing.iter().any(|build| resolved(Path::new(build)).starts_with(&root)) {
        return Some(MissingInput::Refuse(format!(
            "the verifier brief names the build {first}, which does not exist; build it first or name the path that does, or write `{SHIPS_NOTHING}`"
        )));
    }
    Some(MissingInput::Note(format!(
        "the build {} does not exist yet; the child was started, and ends blocked unless that build appears",
        missing.join(", ")
    )))
}

/// The absolute paths `brief` states as the build under test, each once, in order: a form of `BUILD_PATTERN` stands
/// before the path in its clause with only what `CERTAIN_PATTERN` allows between, and the line does not say the build
/// is still to come. A path of a scripted pair is one whatever its line says, since only builds are kept there. Left
/// out are a base build, a build whose sentence says to make it (`MADE_PATTERN`), a templated path, and a path of
/// another machine. A brief that says no build is needed names none.
fn named_builds<'a>(brief: &'a str, machines: &[String]) -> Vec<&'a str> {
    let mut builds = Vec::new();
    if matches(NO_BUILD.as_ref(), brief) {
        return builds;
    }
    let root = scripted_root();
    for found in PATH.iter().flat_map(|path| path.captures_iter(brief)).filter_map(|caps| caps.get(1)) {
        let line = brief[..found.start()].rfind('\n').map_or(0, |at| at + 1);
        let before = &brief[line..found.start()];
        let after = brief[found.end()..].lines().next().unwrap_or_default();
        let whole_line = brief[line..].lines().next().unwrap_or_default();
        let clause = [". ", "; "]
            .iter()
            .filter_map(|end| before.rfind(*end))
            .max()
            .map_or(before, |at| &before[at + 2..]);
        let sentence = before.rfind(". ").map_or(before, |at| &before[at + 2..]);
        let path = found.as_str().trim_end_matches(['.', ':']);
        let stated = BUILD
            .as_ref()
            .and_then(|build| build.captures(clause))
            .and_then(|caps| caps.get(1))
            .is_some_and(|between| matches(CERTAIN.as_ref(), between.as_str().trim_end_matches(['`', '\'', '"', '(', ' '])))
            && !matches(PENDING.as_ref(), clause)
            && !matches(PENDING.as_ref(), after);
        if (stated || in_scripted_pair(Path::new(path), &root))
            && !builds.contains(&path)
            && !after.starts_with(['<', '{', '*', '$', '[', '|'])
            && !matches(MADE.as_ref(), sentence)
            && !matches(BASE.as_ref(), clause)
            && !matches(REMOTE.as_ref(), whole_line)
            && !machines.iter().any(|name| whole_line.contains(name.as_str()))
            && of_this_machine(Path::new(path))
        {
            builds.push(path);
        }
    }
    builds
}

/// Whether `path` is a scripted pair under `root`, `<root>/<sha8>`, or a file right in it, such as its `frank`.
fn in_scripted_pair(path: &Path, root: &Path) -> bool {
    let path = resolved(path);
    let Ok(under) = path.strip_prefix(root) else { return false };
    let mut parts = under.components();
    parts
        .next()
        .and_then(|pair| pair.as_os_str().to_str())
        .is_some_and(|pair| pair.len() == 8 && pair.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && parts.count() <= 1
}

/// Whether `path` could be a path of this machine: its first two folders exist here, as `/home/<user>` or a mounted
/// volume does, or it is under `/tmp`. A path whose home folder is not here was written for another machine.
fn of_this_machine(path: &Path) -> bool {
    let mut folders = path.ancestors().collect::<Vec<_>>();
    folders.reverse();
    match folders.as_slice() {
        [_, top, second, _, ..] => top.exists() && (*top == Path::new(SCRATCH_ROOT) || second.exists()),
        [_, top, _] => top.exists(),
        _ => false,
    }
}

/// `path` with its deepest existing folder canonicalised, so a missing path still compares with a canonical root.
fn resolved(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|folder| Some(folder.canonicalize().ok()?.join(path.strip_prefix(folder).ok()?)))
        .unwrap_or_else(|| path.to_path_buf())
}

/// The full head sha `own`, the item's own words, names that no repository it may belong to holds: the child's `dir`,
/// the `repo` the item names, every other checkout `brief` names (`the head <sha> of /other/repo`), and the origin of
/// each. Only a full sha with the word `head` before it is judged: a short one cannot be asked of origin, and a bare
/// `commit <sha>` may be another repository's. `None` when git or origin does not answer, or all their answers are not
/// in within `limit`, so an offline spawn is not refused. Runs on a blocking thread of the runtime.
fn unknown_head(item: &TaskItem, own: &str, brief: &str, dir: &Path, limit: Duration) -> Option<String> {
    let sha = head_sha_of(own).ok().flatten().filter(|sha| sha.len() == 40)?;
    let before = own[..own.find(&sha)?].to_ascii_lowercase();
    before.lines().next_back()?.contains("head").then_some(())?;
    // One deadline for every git call of the check. A call still running when it passes is ended with its future.
    tokio::runtime::Handle::current()
        .block_on(async { tokio::time::timeout(limit, head_nowhere(brief, dir, repo_dir(item), &sha)).await })
        .ok()?
        .then_some(())?;
    // `head_sha_of` takes the first head in the text. The item is valid when the commit its child is told to check,
    // the one `verifier_head` picks, is another one that it names as a head too, or that its `target` names alone.
    let picked = verifier_head(item, dir, own).target.filter(|target| *target != sha);
    let named = picked.is_some_and(|picked| {
        let is_picked = |token: &str| token.len() >= 7 && picked.starts_with(&token.to_ascii_lowercase());
        HEAD.iter().flat_map(|head| head.captures_iter(own)).any(|caps| is_picked(&caps[1]))
            || item.target.as_deref().is_some_and(|target| {
                !target.contains(&sha) && target.split(|c: char| !c.is_ascii_alphanumeric()).any(is_picked)
            })
    });
    (!named).then_some(sha)
}

/// Whether no repository of `unknown_head` holds `sha` and each origin says it has no such object. `false` when
/// neither `dir` nor `repo` is in a repository.
async fn head_nowhere(brief: &str, dir: &Path, repo: Option<&Path>, sha: &str) -> bool {
    let mut repos = Vec::new();
    for folder in std::iter::once(dir).chain(repo) {
        repos.extend(common_git_dir(folder).await);
    }
    if repos.is_empty() {
        return false;
    }
    for path in absolute_paths(brief).iter().filter(|path| path.is_dir()) {
        repos.extend(common_git_dir(path).await);
    }
    repos.sort_unstable();
    repos.dedup();
    let commit = format!("{sha}^{{commit}}");
    for repo in &repos {
        let held = git_in(repo, &["rev-parse", "--verify", "--quiet", &commit]).await;
        if held.is_some_and(|out| out.status.success()) {
            return false;
        }
    }
    for repo in &repos {
        if !origin_lacks(repo, sha).await {
            return false;
        }
    }
    true
}

/// The shared git directory of `folder`, so the worktrees of one repository ask its origin once.
async fn common_git_dir(folder: &Path) -> Option<PathBuf> {
    let out = git_in(folder, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await?;
    out.status.success().then_some(())?;
    Some(PathBuf::from(String::from_utf8(out.stdout).ok()?.trim_end()))
}

/// Whether `repo` has no origin, or its origin answers a fetch of `sha` that it has no such object.
async fn origin_lacks(repo: &Path, sha: &str) -> bool {
    let origin = git_in(repo, &["remote", "get-url", "origin"]).await;
    if !origin.is_some_and(|out| out.status.success()) {
        return true;
    }
    git_in(repo, &["fetch", "--no-tags", "--no-write-fetch-head", "--quiet", "origin", sha])
        .await
        .is_some_and(|out| !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("not our ref"))
}

/// How long the group of a dropped git call has after SIGTERM before SIGKILL.
const GIT_STOP_GRACE: Duration = Duration::from_millis(800);

/// The process group of a git call still running. Dropped before the call ended, it ends the whole group, so the
/// transport helpers git started go with it: SIGTERM first, so git removes its lock files.
struct RunningGit(Option<GroupGuard>);

impl Drop for RunningGit {
    fn drop(&mut self) {
        let Some(mut guard) = self.0.take() else { return };
        // With no runtime left to wait on, the guard's own drop kills the group.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { guard.stop_stragglers(GIT_STOP_GRACE).await });
        }
    }
}

/// One git call in `folder`, in a process group of its own that is ended when the call's future is dropped.
async fn git_in(folder: &Path, args: &[&str]) -> Option<std::process::Output> {
    // No `kill_on_drop`: its SIGKILL would take git before the group's SIGTERM.
    let child = tokio::process::Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut running = RunningGit(Some(GroupGuard::track(child.id().and_then(Pgid::new)?)));
    let out = child.wait_with_output().await.ok();
    // A call that ended by itself keeps what it left behind, such as a credential cache daemon.
    if let Some(guard) = running.0.take() {
        guard.release_handle().release();
    }
    out
}

/// What a verifier brief says when its diff ships no binary, so it names an existing directory instead.
const SHIPS_NOTHING: &str = "the diff ships nothing the binary builds";

/// A scripted pair a verifier brief holds: the pair directory, and the executable the hold names as its owner.
pub(super) struct PairHold {
    pair: PathBuf,
    owner: String,
}

/// The absolute path candidates of a brief: each backtick-, single- or double-quoted span whole, so a path with a
/// space in it survives, each whitespace-split token starting with `/`, cut at the quote, bracket and punctuation
/// marks `TOKEN_TRIM` names, and each such token extended by the next few tokens joined with a space, so a path
/// with a space that an apostrophe elsewhere in the brief left outside the quotes still appears whole. Quoted
/// spans are paired boundedly: only the first 64 delimiters of each quote kind are considered, each pairs with
/// every later delimiter of its kind, and a span is kept only when it starts with `/` and is at most 512 chars,
/// so quote-heavy prose costs a bounded scan instead of copying cubic bytes. Pairing every later quote, not only
/// the next, keeps a possessive apostrophe (`the verifier's binary is '/x y/frank'`) from pairing the path's
/// opening quote with the apostrophe and losing the path; when such an apostrophe sits outside a quoted path,
/// the token extensions still carry the path whole. The caller keeps only the candidates that exist, so the
/// extra candidates cost nothing.
fn absolute_paths(brief: &str) -> Vec<PathBuf> {
    let mut candidates: Vec<String> = Vec::new();
    for quote in ['`', '\'', '"'] {
        let marks: Vec<usize> = brief
            .char_indices()
            .filter(|(_, c)| *c == quote)
            .map(|(index, _)| index)
            .take(64)
            .collect();
        for (open, &start) in marks.iter().enumerate() {
            for &end in &marks[open + 1..] {
                // The span between two delimiters is a slice of the brief itself, never a join of pieces, and
                // the byte-length gate keeps the char count below a scan of at most 2048 bytes.
                let span = brief[start + quote.len_utf8()..end].trim();
                if span.starts_with('/') && span.len() <= 2048 && span.chars().count() <= 512 {
                    candidates.push(span.to_owned());
                }
            }
        }
    }
    let tokens: Vec<&str> = brief
        .split(|c: char| c.is_whitespace() || TOKEN_TRIM.contains(&c))
        .map(|token| token.trim_end_matches('.'))
        .collect();
    for (index, token) in tokens.iter().enumerate() {
        if !token.starts_with('/') {
            continue;
        }
        candidates.push((*token).to_owned());
        for extra in 1..=3 {
            if index + extra < tokens.len() {
                candidates.push(tokens[index..=index + extra].join(" "));
            }
        }
    }
    candidates
        .into_iter()
        .filter(|token| token.starts_with('/'))
        .map(PathBuf::from)
        .collect()
}

/// Whether `path` is an existing file with an execute bit set. The file is never run.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Off unix a file carries no execute bit, so any existing file counts.
#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The root the scripted pairs are cached under: `$LAND_STATE/scripted`, or `/tmp/frank-land/scripted` when
/// `LAND_STATE` is unset or empty, as `tools/probe/scripted_pair.sh` reads it. A relative `LAND_STATE` is
/// resolved against the current directory first, so the root names the same pair the shell resolves it to
/// however this process was started. It is `resolved` as a build path is, so a `..` or symlinked form of the root
/// names the same pairs a resolved absolute executable path does, before the root exists too.
fn scripted_root() -> PathBuf {
    let base = std::env::var_os("LAND_STATE")
        .filter(|state| !state.is_empty())
        .map_or_else(|| Path::new(SCRATCH_ROOT).join("frank-land"), PathBuf::from);
    let base = if base.is_absolute() {
        base
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(&base),
            Err(_) => base,
        }
    };
    resolved(&base.join("scripted"))
}

/// The refusal for a verifier brief that names no build to check. It needs an absolute path to an existing executable
/// and a 40-hex head sha, or the phrase `SHIPS_NOTHING` and an absolute path to an existing directory. A scripted pair
/// that is not there yet stands for the executable: it may still arrive, and `missing_inputs` notes it.
pub(super) fn verifier_build_problem(brief: &str, machines: &[String]) -> Option<String> {
    let paths = absolute_paths(brief);
    let head = brief
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|token| token.len() == 40);
    let binary = paths.iter().any(|path| is_executable(path));
    let pending = || {
        let root = scripted_root();
        named_builds(brief, machines).into_iter().map(Path::new).any(|build| in_scripted_pair(build, &root) && !build.exists())
    };
    let ships_nothing = brief.contains(SHIPS_NOTHING) && paths.iter().any(|path| path.is_dir());
    if (head && (binary || pending())) || ships_nothing {
        return None;
    }
    Some(format!(
        "a verifier brief must name the build it checks: write `the head` followed by the 40-hex sha and an absolute path to an existing executable, or write `{SHIPS_NOTHING}` and an absolute path to an existing directory"
    ))
}

/// The scripted pair of each executable the brief names under the scripted root. Nothing is written: the spawn holds
/// the pairs with `hold_scripted_pairs` once the batch is admitted.
pub(super) fn verifier_pair_holds(brief: &str) -> Vec<PairHold> {
    let root = scripted_root();
    absolute_paths(brief)
        .into_iter()
        .filter(|path| is_executable(path))
        .filter_map(|path| {
            // Canonicalise before stripping, so a `..` or symlinked form of the executable still matches the
            // canonical root, and the hold names the resolved path.
            let resolved = path.canonicalize().unwrap_or(path);
            let pair = resolved.strip_prefix(&root).ok()?.components().next()?;
            Some(PairHold {
                pair: root.join(pair),
                owner: resolved.to_string_lossy().into_owned(),
            })
        })
        .collect()
}

/// Writes each hold of `holds` in the format `pair_in_use` reads. Best-effort: a hold that cannot be written does not
/// refuse the launch.
pub(super) fn hold_scripted_pairs(holds: &[PairHold]) {
    let pid = std::process::id();
    for hold in holds {
        // The owner is the executable the verifier checks, so `pair_unhold` can name the hold by it.
        let _ = hold_pair(&hold.pair, &hold.owner, pid);
    }
}

/// Writes `owner`'s hold on `pair` as `pair_hold` does: DIR/in-use.d/<digest of owner> holds `pid TAB start`, then the
/// owner, renamed into place so a reader never sees half a marker. A second marker named `<digest>-<pid>` holds the
/// same lines: two daemons checking the same executable would otherwise write the one digest marker over each other,
/// and the first daemon's hold would vanish while it still runs; `pair_unhold` removes only the digest marker, and
/// the pid marker stops protecting once its pid is gone, which `pair_in_use` already judges. Nothing is written when
/// the pair is already gone, and a pair that vanishes before `in-use.d` is made is not recreated to hold it:
/// the directory is made with `create_dir`, never `create_dir_all`, so a pruned pair parent stays gone and a
/// failed create aborts the hold. The executable the owner names is checked again after the directory is made,
/// and if it is gone the in-use.d this call made is removed again.
fn hold_pair(pair: &Path, owner: &str, pid: u32) -> Option<()> {
    if !pair.is_dir() {
        return None;
    }
    let start = process_start(pid)?;
    let name = sha256_hex(owner)?;
    let held = pair.join("in-use.d");
    // `create_dir`, not `create_dir_all`: after the `is_dir` check above the prune may have renamed the pair
    // away, and only a create whose parent still exists may proceed; any other failure writes nothing.
    let created = match std::fs::create_dir(&held) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && held.is_dir() => false,
        Err(_) => return None,
    };
    if !pair.is_dir() || !Path::new(owner).exists() {
        if created {
            let _ = std::fs::remove_dir(&held);
        }
        return None;
    }
    let content = format!("{pid}\t{start}\n{owner}\n");
    for marker in [name.clone(), format!("{name}-{pid}")] {
        let tmp = held.join(format!(".tmp.{pid}"));
        std::fs::write(&tmp, &content).ok()?;
        std::fs::rename(&tmp, held.join(marker)).ok()?;
    }
    Some(())
}

/// The start time `ps` reports for `pid`, the field `pair_in_use` compares with the live process. `None` when it gives none.
fn process_start(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let start = String::from_utf8(out.stdout).ok()?;
    let start = start.trim_end_matches('\n');
    (out.status.success() && !start.is_empty()).then(|| start.to_owned())
}

/// The first 32 hex digits of the sha256 of `text`, the name `pair_hold_file` gives a hold. frank-tools-lanes links no
/// hash crate, so the system `shasum` makes it.
fn sha256_hex(text: &str) -> Option<String> {
    let mut child = Command::new("shasum")
        .args(["-a", "256"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(text.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .get(..32)
        .map(str::to_owned)
}

/// Removes the test-kit holds `lane` took on the scripted pairs, when the lane settles. A kit `verify-kit.sh up` ran for
/// the lane holds its pair with a marker under `<pair>/in-use.d/` (or a legacy `<pair>/in-use.pid`) whose first line is
/// `pid<TAB>start` and whose second line names the kit dir; the kit's `owner` file names the lane. Each such marker is
/// removed, with the kit-root hold beside the kit (`<kit root>/pair-holds/<sha>/<pid>/<digest>`, the one whose second
/// line names the kit dir). A marker whose kit has no owner file, or names another lane, is left alone, and so is a Rust
/// verifier hold, whose second line names an executable and not a directory. Missing or unreadable entries are skipped.
pub fn release_lane_kit_holds(lane: &str) {
    if !lane.starts_with("lane-") {
        return;
    }
    let Ok(pairs) = std::fs::read_dir(scripted_root()) else {
        return;
    };
    for pair in pairs.flatten().map(|entry| entry.path()) {
        let mut markers = vec![pair.join("in-use.pid")];
        if let Ok(entries) = std::fs::read_dir(pair.join("in-use.d")) {
            markers.extend(entries.flatten().map(|entry| entry.path()));
        }
        for marker in markers {
            release_kit_hold(lane, &pair, &marker);
        }
    }
}

/// Removes the one hold `marker` is when it names a kit of `lane`, with that kit's kit-root hold for the same pid.
fn release_kit_hold(lane: &str, pair: &Path, marker: &Path) {
    let Ok(text) = std::fs::read_to_string(marker) else {
        return;
    };
    let Some(kit) = marker_kit_dir(&text) else {
        return;
    };
    if kit_owner(&kit).as_deref() != Some(lane) {
        return;
    }
    let Some(pid) = text.split('\t').next().filter(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())) else {
        return;
    };
    if let (Some(root), Some(sha)) = (kit.parent(), pair.file_name()) {
        let holds = root.join("pair-holds").join(sha).join(pid);
        if let Ok(entries) = std::fs::read_dir(&holds) {
            for hold in entries.flatten().map(|entry| entry.path()) {
                let names_kit = std::fs::read_to_string(&hold)
                    .ok()
                    .and_then(|hold_text| marker_kit_dir(&hold_text))
                    .is_some_and(|hold_kit| hold_kit == kit);
                if names_kit {
                    let _ = std::fs::remove_file(&hold);
                }
            }
        }
    }
    let _ = std::fs::remove_file(marker);
}

/// The kit dir a hold marker names on its second line, when that is an absolute existing directory.
fn marker_kit_dir(text: &str) -> Option<PathBuf> {
    let kit = PathBuf::from(text.lines().nth(1)?);
    (kit.is_absolute() && kit.is_dir()).then_some(kit)
}

/// The lane a kit dir belongs to: the first line of its `owner` file, trimmed. `None` when there is no owner file.
fn kit_owner(kit: &Path) -> Option<String> {
    let text = std::fs::read_to_string(kit.join("owner")).ok()?;
    Some(text.lines().next()?.trim().to_owned())
}
