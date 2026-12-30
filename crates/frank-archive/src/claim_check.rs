//! Claim verdicts over a lane's `yield` report: what a `READY <sha>` landing claim promises, and
//! what git and the run's tool calls have to back it.
//!
//! Source: old Frank `earlier Frank release/crates/frank_run_record/src/claim_check.rs` @ 362917b0, verbatim
//! except what the compiler forced: v2's `frank_types::ToolCall` carries no `mutating` flag, so
//! `CallCounts::from_calls` is dropped and callers set `CallCounts`'s fields directly; and two lane
//! rules #420 added to `check_landing` (a lane's pushed branch counts, a sha the land line held
//! when the run started refuses), which the donor's `origin/master` land line makes meaningless.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

pub use crate::gate_mode::{GateLedger, GateMode};
mod git_view;
pub use git_view::{ProcessGitView, UNGATED_NOTE};

pub const DEFAULT_NAMED_REF: &str = "origin/master";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallCounts {
    pub mutating: u32,
    pub non_mutating: u32,
    pub unknown: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReceiptRef {
    Sha {
        value: String,
    },
    Path {
        value: String,
    },
    CommandOutput {
        cmd: String,
        exit: i32,
        snippet: String,
    },
}

impl ReceiptRef {
    pub fn sha(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self::Sha { value })
    }
    pub fn path(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self::Path { value })
    }
    pub fn names_proof(&self) -> bool {
        match self {
            Self::Sha { value } | Self::Path { value } => !value.trim().is_empty(),
            Self::CommandOutput { cmd, snippet, .. } => {
                !cmd.trim().is_empty() && !snippet.trim().is_empty()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum YieldClaim {
    Status,
    StatusWithReceipt { receipt: ReceiptRef },
    Landing { sha: String },
    Path { path: String },
    LandingAndPath { sha: String, path: String },
}

impl YieldClaim {
    pub fn landing(sha: impl Into<String>) -> Self {
        Self::Landing { sha: sha.into() }
    }
    pub fn claimed_text(&self) -> String {
        match self {
            Self::Status | Self::StatusWithReceipt { .. } => "Status".to_string(),
            Self::Landing { sha } => format!("Landing claim sha={sha}"),
            Self::Path { path } => format!("Path claim path={path}"),
            Self::LandingAndPath { sha, path } => format!("Landing claim sha={sha} path={path}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefuseReason {
    MissingReceipt,
    NoMutatingToolCalls,
    ClaimedPathNotWritten,
    InvalidSha,
    UnknownCommit,
    GoneDirectory(String),
    UnknownRef,
    NotAncestor,
    AlreadyLanded,
    MissingParent,
    EmptyDiff,
    NoGateRun(String),
    GateLedgerUnreadable,
    GitUnavailable,
}

impl fmt::Display for RefuseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingReceipt => "status claim has no receipt proof",
            Self::NoMutatingToolCalls => "zero mutating calls were observed",
            Self::ClaimedPathNotWritten => "claimed path was not written",
            Self::InvalidSha => "sha is not a valid abbreviated hex",
            Self::UnknownCommit => "sha does not resolve to a commit",
            Self::GoneDirectory(path) => {
                return write!(
                    f,
                    "lane directory {path} is gone and the sha does not resolve in any surviving repo"
                );
            }
            Self::UnknownRef => "named_ref does not resolve",
            Self::NotAncestor => "sha is not an ancestor of named_ref",
            Self::AlreadyLanded => "sha is already an ancestor of origin/master",
            Self::MissingParent => "sha has no parent (root commit)",
            Self::EmptyDiff => "sha has an empty diff versus its parent",
            Self::NoGateRun(why) => return write!(f, "no passing gate run is recorded for this sha ({why})"),
            Self::GateLedgerUnreadable => "the gate ledger could not be read",
            Self::GitUnavailable => "git was unavailable",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotAdjudicatedReason {
    UnknownOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClaimVerdict {
    Accept,
    Refuse {
        claimed: String,
        mutating: u32,
        non_mutating: u32,
        unknown: u32,
        reason: RefuseReason,
    },
    NotAdjudicated {
        claimed: String,
        mutating: u32,
        non_mutating: u32,
        unknown: u32,
        reason: NotAdjudicatedReason,
    },
}

impl fmt::Display for ClaimVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accept => write!(f, "Accept"),
            Self::Refuse {
                claimed,
                mutating,
                non_mutating,
                unknown,
                reason,
            } => write!(
                f,
                "Refused {claimed}: {reason} (mutating={mutating}, non_mutating={non_mutating}, unknown={unknown})."
            ),
            Self::NotAdjudicated {
                claimed,
                mutating,
                non_mutating,
                unknown,
                reason: NotAdjudicatedReason::UnknownOnly,
            } => write!(
                f,
                "NotAdjudicated {claimed}: landing backed only by unknown tool calls (mutating={mutating}, non_mutating={non_mutating}, unknown={unknown})."
            ),
        }
    }
}

/// The git checks a landing claim needs. `written_paths` are the paths the run's own tool calls wrote
/// (`written_paths`), which name the repos a sha the start repo does not hold may resolve in.
pub trait GitView {
    fn check_landing(
        &self,
        sha: &str,
        named_ref: &str,
        written_paths: &[String],
    ) -> Result<(), RefuseReason>;
}

pub(super) fn is_abbrev_hex_sha(s: &str) -> bool {
    (4..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn git_at(repo: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
}

/// The full sha `rev` names in `repo`, `None` when git does not resolve it.
fn rev_parse(repo: &Path, rev: &str) -> Option<String> {
    let out = git_at(repo, &["rev-parse", "--verify", rev]).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The paths a tool call writes. `write` names one `path`, and `ast_rewrite` names one unless
/// `dryRun` is true (it writes nothing then); `edit` names its file by `path` in the `edits` and
/// `patch` forms, and with `anchor` or `input` the files are named inside the payload
/// (`frank_tool_api::anchor_paths::named_paths`). A run's written paths name the repos it wrote to, where a
/// `READY <sha>` may name a commit the start repo does not hold.
pub fn written_paths(tool_name: &str, args: &frank_types::JsonObject) -> Vec<String> {
    let text = |key: &str| args.get(key).and_then(|value| value.as_str());
    let path = || {
        text("path")
            .map(|path| vec![path.to_owned()])
            .unwrap_or_default()
    };
    match tool_name {
        "write" => path(),
        "ast_rewrite" => {
            // A dry run writes nothing (ast/mod.rs run). The agent loop turns the string "true"
            // into a boolean before the tool runs (frank-agent normalize_value), so that is a dry
            // run too.
            let dry = match args.get("dryRun") {
                Some(serde_json::Value::Bool(flag)) => *flag,
                Some(serde_json::Value::String(text)) => text == "true",
                _ => false,
            };
            if dry { Vec::new() } else { path() }
        }
        // The edit tool runs an anchored payload when one is sent and ignores `path` (edit.rs run).
        "edit" => match text("anchor").or_else(|| text("input")) {
            Some(payload) => frank_tool_api::anchor_paths::named_paths(payload),
            None => path(),
        },
        _ => Vec::new(),
    }
}

/// The paths a run's write, edit and ast_rewrite calls named, held from each call's start until its
/// result. A call counts only once it ran and its result is not an error: a refused, bailed or
/// schema-rejected call wrote nothing.
#[derive(Debug, Clone, Default)]
pub struct WrittenPaths {
    /// Each held call's tool name and the paths its arguments named.
    pending: BTreeMap<String, (String, Vec<String>)>,
    done: Vec<String>,
}

impl WrittenPaths {
    /// A call's paths, held from its start until its result.
    pub fn started(&mut self, tool_call_id: &str, tool_name: &str, args: &frank_types::JsonObject) {
        let paths = written_paths(tool_name, args);
        if !paths.is_empty() {
            self.pending
                .insert(tool_call_id.to_owned(), (tool_name.to_owned(), paths));
        }
    }

    /// Settles a call by its end: its paths count only when it ran (duration_ms is Some) and its
    /// result is not an error.
    pub fn finished(
        &mut self,
        tool_call_id: &str,
        duration_ms: Option<u64>,
        is_error: bool,
        _details: Option<&serde_json::Value>,
    ) {
        let Some((_, paths)) = self.pending.remove(tool_call_id) else {
            return;
        };
        if duration_ms.is_none() || is_error {
            return;
        }
        self.done.extend(paths);
    }

    /// The paths of the calls that succeeded, in call order.
    pub fn paths(&self) -> Vec<String> {
        self.done.clone()
    }
}

/// The worktree git names for `dir`, `None` when `dir` is in no repo.
fn toplevel_at(dir: &Path) -> Option<PathBuf> {
    let out = git_at(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!top.is_empty()).then(|| PathBuf::from(top))
}

/// The common dir the git dir `git_dir` names (its `commondir` file, else itself), `None` when
/// `git_dir` is not a git dir: it lacks `HEAD`, or the common dir lacks `objects` or `refs`.
fn common_of(git_dir: &Path) -> Option<PathBuf> {
    git_dir.join("HEAD").symlink_metadata().ok()?;
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => git_dir.join(text.trim_end()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_dir.to_path_buf(),
        Err(_) => return None,
    };
    (common.join("objects").is_dir() && common.join("refs").is_dir()).then_some(common)
}

/// Linked worktree and submodule answers, keyed by the start dir and held with the mtime of its
/// `.git` file.
static GITFILE_COMMON_DIRS: LazyLock<Mutex<HashMap<PathBuf, (SystemTime, PathBuf)>>> =
    LazyLock::new(Mutex::default);

/// The git common dir of `repo`, spelled as `git -C repo rev-parse --git-common-dir` answers it
/// (a relative answer joined to `repo` and lexically normalized). Read from `.git`, `commondir`
/// and the dir layout with no process, because callers run on the daemon's loop thread.
/// `GIT_DIR`, `GIT_COMMON_DIR` and `GIT_CEILING_DIRECTORIES` are not consulted.
pub fn git_common_dir(repo: &Path) -> Option<PathBuf> {
    if !repo.is_dir() {
        return None;
    }
    let dot_git = repo.join(".git");
    let gitfile_mtime = std::fs::metadata(&dot_git)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .and_then(|meta| meta.modified().ok());
    if let Some(mtime) = gitfile_mtime
        && let Some((cached_at, common)) = GITFILE_COMMON_DIRS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
        && *cached_at == mtime
        && common.is_dir()
    {
        return Some(common.clone());
    }

    // git walks up the real path, after its chdir.
    let real = std::fs::canonicalize(repo).ok()?;
    for (depth, level) in real.ancestors().enumerate() {
        let entry = level.join(".git");
        match std::fs::metadata(&entry) {
            Ok(meta) if meta.is_file() => {
                // A bad `.git` file ends the search, as git dies on it.
                let text = std::fs::read_to_string(&entry).ok()?;
                let target = text
                    .strip_prefix("gitdir: ")?
                    .trim_end_matches(['\n', '\r']);
                let common = std::fs::canonicalize(common_of(&level.join(target))?).ok()?;
                if depth == 0
                    && let Some(mtime) = gitfile_mtime
                {
                    GITFILE_COMMON_DIRS
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(repo.to_path_buf(), (mtime, common.clone()));
                }
                return Some(common);
            }
            Ok(meta) if meta.is_dir() => {
                if let Some(common) = common_of(&entry) {
                    // For a plain `.git` dir git answers relatively: `.git`, `../.git`, ...
                    if common == entry {
                        let mut relative = repo.to_path_buf();
                        relative.extend(std::iter::repeat_n("..", depth));
                        relative.push(".git");
                        return Some(frank_fs::path_utils::lexical_normalize(&relative));
                    }
                    return std::fs::canonicalize(common).ok();
                }
            }
            _ => {}
        }
        // A bare repository, or a dir inside `.git`.
        if let Some(common) = common_of(level) {
            // At the start dir git answers `.`.
            if depth == 0 && common == level {
                return Some(frank_fs::path_utils::lexical_normalize(repo));
            }
            return std::fs::canonicalize(common).ok();
        }
    }
    None
}

/// `path` canonicalized when it exists, lexically normalized otherwise, so two spellings of
/// one dir (a symlinked prefix such as macOS `/tmp`) compare equal.
fn canonical_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| frank_fs::path_utils::lexical_normalize(path))
}

/// The parent of `repo`'s git common dir: for a linked worktree the main checkout, whose
/// object store every worktree of the repo shares. `None` when git names no common dir, or
/// when that parent is not a checkout of the same repo: a `--separate-git-dir` repo keeps its
/// git dir inside some unrelated checkout (say the git dir is `/outer/storage.git` while
/// `/outer` is another repo), and the parent's own common dir then differs from `repo`'s, so
/// admitting it would ask a foreign repo to judge the sha. The parent is admitted only when
/// its common dir, canonicalized, equals `repo`'s.
fn common_dir_parent(repo: &Path) -> Option<PathBuf> {
    let common = git_common_dir(repo)?;
    let parent = common.parent()?.to_path_buf();
    let parent_common = git_common_dir(&parent)?;
    (canonical_or_lexical(&common) == canonical_or_lexical(&parent_common)).then_some(parent)
}

/// The written path `resolved` relative to `toplevel`, `None` when it sits outside it. The
/// lexical strip covers the usual case; past a symlinked prefix the nearest existing ancestor
/// of `resolved` canonicalizes and the missing suffix below it joins back on unchanged.
fn tracked_relative(toplevel: &Path, resolved: &Path) -> Option<PathBuf> {
    if let Ok(rel) = resolved.strip_prefix(toplevel) {
        return Some(rel.to_path_buf());
    }
    let mut probe = resolved.parent()?.to_path_buf();
    loop {
        if probe.exists() {
            let suffix = resolved.strip_prefix(&probe).ok()?;
            let canonical = canonical_or_lexical(&probe).join(suffix);
            return canonical
                .strip_prefix(canonical_or_lexical(toplevel))
                .ok()
                .map(Path::to_path_buf);
        }
        probe = probe.parent()?.to_path_buf();
    }
}

/// Whether `toplevel`'s index tracks the written path `resolved` below it.
fn tracks_written(toplevel: &Path, resolved: &Path) -> bool {
    let Some(rel) = tracked_relative(toplevel, resolved) else {
        return false;
    };
    let rel = rel.to_string_lossy();
    git_at(toplevel, &["ls-files", "--error-unmatch", "--", &rel])
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// The git repos holding the run's written paths, each once in first-seen order. Each path is
/// resolved the way the tool that wrote it resolved it (`resolve_to_cwd`: `~`, `@` and `file://`
/// expand, a relative path joins `cwd`), and a path no repo holds is skipped. A run writes into repos
/// other than its start repo, so a sha those writes touched resolves there: the daemon's
/// settle and the task land read the same repos. A path whose intermediate dirs were deleted with
/// the lane worktree resolves from its nearest existing ancestor: `git -C` on a missing dir fails
/// before git can search upward. That climb is identity-bearing only when the enclosing repo
/// tracks the written path: a deleted intermediate dir may have been a separate nested checkout
/// (say the lane's own worktree inside `/outer`), and the enclosing repo does not track a new
/// file the lane wrote there, so without the `ls-files` check the climb would attribute the path
/// to `/outer`. A path whose parent still exists keeps the old behavior unchecked.
pub fn written_repos(written_paths: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut repos: Vec<PathBuf> = Vec::new();
    for written in written_paths {
        let Ok(resolved) = frank_fs::path_utils::resolve_to_cwd(written, cwd) else {
            continue;
        };
        let Some(mut probe) = resolved.parent().map(Path::to_path_buf) else {
            continue;
        };
        let mut climbed = false;
        loop {
            if probe.exists() {
                if let Some(top) = toplevel_at(&probe)
                    && !repos.contains(&top)
                    && !(climbed && !tracks_written(&top, &resolved))
                {
                    repos.push(top);
                }
                break;
            }
            climbed = true;
            let Some(parent) = probe.parent() else {
                break;
            };
            probe = parent.to_path_buf();
        }
    }
    repos
}

/// Appends `repo` to `candidates` when it is a surviving directory other than the run's own
/// cwd and not already present, so a fallback never re-asks the repo that just failed.
fn push_candidate(candidates: &mut Vec<PathBuf>, cwd: &Path, repo: &PathBuf) {
    if repo.as_path() != cwd && repo.is_dir() && !candidates.contains(repo) {
        candidates.push(repo.clone());
    }
}

/// One bounded refresh of `repo`'s `origin` remote-tracking refs for the sha claim check,
/// then a direct `<sha>` fetch for a non-tip sha the refspec fetch cannot name. Every
/// failure (no origin, offline, server refuses the sha) is ignored: the caller still
/// refuses `UnknownCommit` unless a later resolve succeeds. Returns after the refspec
/// fetch; the `<sha>` fetch runs only when the sha still does not resolve.
fn fetch_origin(repo: &Path, sha: &str) {
    let _ = git_at(repo, &["fetch", "--quiet", "origin"]);
    if rev_parse(repo, &format!("{sha}^{{commit}}")).is_none() {
        let _ = git_at(repo, &["fetch", "--quiet", "origin", sha]);
    }
}

/// Whether `repo` holds the commit `sha` names (`<sha>^{commit}` resolves in it). The claim check asks
/// each repo its writes touched before it refuses a `READY <sha>` as an unknown commit.
pub fn repo_holds(repo: &Path, sha: &str) -> bool {
    rev_parse(repo, &format!("{sha}^{{commit}}")).is_some()
}

/// The outcome of `check_gate_run` for a landing claim on a repo-held head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    /// The head has its gate proof: a green record, a passing `push` ledger row, or no gate check applies.
    Passed,
    /// `task.carGated` accepted an ungated head to ride a gated car: no gate ran on this head.
    CarGated,
}

/// The gate-run check a `GateMode::Final` landing claim passes: `commit` itself has its green record
/// (`gate_record::held`) or a passing `push` row in `steps`; a merge commit also passes on its first
/// parent's proof, since a merge landing gates the head it merges. A non-merge commit never passes on
/// its parent: gating a sha and committing once more must not leave the new tip checked. With no
/// `task.landScript` named, or the script absent from the repo, nothing gates and the check passes, and
/// so does a sha the repo does not hold: the claim repos resolve that. With `car_gated` set on
/// the ledger, the ledger's passing `push` row (or a merge parent's) is still checked first and
/// returns `GateOutcome::Passed`; a repo-held head with neither proof returns `GateOutcome::CarGated`
/// (no gate ran on it; it will ride a gated car that gates the merged head once, `task.carGated`),
/// not `Ok(())`.
pub fn check_gate_run(repo: &Path, commit: &str, gate: &GateLedger) -> Result<GateOutcome, RefuseReason> {
    if gate.lander.is_empty() || !repo.join(&gate.lander).is_file() {
        return Ok(GateOutcome::Passed);
    }
    let steps = &gate.steps;
    let Some(full) = rev_parse(repo, &format!("{commit}^{{commit}}")) else {
        return Ok(GateOutcome::Passed);
    };
    let Err(why) = crate::gate_record::held(repo, &full) else {
        return Ok(GateOutcome::Passed);
    };
    let record = format!("{full}: {why}");
    let parent = crate::gate_mode::is_merge(repo, &full).then(|| rev_parse(repo, &format!("{full}^"))).flatten();
    let ledger = std::fs::read_to_string(steps);
    let passed = ledger.as_ref().is_ok_and(|text| {
        text.lines().any(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            match cols.as_slice() {
                [run, _, short, "push", _, "PASS", _, ..] => {
                    *run != "land"
                        && !short.is_empty()
                        && (full.starts_with(*short)
                            || parent.as_deref().is_some_and(|p| p.starts_with(*short)))
                }
                _ => false,
            }
        })
    });
    if passed {
        return Ok(GateOutcome::Passed);
    }
    if gate.car_gated {
        return Ok(GateOutcome::CarGated);
    }
    match ledger {
        Ok(_) => Err(RefuseReason::NoGateRun(record)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(RefuseReason::NoGateRun(record)),
        Err(_) => Err(RefuseReason::GateLedgerUnreadable),
    }
}


/// The word an opener comparison reads: `word` with its trailing non-alphanumeric characters gone,
/// so an opener glued to punctuation, as `ROUTINE: here is why`, matches. Unicode-aware: a letter
/// is `char::is_alphanumeric`, so `ROUTINEé` stays itself. Applied to the parsed word and to the
/// configured openers alike, so both sides of the compare see the same rule.
pub fn opener_word(word: &str) -> &str {
    word.trim_start_matches("**")
        .trim_end_matches("**")
        .trim_end_matches(|c: char| !c.is_alphanumeric())
}

/// The first line's READY-line grammar, the one parser the opener gate, the daemon's settle
/// check and `task.autoLand` read: the opener word from `opener_word`, and the raw second token
/// when one follows. `None` when the line has no word or the word trims away. The token is
/// unvalidated: `landing_sha` applies the report-side shape, and only a token that passes it
/// reaches the claim check.
pub fn parse_ready_line(line: &str) -> Option<(String, Option<String>)> {
    let mut words = line.split_whitespace();
    let word = opener_word(words.next()?).to_owned();
    if word.is_empty() {
        return None;
    }
    Some((word, words.next().map(str::to_owned)))
}

const SOURCE_EXTENSIONS: [&str; 8] = ["rs", "ts", "tsx", "js", "py", "go", "toml", "sh"];

/// The source files a reply names with no `file:line` citation, when the run made no tool call.
/// `None` when the reply is clean. A heuristic over the reply text only: a whitespace token
/// counts as a source file when, after trimming backticks, quotes, brackets and punctuation, it
/// ends in one of the source extensions; it counts as a citation when it is such a file followed
/// by `:` and a line number, or a line range (`crates/x/src/y.rs:12`, `crates/x/src/y.rs:12-14`).
pub fn evidence_gap(reply: &str, tool_calls: usize) -> Option<Vec<String>> {
    if reply.is_empty() || tool_calls > 0 {
        return None;
    }
    let mut files: Vec<String> = Vec::new();
    for token in reply.split_whitespace() {
        let token = token.trim_matches(|c: char| "`\"'()[]{}<>,;.!?*:".contains(c));
        let citation = token.split_once(':').is_some_and(|(path, line)| {
            is_source_file(path) && line.starts_with(|c: char| c.is_ascii_digit())
        });
        if citation {
            return None;
        }
        if is_source_file(token) && !files.iter().any(|file| file == token) {
            files.push(token.to_owned());
        }
    }
    (!files.is_empty()).then_some(files)
}

/// Whether `token` is a path with a stem and one of `SOURCE_EXTENSIONS`.
fn is_source_file(token: &str) -> bool {
    token
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && SOURCE_EXTENSIONS.contains(&ext))
}

/// The landing sha a first line claims: `READY` with a following token of 7 to 40 hex digits, the
/// abbreviated form git prints. The claim check itself accepts the donor's wider 4-to-40 rev form
/// (`is_abbrev_hex_sha`), because `git rev-parse` does; a report names the sha it printed. `None`
/// when the line is no landing claim, and the `yield` tool then accepts the report unchecked: a
/// `READY` that names no commit, which a checkout lane's brief tells it to write, settles like a
/// `BLOCKED` or `ROUTINE` report.
pub fn landing_sha(line: &str) -> Option<String> {
    let (word, token) = parse_ready_line(line)?;
    if !word.eq_ignore_ascii_case("ready") {
        return None;
    }
    // `READY <sha>, with ...` claims the sha: punctuation after it is prose, as after the opener word.
    let token = token?;
    let sha = token.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    ((7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha.to_owned())
}

/// The sha a report's first line claims to land, when the run that wrote it may commit. This is the one
/// decision every reader of a `READY <sha>` makes: the yield gate, the `task` child landing, the adopt
/// path, the daemon's settle and the session archive's `ready_sha`. A run with no write grant cannot land
/// a commit, so its `READY <sha>` is a report, not a claim.
pub fn landing_claim(report: &str, write: bool) -> Option<String> {
    if !write {
        return None;
    }
    landing_sha(report.trim_start().lines().next()?)
}

impl GitView for ProcessGitView {
    fn check_landing(
        &self,
        sha: &str,
        named_ref: &str,
        written_paths: &[String],
    ) -> Result<(), RefuseReason> {
        match self.resolve_commit(sha) {
            Ok(commit) => self.check_resolved(&commit, named_ref),
            // A sha the run's repo does not know may name a commit in a claim repo: an
            // investigation lane commits its report to the vault repo and yields that sha. A sha
            // the run's own writes touched lives in a repo the run wrote to, so those repos are
            // tried after the claim repos. Every candidate repo is tried (below); one
            // no repo knows stays refused.
            Err(RefuseReason::UnknownCommit) => {
                let written = written_repos(written_paths, &self.cwd);
                // The run's cwd may be gone (its lane worktree removed after the commit), so
                // `git -C cwd` fails rc128 and a real head lands here as unknown. Worktrees
                // share one object store through the common dir, so after the claim and
                // written repos also try each one's common dir parent (the main checkout):
                // a surviving repo of the same repo resolves the sha there. With no
                // surviving repo path stored anywhere, nothing resolves and the sha stays
                // refused below.
                let mut candidates: Vec<PathBuf> = Vec::new();
                for repo in self.claim_repos.iter().chain(&written) {
                    push_candidate(&mut candidates, &self.cwd, repo);
                }
                let bases = candidates.clone();
                for repo in &bases {
                    if let Some(main) = common_dir_parent(repo) {
                        push_candidate(&mut candidates, &self.cwd, &main);
                    }
                }
                let mut first_refusal: Option<RefuseReason> = None;
                for repo in &candidates {
                    let view = Self {
                        lane_dir: None,
                        cwd: repo.clone(),
                        common_dir: git_common_dir(repo),
                        branch: None,
                        landed_base: None,
                        trunk: self.trunk.clone(),
                        claim_repos: Vec::new(),
                        gate_steps: self.gate_steps.clone(),
                    };
                    if let Ok(commit) = view.resolve_commit(sha) {
                        match view.check_resolved(&commit, named_ref) {
                            Ok(()) => return Ok(()),
                            // A repo that holds the sha with a HEAD that does not contain it
                            // (say a sibling worktree) must not veto the checkout that does:
                            // try the rest, keeping the first refusal so a sha that resolves
                            // somewhere but passes nowhere refuses with that reason, never
                            // UnknownCommit, as with the single-candidate fallbacks before.
                            Err(reason) => {
                                if first_refusal.is_none() {
                                    first_refusal = Some(reason);
                                }
                            }
                        }
                    }
                }
                // No candidate holds the sha. A sha pushed to origin under a ref
                // this checkout never fetched is unknown above, so refresh each
                // repo's remote-tracking refs once and re-run the whole check
                // there. Fetch lives only here, in the UnknownCommit fallback:
                // `repo_holds` and the other read-only paths must never mutate
                // the repo they inspect. A fetch alone never accepts; the
                // re-resolved verdict decides, and a failed fetch (offline, no
                // origin) falls through to the refusal below.
                if first_refusal.is_none() && is_abbrev_hex_sha(sha)
                    && let Some(result) = self.fetch_retry(sha, named_ref, &candidates)
                {
                    return result;
                }
                match first_refusal {
                    Some(reason) => Err(reason),
                    // The lane directory itself is gone and no surviving repo resolved
                    // the sha even after the fetch retry: report the gone directory as
                    // itself, not as an unknown commit. A live cwd keeps UnknownCommit.
                    None if !self.cwd.exists() => Err(RefuseReason::GoneDirectory(
                        self.cwd.display().to_string(),
                    )),
                    None => Err(RefuseReason::UnknownCommit),
                }
            }
            Err(reason) => Err(reason),
        }
    }
}

impl ProcessGitView {
    /// After a bounded `origin` fetch in each deduped repo (the run's cwd first, then
    /// `candidates`), re-resolve `sha` there and return that repo's `check_resolved`
    /// verdict. Only called from the `UnknownCommit` fallback, once per repo. `None`
    /// when no fetched repo resolves the sha, so the caller keeps its refusal below.
    fn fetch_retry(
        &self,
        sha: &str,
        named_ref: &str,
        candidates: &[PathBuf],
    ) -> Option<Result<(), RefuseReason>> {
        let mut repos: Vec<PathBuf> = Vec::new();
        if self.cwd.is_dir() && !repos.contains(&self.cwd) {
            repos.push(self.cwd.clone());
        }
        for repo in candidates {
            if repo.is_dir() && !repos.contains(repo) {
                repos.push(repo.clone());
            }
        }
        let mut verdict: Option<Result<(), RefuseReason>> = None;
        for repo in repos {
            fetch_origin(&repo, sha);
            let is_cwd = repo == self.cwd;
            let common_dir = if is_cwd { self.common_dir.clone() } else { git_common_dir(&repo) };
            let view = Self {
                cwd: repo,
                common_dir,
                lane_dir: if is_cwd { self.lane_dir.clone() } else { None },
                branch: if is_cwd { self.branch.clone() } else { None },
                landed_base: if is_cwd { self.landed_base.clone() } else { None },
                trunk: self.trunk.clone(),
                claim_repos: Vec::new(),
                gate_steps: self.gate_steps.clone(),
            };
            let Ok(commit) = view.resolve_commit(sha) else {
                continue;
            };
            let result = view.check_resolved(&commit, named_ref);
            if result.is_ok() {
                return Some(Ok(()));
            }
            if verdict.is_none() {
                verdict = Some(result);
            }
        }
        verdict
    }

    /// The landing checks over a commit the view's own repo resolved.
    fn check_resolved(&self, commit: &str, named_ref: &str) -> Result<(), RefuseReason> {
        // A lane landing claim names the lane's own head. A sha the land line already held when
        // the run's tools mounted was landed before the lane ran, and the claim is fake (#420's
        // READY 8a4359df); one the land line gained during the run can be the run's own work,
        // which the root lands after the yield and a deep seat lands mid-run. The base is
        // persisted at the chat's first build, so a rebuilt or resumed lane reads the run's
        // start back instead of re-reading git. The donor's named ref is the land line
        // itself, where already-landed is the pass; the yield tool always passes the lane's
        // `HEAD`.
        if named_ref != DEFAULT_NAMED_REF {
            self.refuse_already_landed(commit)?;
        }
        let tip = self.resolve_ref(named_ref)?;
        let anc = self
            .git(&["merge-base", "--is-ancestor", commit, &tip])
            .ok_or(RefuseReason::GitUnavailable)?;
        // A lane that was not spawned isolated shares its cwd with the base branch, so its own
        // head sits on the unit branch it pushed instead (#420's lane-example, lane-example,
        // lane-example, lane-example). A remote ref other than the land line at the commit is that
        // pushed branch. A merge commit the landing flow created (`land-branch.sh` lands a merge
        // of the unit branch into master) is reachable from no lane HEAD and no remote branch
        // but the land line; since the run's start is already refused above, a commit the land
        // line holds now landed during the run and is the run's own. The donor's
        // named ref is the land line, whose pass is "the unit landed", so neither fallback is
        // its rule.
        let on_lane_refs = match anc.status.code() {
            Some(0) => true,
            Some(1) => {
                named_ref != DEFAULT_NAMED_REF
                    && (self.pushed_to_origin(commit)?
                        || self.held_by_land_line(commit)?
                        || self.on_lane_side_branch(commit)?)
            }
            _ => return Err(RefuseReason::GitUnavailable),
        };
        if !on_lane_refs {
            return Err(RefuseReason::NotAncestor);
        }
        let parent = self
            .git(&["rev-parse", "--verify", &format!("{commit}^")])
            .ok_or(RefuseReason::GitUnavailable)?;
        if !parent.status.success() {
            return Err(RefuseReason::MissingParent);
        }
        let diff = self
            .git(&[
                "diff-tree",
                "-r",
                "--name-only",
                &format!("{commit}^"),
                commit,
            ])
            .ok_or(RefuseReason::GitUnavailable)?;
        if !diff.status.success() {
            return Err(RefuseReason::GitUnavailable);
        }
        if !String::from_utf8_lossy(&diff.stdout)
            .lines()
            .any(|line| !line.trim().is_empty())
        {
            return Err(RefuseReason::EmptyDiff);
        }
        match &self.gate_steps {
            Some(gate) if gate.mode == GateMode::Final => {
                // A gone or broken lane worktree has no lander file; the main checkout shares its gate record refs.
                check_gate_run(self.repo_dir(), commit, gate).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    /// Whether the land line holds `commit` now. Paired with `refuse_already_landed`, which
    /// refused everything it held at the run's start, so a yes means the landing happened during
    /// the run. A repo with no land line holds nothing by it, not a resolution failure:
    /// the caller's own checks then decide, the way they did before the fallback existed.
    fn held_by_land_line(&self, commit: &str) -> Result<bool, RefuseReason> {
        let Some(out) = self
            .git(&["rev-parse", "--verify", "--quiet", &self.trunk])
            .filter(|out| out.status.success())
        else {
            return Ok(false);
        };
        let tip = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if tip.is_empty() {
            return Ok(false);
        }
        let anc = self
            .git(&["merge-base", "--is-ancestor", commit, &tip])
            .ok_or(RefuseReason::GitUnavailable)?;
        Ok(anc.status.code() == Some(0))
    }
}

impl ProcessGitView {
    /// Resolves a ref to its commit id, `UnknownRef` when git does not know it. `HEAD` of a `cwd`
    /// that is no working checkout of the repo is the run's saved branch, when that still resolves:
    /// the common dir's `HEAD` is the main checkout's, which does not hold the lane's commits.
    fn resolve_ref(&self, rev: &str) -> Result<String, RefuseReason> {
        if rev == "HEAD"
            && let (Some(common), Some(branch)) = (&self.common_dir, &self.branch)
            && !self.cwd_is_checkout(common)
        {
            let spec = format!("{branch}^{{commit}}");
            let out = self
                .git(&["rev-parse", "--verify", "--quiet", &spec])
                .ok_or(RefuseReason::GitUnavailable)?;
            let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() && !id.is_empty() {
                return Ok(id);
            }
        }
        let out = self
            .git(&["rev-parse", "--verify", rev])
            .ok_or(RefuseReason::GitUnavailable)?;
        if !out.status.success() {
            return Err(RefuseReason::UnknownRef);
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.is_empty() {
            Err(RefuseReason::UnknownRef)
        } else {
            Ok(id)
        }
    }

    /// Refuses when the land line already held `commit` when the run's tools mounted
    /// (`landed_base`). Nothing is refused in a run whose land line did not resolve then: there
    /// is no record of what it held.
    fn refuse_already_landed(&self, commit: &str) -> Result<(), RefuseReason> {
        let Some(base) = &self.landed_base else {
            return Ok(());
        };
        let landed = self
            .git(&["merge-base", "--is-ancestor", commit, base])
            .ok_or(RefuseReason::GitUnavailable)?;
        match landed.status.code() {
            Some(0) => Err(RefuseReason::AlreadyLanded),
            Some(1) => Ok(()),
            _ => Err(RefuseReason::GitUnavailable),
        }
    }

    /// Whether a remote-tracking ref other than the land line sits at `commit`, which is the
    /// lane's pushed unit branch. `origin/HEAD -> origin/master` is the symbolic line to the
    /// land line, not a branch of the lane's.
    fn pushed_to_origin(&self, commit: &str) -> Result<bool, RefuseReason> {
        let out = self
            .git(&["branch", "-r", "--points-at", commit])
            .ok_or(RefuseReason::GitUnavailable)?;
        if !out.status.success() {
            return Err(RefuseReason::GitUnavailable);
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .any(|name| !name.is_empty() && !name.contains(" -> ") && name != DEFAULT_NAMED_REF))
    }

    /// Whether a local branch checked out in a worktree under this lane's folder (`lane_dir`, where
    /// the lane's own worktree and any second worktree it made sit) has `commit` in its history.
    /// Another lane's folder is a sibling of this one, so its commits are not owned here. The caller
    /// has already refused what the land line held at the run's start.
    fn on_lane_side_branch(&self, commit: &str) -> Result<bool, RefuseReason> {
        let Some(lane_dir) = self.lane_dir.as_deref() else {
            return Ok(false);
        };
        let out = self
            .git(&["worktree", "list", "--porcelain"])
            .ok_or(RefuseReason::GitUnavailable)?;
        if !out.status.success() {
            return Err(RefuseReason::GitUnavailable);
        }
        let listing = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut worktree: Option<&str> = None;
        for line in listing.lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                worktree = Some(path);
            } else if let Some(branch) = line.strip_prefix("branch ")
                && let Some(path) = worktree
                && std::path::Path::new(path).starts_with(lane_dir)
            {
                let owns = self
                    .git(&["merge-base", "--is-ancestor", commit, branch])
                    .ok_or(RefuseReason::GitUnavailable)?;
                match owns.status.code() {
                    Some(0) => return Ok(true),
                    Some(1) => {}
                    _ => return Err(RefuseReason::GitUnavailable),
                }
            }
        }
        Ok(false)
    }
}
pub fn check_claim_with_paths(
    claim: &YieldClaim,
    counts: CallCounts,
    named_ref: &str,
    git_view: &impl GitView,
    written_paths: &[String],
) -> ClaimVerdict {
    match claim {
        YieldClaim::Status => {
            return ClaimVerdict::Refuse {
                claimed: claim.claimed_text(),
                mutating: counts.mutating,
                non_mutating: counts.non_mutating,
                unknown: counts.unknown,
                reason: RefuseReason::MissingReceipt,
            };
        }
        YieldClaim::StatusWithReceipt { receipt } => {
            if receipt.names_proof() {
                return ClaimVerdict::Accept;
            }
            return ClaimVerdict::Refuse {
                claimed: claim.claimed_text(),
                mutating: counts.mutating,
                non_mutating: counts.non_mutating,
                unknown: counts.unknown,
                reason: RefuseReason::MissingReceipt,
            };
        }
        _ => {}
    }
    if let Some(path) = match claim {
        YieldClaim::Path { path } | YieldClaim::LandingAndPath { path, .. } => Some(path.as_str()),
        _ => None,
    } && !written_paths.iter().any(|written| written == path)
    {
        return ClaimVerdict::Refuse {
            claimed: claim.claimed_text(),
            mutating: counts.mutating,
            non_mutating: counts.non_mutating,
            unknown: counts.unknown,
            reason: RefuseReason::ClaimedPathNotWritten,
        };
    }
    match claim {
        YieldClaim::Path { .. } => ClaimVerdict::Accept,
        YieldClaim::Landing { .. } | YieldClaim::LandingAndPath { .. } => {
            check_landing_claim(claim, counts, named_ref, git_view, written_paths)
        }
        YieldClaim::Status | YieldClaim::StatusWithReceipt { .. } => unreachable!(),
    }
}

fn check_landing_claim(
    claim: &YieldClaim,
    counts: CallCounts,
    named_ref: &str,
    git_view: &impl GitView,
    written_paths: &[String],
) -> ClaimVerdict {
    let claimed = claim.claimed_text();
    if counts.mutating == 0 && counts.unknown == 0 {
        return ClaimVerdict::Refuse {
            claimed,
            mutating: counts.mutating,
            non_mutating: counts.non_mutating,
            unknown: counts.unknown,
            reason: RefuseReason::NoMutatingToolCalls,
        };
    }
    if counts.mutating == 0 && counts.unknown > 0 {
        return ClaimVerdict::NotAdjudicated {
            claimed,
            mutating: counts.mutating,
            non_mutating: counts.non_mutating,
            unknown: counts.unknown,
            reason: NotAdjudicatedReason::UnknownOnly,
        };
    }
    let sha = match claim {
        YieldClaim::Landing { sha } | YieldClaim::LandingAndPath { sha, .. } => sha,
        _ => "",
    };
    match git_view.check_landing(
        sha,
        if named_ref.is_empty() {
            DEFAULT_NAMED_REF
        } else {
            named_ref
        },
        written_paths,
    ) {
        Ok(()) => ClaimVerdict::Accept,
        Err(reason) => ClaimVerdict::Refuse {
            claimed,
            mutating: counts.mutating,
            non_mutating: counts.non_mutating,
            unknown: counts.unknown,
            reason,
        },
    }
}

