//! The `find` tool: files and directories matching a glob, relative to the search directory. Port
//! of pi's `core/tools/find.ts` at a pinned commit. Pi runs `fd --glob --hidden`; this walks in
//! process with `ignore` (hidden entries listed, ignore files honored) and matches with
//! `globset`, the glob engine fd compiles `--glob` patterns with. Cut: pluggable operations (no
//! remote caller in M1).
//!
//! The `query` ranking is lifted from the donor's fuzzy finder.
//! Source: earlier Frank crates/frank_natives/src/fd.rs at b134a9536, lines 6-16 (options),
//! 28-33 (match), 35-72 (`fuzzy_score`), 81-99 (ranking).

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use ignore::WalkBuilder;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use frank_machine::host::bash_config::BashConfig;
use frank_machine::host::{FileKind, HostBinding, ToolHost};
use frank_sandbox::Sandbox;
use frank_settings::tool_tuning::ToolTuning;
use frank_tool_api::output::Notices;
use frank_tool_api::spill::{Spill, SpillConfig};
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::format_size;
use frank_fs::path_utils::resolve_to_cwd;
use frank_types::ToolName;

mod fields;
pub const NAME: ToolName = ToolName::new("find");

use crate::env::{Entry, Env, QueryJudge, Refuser};
use crate::jobs::Jobs;
use crate::walk_limit::{WalkLimit, record_wait};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

const FIND_SNIPPET: &str = "Find files by glob pattern (respects .gitignore)";

/// The line `jobs` lists a background search by: what the call searched for and where.
fn task_command(args: &JsonObject) -> String {
    let pattern = args
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|pattern| !pattern.is_empty());
    let named = pattern
        .or_else(|| args.get("query").and_then(Value::as_str))
        .or_else(|| args.get("fuzzy").and_then(Value::as_str))
        .unwrap_or("");
    let root = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("the working directory");
    format!("find {named} in {root}")
}

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: true,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(
            FindTool::new(
                &env.config.hosts.binding(NAME),
                env.limits,
                &env.config.tools,
                &env.config.bash,
                env.scratch_dir,
                env.text.common.aborted.clone(),
                env.sandbox,
            )
            .with_judge(env.host.services.find_judge.clone())
            .with_index(crate::env::refuser(env.host))
            .with_jobs(
                env.host.services.jobs.clone(),
                env.async_threshold_secs,
                env.jobs_active,
                env.lane_without_yield,
            ),
        ),
        prompt_snippet: Some(FIND_SNIPPET),
    }))
}

#[derive(Clone)]
pub struct FindTool {
    /// The host this search walks, and the directory a relative path resolves under.
    host: HostBinding,
    limits: ToolLimits,
    spill: Spill,
    /// Built once: the description carries the configured limits and depth, and `definition`
    /// returns a reference.
    definition: Tool,
    /// The text a cancelled search fails with, from the text table.
    aborted: String,
    /// `tools.find.max_depth`: how many directory levels a fuzzy search walks.
    max_depth: usize,
    walk_limit: WalkLimit,
    /// Refuses a relative path that escapes the working directory.
    sandbox: Sandbox,
    /// The run's job registry and the `bash.asyncThresholdSecs` window. A search that outlives the
    /// window moves to a background job, as a bash command does: `jobs` reads it and its result
    /// arrives as a message. `None` keeps every search in the call.
    jobs: Option<Arc<Jobs>>,
    async_threshold_secs: f64,
    jobs_active: bool,
    lane_without_yield: bool,
    /// The semantic `query` judge. `None` leaves `query` answering that it has no judge.
    judge: Option<Rc<dyn QueryJudge>>,
    /// The session index: a walk never enters it, and a `path` that names it is an error. `None` for a
    /// host in a process that opens no index.
    index: Option<Refuser>,
}

impl FindTool {
    pub fn new(
        host: &HostBinding,
        limits: ToolLimits,
        tools: &ToolTuning,
        bash: &BashConfig,
        scratch_dir: &Path,
        aborted: String,
        sandbox: &Sandbox,
    ) -> Self {
        Self {
            host: host.clone(),
            spill: Spill::new(
                &limits,
                &SpillConfig {
                    spill_dir: bash.spill_dir.clone(),
                    spill_file_prefix: bash.spill_file_prefix.clone(),
                    spill_file_extension: bash.spill_file_extension.clone(),
                    spill_max_bytes: bash.spill_max_bytes,
                    spill_max_total_bytes: bash.spill_max_total_bytes,
                    spill_retain_secs: bash.spill_retain_secs,
                    spill_protect_secs: bash.spill_protect_secs,
                },
                scratch_dir,
            ),
            definition: definition(limits, tools.find.max_depth),
            limits,
            aborted,
            max_depth: tools.find.max_depth,
            walk_limit: WalkLimit::new(tools),
            sandbox: sandbox.clone(),
            judge: None,
            index: None,
            jobs: None,
            async_threshold_secs: 0.0,
            jobs_active: false,
            lane_without_yield: false,
        }
    }

    /// The session index that `find` keeps out of its walks.
    pub fn with_index(mut self, index: Option<Refuser>) -> Self {
        self.index = index;
        self
    }

    /// The run's job registry and the hand-off window `bash.asyncThresholdSecs` sets, with whether
    /// the run has the `jobs` tool and whether its lane loses its jobs when the run ends.
    pub fn with_jobs(
        mut self,
        jobs: Arc<Jobs>,
        async_threshold_secs: f64,
        jobs_active: bool,
        lane_without_yield: bool,
    ) -> Self {
        self.jobs = Some(jobs);
        self.async_threshold_secs = async_threshold_secs;
        self.jobs_active = jobs_active;
        self.lane_without_yield = lane_without_yield;
        self
    }

    /// The semantic `query` judge, from the run's `find_judge` seam.
    pub fn with_judge(mut self, judge: Option<Rc<dyn QueryJudge>>) -> Self {
        self.judge = judge;
        self
    }

    /// The semantic judge, or the reason there is none.
    fn judge(&self) -> Result<&Rc<dyn QueryJudge>> {
        match &self.judge {
            Some(judge) => Ok(judge),
            None => bail!("find's semantic `query` has no judge: build the tool with `with_judge`"),
        }
    }

    async fn find_files(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let pattern = match args.get("pattern") {
            None => "",
            Some(value) => value.as_str().context("`pattern` must be a string")?,
        };
        let pattern = drop_leading_dot_slash(pattern);
        let string_arg = |name: &str| -> Result<Option<&str>> {
            match args.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok((!text.is_empty()).then_some(text.as_str())),
                Some(_) => bail!("`{name}` must be a string"),
            }
        };
        let query = string_arg("query")?;
        let fuzzy = string_arg("fuzzy")?;
        if query.is_some() && fuzzy.is_some() {
            bail!("give `query` (plain language) or `fuzzy` (file names), not both");
        }
        let extra: Vec<String> = match args.get("grepKeywords") {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => value
                .as_array()
                .with_context(|| "`grepKeywords` must be an array of strings")?
                .iter()
                .map(|entry| {
                    entry
                        .as_str()
                        .map(str::to_owned)
                        .with_context(|| "`grepKeywords` must hold strings only")
                })
                .collect::<Result<Vec<_>>>()?,
        };
        if let Some(path) = args.get("path").and_then(Value::as_str) {
            self.host.check_read(&crate::env::SandboxPolicy(&self.sandbox), path)?;
        }
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let limit = match args.get("limit").and_then(Value::as_f64) {
            None => self.limits.find_limit,
            Some(n) if n.fract() == 0.0 && n >= 1.0 => n as usize,
            Some(n) => bail!("limit must be a whole number of at least 1, got {n}"),
        };
        let include_hidden = args.get("hidden").and_then(Value::as_bool).unwrap_or(true);
        let gitignore = GitIgnore::from_args(args);

        let search_dir = resolve_to_cwd(path, self.host.cwd())?;
        let Some(stat) = self.host.host().stat(&search_dir).await? else {
            bail!("Path not found: {}", search_dir.display());
        };
        let root = search_root(&self.host, &search_dir, stat.kind)?;

        if crate::env::holds(self.index.as_ref(), root.path()) {
            bail!(
                "`{}` is the session index database; find does not search it",
                search_dir.display()
            );
        }

        let walk = FindWalk {
            include_hidden,
            gitignore,
            max_depth: fuzzy.map(|_| self.max_depth),
            index: self.index.clone(),
            limit: self.walk_limit,
        };
        let retain = if query.is_some() {
            Retain::Every
        } else if let Some(fuzzy) = fuzzy {
            Retain::Fuzzy {
                query: fuzzy.to_owned(),
                limit,
            }
        } else {
            Retain::Newest(limit)
        };
        // Named from the requested path, not the walk root: a link keeps the name the call gave, and
        // a file is named against its directory.
        let base = match &root {
            SearchRoot::Dir(_) => search_dir.as_path(),
            SearchRoot::File(_) => search_dir.parent().unwrap_or(search_dir.as_path()),
        };
        let named = named_dir(base, self.host.cwd(), pattern);
        let Walked {
            candidates,
            unreadable,
            cut,
            waited,
        } = match &root {
            SearchRoot::Dir(dir) => {
                walk_candidates(
                    &self.host,
                    dir,
                    &search_dir,
                    named,
                    pattern,
                    walk,
                    retain,
                    cancel,
                    &self.aborted,
                )
                .await?
            }
            SearchRoot::File(_) => walk_file(&search_dir, named, pattern, retain)?,
        };
        let mut notices = Notices::default();
        if unreadable > 0 {
            let noun = if unreadable == 1 {
                "directory"
            } else {
                "directories"
            };
            notices.add(
                format!("{unreadable} unreadable {noun} skipped, so results are partial"),
                "unreadableDirectories",
                json!(unreadable),
            );
        }
        if cut {
            let advice = if query.is_none() && fuzzy.is_none() {
                "The newest-first list covers only the files visited. Narrow the path or pattern"
            } else {
                "Narrow the path"
            };
            self.walk_limit.note(&mut notices, advice);
        }
        if let Some(query) = query {
            let judge = self.judge()?;
            let files = candidates
                .into_iter()
                .filter(|candidate| !candidate.is_dir)
                .map(|candidate| {
                    let path = base.join(&candidate.path);
                    (candidate.display(), path)
                })
                .collect();
            // Same tools.walkDeadlineSecs key, as one fresh deadline for ranking after the walk.
            let deadline = self.walk_limit.deadline().instant();
            let text = judge.search(query, &extra, files, cancel, deadline).await?;
            let mut result = notices.into_result(text);
            record_wait(&mut result, waited);
            return Ok(result);
        }
        let results = match fuzzy {
            Some(fuzzy) => rank_by_query(candidates, fuzzy, limit),
            None => newest_first_paths(candidates, limit),
        };
        if results.is_empty() {
            let message = match fuzzy {
                _ if cut => "No files found in the part walked",
                Some(_) => "No files found matching fuzzy query",
                None => "No files found matching pattern",
            };
            let mut result = notices.into_result(message.to_owned());
            record_wait(&mut result, waited);
            return Ok(result);
        }

        if results.len() >= limit {
            notices.add(
                format!(
                    "{limit} results limit reached. Use limit={} for more, or refine pattern",
                    limit.saturating_mul(self.limits.limit_hint_multiplier)
                ),
                "resultLimitReached",
                json!(limit),
            );
        }
        let output = notices.truncate_bytes(&results.join("\n"), self.limits, &self.spill);
        let mut result = notices.into_result(output);
        record_wait(&mut result, waited);
        Ok(result)
    }
}

impl AgentTool for FindTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            fields::check(args)?;
            // A walk past `bash.asyncThresholdSecs` moves to a job, as a bash command does, so a
            // slow tree never holds the agent's turn. The job outlives this call: its result
            // reaches the model as a message when it settles.
            if let Some(jobs) = &self.jobs
                && self.jobs_active
                && self.async_threshold_secs > 0.0
                && !jobs.at_capacity()
            {
                let command = task_command(args);
                let tool = self.clone();
                let args = args.clone();
                return jobs
                    .run_task_within(
                        command,
                        self.async_threshold_secs,
                        self.lane_without_yield,
                        cancel,
                        move |job| Box::pin(async move { tool.find_files(&args, &job).await }),
                    )
                    .await;
            }
            self.find_files(args, cancel).await
        })
    }
}

fn definition(limits: ToolLimits, max_depth: usize) -> Tool {
    let description = format!(
        "Search the workspace. Name one of `pattern`, `query`, `fuzzy` or `path`. `pattern` lists files newest first; `fuzzy` ranks file names; `query` ranks line ranges by a plain-language description. Output capped at {}.",
        format_size(limits.max_bytes),
    );
    Tool {
        name: NAME.as_str().to_owned(),
        description,
        parameters: json!({
            "type": "object", "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob; `**` is every entry",
                },
                "query": {
                    "type": "string",
                    "description": "See `docs://docs/tools.md#find`.",
                },
                "grepKeywords": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Extra `query` keywords",
                },
                "fuzzy": {
                    "type": "string",
                    "description": format!(
                        "Files only, at most {max_depth} levels deep."
                    ),
                },
                "path": {
                    "type": "string",
                },
                "limit": {
                    "type": "number",
                    "description": format!("Default {}", limits.find_limit),
                },
                "hidden": {
                    "type": "boolean",
                    "description": "Dot entries and .git; default true",
                },
                "gitignore": {
                    "type": "boolean",
                    "description": GITIGNORE_DESCRIPTION,
                },
            },
        }),
    }
}

pub(super) const GITIGNORE_DESCRIPTION: &str =
    "Default true; also .git/info/exclude and global";

#[derive(Clone, Copy)]
pub struct GitIgnore(bool);

impl GitIgnore {
    pub fn from_args(args: &serde_json::Map<String, Value>) -> Self {
        Self(
            args.get("gitignore")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        )
    }

    pub fn apply(self, walk: &mut WalkBuilder, root: &Path) {
        walk.git_ignore(self.0)
            .git_global(self.0)
            .git_exclude(self.0);
        // require_git(false) is what fd's --no-require-git does, and it is needed outside a
        // repo for .gitignore to apply at all. It is not used inside a repo: ignore 0.4.33
        // applies .gitignore files above the repo root when require_git is off (dir.rs:560-593).
        if self.0 && !inside_git_repo(root) {
            walk.require_git(false);
        }
    }
}

/// What a search path names: a directory the walk reads, or a file that is its own one result.
/// Both carry the path the index check reads, which is the link's target on this machine.
enum SearchRoot {
    Dir(PathBuf),
    File(PathBuf),
}

impl SearchRoot {
    fn path(&self) -> &Path {
        match self {
            Self::Dir(path) | Self::File(path) => path.as_path(),
        }
    }
}

/// Traversal options for one walk (the donor's `FdOptions` shape).
struct FindWalk {
    include_hidden: bool,
    gitignore: GitIgnore,
    /// `None` walks without a depth cap.
    max_depth: Option<usize>,
    /// The session index a local walk never enters.
    index: Option<Refuser>,
    /// The process-wide slot a local walk takes and the deadline it stops at.
    limit: WalkLimit,
}

enum Retain {
    Every,
    Newest(usize),
    Fuzzy { query: String, limit: usize },
}

/// The matches a walk has kept, in the shape its `Retain` chose. Each heap's max is the worst kept
/// entry, the one a better match evicts.
enum Kept {
    Every(Vec<Candidate>),
    Newest {
        limit: usize,
        seen: usize,
        heap: BinaryHeap<Hit<NewestKey>>,
    },
    Fuzzy {
        query: String,
        limit: usize,
        heap: BinaryHeap<Hit<QueryMatch>>,
    },
}

#[derive(PartialEq, Eq)]
struct NewestKey {
    modified: SystemTime,
    seq: usize,
}

impl Ord for NewestKey {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .modified
            .cmp(&self.modified)
            .then(self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for NewestKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Hit<K> {
    key: K,
    candidate: Candidate,
}

impl<K: PartialEq> PartialEq for Hit<K> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<K: Eq> Eq for Hit<K> {}

impl<K: Ord> PartialOrd for Hit<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord> Ord for Hit<K> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

impl Kept {
    fn new(retain: Retain) -> Self {
        match retain {
            Retain::Every => Self::Every(Vec::new()),
            Retain::Newest(limit) => Self::Newest {
                limit,
                seen: 0,
                heap: BinaryHeap::new(),
            },
            Retain::Fuzzy { query, limit } => Self::Fuzzy {
                query,
                limit,
                heap: BinaryHeap::new(),
            },
        }
    }

    fn full(&self) -> bool {
        matches!(self, Self::Newest { limit, heap, .. } if heap.len() >= *limit)
    }

    fn keep(&mut self, candidate: Candidate) {
        match self {
            Self::Every(all) => all.push(candidate),
            Self::Newest { limit, seen, heap } => {
                let modified = candidate.modified.unwrap_or(SystemTime::UNIX_EPOCH);
                let key = NewestKey {
                    modified,
                    seq: *seen,
                };
                *seen += 1;
                if heap.len() < *limit {
                    heap.push(Hit { key, candidate });
                } else if let Some(mut worst) = heap
                    .peek_mut()
                    .filter(|worst| modified > worst.key.modified)
                {
                    *worst = Hit { key, candidate };
                }
            }
            Self::Fuzzy { query, limit, heap } => {
                let Some(key) = fuzzy_hit(query, &candidate) else {
                    return;
                };
                let hit = Hit { key, candidate };
                if heap.len() < *limit {
                    heap.push(hit);
                } else if let Some(mut worst) = heap.peek_mut().filter(|worst| hit < **worst) {
                    *worst = hit;
                }
            }
        }
    }

    fn into_candidates(self) -> Vec<Candidate> {
        match self {
            Self::Every(all) => all,
            Self::Newest { heap, .. } => into_walk_order(heap),
            Self::Fuzzy { heap, .. } => heap.into_iter().map(|hit| hit.candidate).collect(),
        }
    }
}

/// Sorted back into walk order, so the listing's stable sort breaks ties as the full list did.
fn into_walk_order(heap: BinaryHeap<Hit<NewestKey>>) -> Vec<Candidate> {
    let mut hits = heap.into_vec();
    hits.sort_by_key(|hit| hit.key.seq);
    hits.into_iter().map(|hit| hit.candidate).collect()
}

/// One walked entry, its path relative to the walk root.
struct Candidate {
    path: PathBuf,
    is_dir: bool,
    modified: Option<SystemTime>,
}

impl Candidate {
    /// The slash-joined relative path, with a trailing `/` on directories.
    fn display(&self) -> String {
        let mut shown = self
            .path
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if self.is_dir {
            shown.push('/');
        }
        shown
    }
}

/// One fuzzy hit (the donor's `FdMatch` shape). Higher `score` sorts first; ties break by path.
#[derive(Debug, PartialEq, Eq)]
struct QueryMatch {
    path: String,
    score: i64,
}

impl Ord for QueryMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.path.cmp(&other.path))
    }
}

impl PartialOrd for QueryMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// What `search_dir` names. A directory is walked, and a file is its own one result with no walk.
/// `ignore` does not descend through a link, so a link on this machine is read at its target. A
/// guest's stat reports a link only as a link, so a guest link is an error rather than an empty
/// result.
fn search_root(binding: &HostBinding, search_dir: &Path, kind: FileKind) -> Result<SearchRoot> {
    match kind {
        FileKind::Dir => Ok(SearchRoot::Dir(search_dir.to_path_buf())),
        FileKind::File => Ok(SearchRoot::File(search_dir.to_path_buf())),
        FileKind::Symlink if binding.is_local() => {
            let target = std::fs::canonicalize(search_dir)
                .with_context(|| format!("cannot resolve {}", search_dir.display()))?;
            let meta = std::fs::metadata(&target)
                .with_context(|| format!("cannot read {}", target.display()))?;
            if meta.is_dir() {
                Ok(SearchRoot::Dir(target))
            } else if meta.is_file() {
                Ok(SearchRoot::File(target))
            } else {
                bail!("Search path '{}' is not a directory.", search_dir.display());
            }
        }
        FileKind::Symlink => bail!(
            "{} is a symlink; find cannot search a link's target on a guest host",
            search_dir.display()
        ),
        FileKind::Other => bail!("Search path '{}' is not a directory.", search_dir.display()),
    }
}

/// A file root's one result: its name, kept when it passes `pattern` as an entry of its directory
/// would. No walk runs, so the walk's bounds and ignore files do not apply to it.
fn walk_file(file: &Path, named: &Path, pattern: &str, retain: Retain) -> Result<Walked> {
    let matcher = build_matcher(pattern)?;
    let base = file.parent().unwrap_or(file);
    let name = file.file_name().unwrap_or(file.as_os_str());
    let mut kept = Kept::new(retain);
    if entry_matches(matcher.as_ref(), named, base, Path::new(name), name) {
        kept.keep(Candidate {
            path: PathBuf::from(name),
            is_dir: false,
            modified: None,
        });
    }
    Ok(Walked {
        candidates: kept.into_candidates(),
        unreadable: 0,
        cut: false,
        waited: None,
    })
}

/// Whether an entry passes `matcher`. `relative` is its path below the walk root, `name` its file
/// name, and `shown` the root as the call named it, so an absolute pattern reads the path the caller
/// wrote even where the walk runs at a link's target.
fn entry_matches(
    matcher: Option<&(globset::GlobMatcher, Subject)>,
    named: &Path,
    shown: &Path,
    relative: &Path,
    name: &OsStr,
) -> bool {
    match matcher {
        None => true,
        Some((glob, Subject::Name)) => glob.is_match(name),
        Some((glob, Subject::Relative)) => matches_named(glob, named, relative),
        Some((glob, Subject::Absolute)) => glob.is_match(shown.join(relative)),
    }
}

fn newest_first(
    modified: Option<std::time::SystemTime>,
) -> std::cmp::Reverse<std::time::SystemTime> {
    std::cmp::Reverse(modified.unwrap_or(std::time::SystemTime::UNIX_EPOCH))
}

/// A leading `./` is dropped: `./x`, `././x` and `x` mean the same. `.` and `./` alone name the directory, which the empty
/// pattern lists. The reference harness drops it too (its an earlier PR, for an earlier issue).
fn drop_leading_dot_slash(pattern: &str) -> &str {
    match pattern.trim_start_matches("./") {
        "." => "",
        rest => rest,
    }
}

/// Which string of an entry a pattern is matched against.
#[derive(Clone, Copy)]
enum Subject {
    Name,
    /// The search directory as [`named_dir`] names it, then the path below it.
    Relative,
    Absolute,
}

/// A pattern without a `/` matches the entry's basename. A pattern with a `/` matches the path
/// from the session directory through the search directory to the entry ([`named_dir`]), so it may
/// repeat the directory it searches, with `**/` prefixed unless it is already anchored, as pi does.
/// A pattern starting with `/` matches the absolute path. Matching ignores case unless the pattern
/// has an uppercase letter (fd's smart case).
fn build_matcher(pattern: &str) -> Result<Option<(globset::GlobMatcher, Subject)>> {
    if pattern.is_empty() {
        return Ok(None);
    }
    let full_path = pattern.contains('/');
    let anchored = pattern.starts_with('/') || pattern.starts_with("**/") || pattern == "**";
    let glob = if full_path && !anchored {
        format!("**/{pattern}")
    } else {
        pattern.to_owned()
    };
    let matcher = globset::GlobBuilder::new(&glob)
        .literal_separator(true)
        .case_insensitive(!pattern.chars().any(char::is_uppercase))
        .build()
        .with_context(|| format!("invalid glob pattern {pattern:?}"))?
        .compile_matcher();
    let subject = if pattern.starts_with('/') {
        Subject::Absolute
    } else if full_path {
        Subject::Relative
    } else {
        Subject::Name
    };
    Ok(Some((matcher, subject)))
}

/// What a relative slash pattern sees of the search directory: its path below the session
/// directory (empty for the session directory itself). When it lies outside, the longest tail of
/// its path that the pattern's leading components spell, else only its own name (empty for `/`).
fn named_dir<'a>(search_dir: &'a Path, cwd: &Path, pattern: &str) -> &'a Path {
    search_dir.strip_prefix(cwd).unwrap_or_else(|_| {
        let mut parts = search_dir.components();
        while !parts.as_path().as_os_str().is_empty() {
            if Path::new(pattern).starts_with(parts.as_path()) {
                return parts.as_path();
            }
            parts.next();
        }
        search_dir.file_name().map_or(Path::new(""), Path::new)
    })
}

/// Whether `glob` matches `below`, a path under the search directory, with `named` in front of it.
fn matches_named(glob: &globset::GlobMatcher, named: &Path, below: &Path) -> bool {
    if named.as_os_str().is_empty() {
        glob.is_match(below)
    } else {
        glob.is_match(named.join(below))
    }
}

/// What a walk kept, and how many directories below the root it could not read.
struct Walked {
    candidates: Vec<Candidate>,
    unreadable: usize,
    /// The deadline stopped the walk before its end.
    cut: bool,
    /// How long the walk waited for its slot.
    waited: Option<Duration>,
}

/// Every entry under `root` (never `root` itself) that `pattern` matches. Links are leaves: the
/// walker never descends through one.
#[allow(clippy::too_many_arguments)]
async fn walk_candidates(
    binding: &HostBinding,
    root: &Path,
    shown: &Path,
    named: &Path,
    pattern: &str,
    walk: FindWalk,
    retain: Retain,
    cancel: &CancellationToken,
    aborted: &str,
) -> Result<Walked> {
    if binding.is_local() {
        // The walk is synchronous, so it runs on a blocking thread: the daemon's one runtime
        // thread would otherwise stall every session. The thread stops itself on the same token.
        // A result that is already in hand wins over a cancel that arrives in the same poll, so
        // a finished walk is never thrown away.
        let (root, pattern) = (root.to_path_buf(), pattern.to_owned());
        let (shown, named) = (shown.to_path_buf(), named.to_path_buf());
        let (worker_cancel, worker_aborted) = (cancel.clone(), aborted.to_owned());
        let Some(slot) = walk.limit.acquire(cancel).await else {
            bail!(aborted.to_owned())
        };
        let permit = slot.permit;
        let handle = tokio::task::spawn_blocking(move || {
            // Held by the thread: a cancelled call leaves the slot taken until the walk ends.
            let _permit = permit;
            walk_local(
                &root,
                &shown,
                &named,
                &pattern,
                &walk,
                retain,
                &worker_cancel,
                &worker_aborted,
            )
        });
        tokio::pin!(handle);
        let walked: Result<Walked> = tokio::select! {
            biased;
            joined = &mut handle => {
                joined.map_err(|error| anyhow!("find walk failed: {error}"))?
            }
            () = cancel.cancelled() => {
                if let Some(joined) = futures_util::future::FutureExt::now_or_never(&mut handle) {
                    joined.map_err(|error| anyhow!("find walk failed: {error}"))?
                } else {
                    bail!(aborted.to_owned())
                }
            }
        };
        return walked.map(|walked| Walked {
            waited: slot.waited,
            ..walked
        });
    }
    walk_guest(
        binding.host(),
        root,
        named,
        pattern,
        &walk,
        retain,
        cancel,
        aborted,
    )
    .await
}

/// This machine's walk: `ignore` reads the ignore files and the walker never descends through a
/// link, so a link below the root is a leaf. `shown` is the root as the call named it.
#[allow(clippy::too_many_arguments)]
fn walk_local(
    root: &Path,
    shown: &Path,
    named: &Path,
    pattern: &str,
    walk: &FindWalk,
    retain: Retain,
    cancel: &CancellationToken,
    aborted: &str,
) -> Result<Walked> {
    let matcher = build_matcher(pattern)?;

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!walk.include_hidden)
        .add_custom_ignore_filename(".fdignore")
        .follow_links(false)
        .max_depth(walk.max_depth)
        .sort_by_file_name(|a, b| a.cmp(b));
    walk.gitignore.apply(&mut builder, root);
    let refused = crate::env::walk_holds(walk.index.as_ref());
    builder.filter_entry(move |entry| !refused(crate::env::walk_entry(entry)));

    let mut kept = Kept::new(retain);
    let mut unreadable = 0;
    let mut cut = false;
    let deadline = walk.limit.deadline();
    for entry in builder.build() {
        if cancel.is_cancelled() {
            bail!(aborted.to_owned());
        }
        if deadline.passed() {
            cut = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            // A directory the walk cannot read carries its depth. An ignore file that fails to
            // load carries none, and no directory was skipped for it.
            Err(error) => {
                match (error.depth(), error.io_error()) {
                    (Some(0), Some(cause)) => bail!("Cannot read directory: {cause}"),
                    (Some(_), Some(_)) => unreadable += 1,
                    _ => {}
                }
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
        if !entry_matches(matcher.as_ref(), named, shown, relative, entry.file_name()) {
            continue;
        }
        // Only the newest-first listing ranks by modification time.
        let modified = match kept {
            Kept::Newest { .. } => entry.metadata().ok().and_then(|meta| meta.modified().ok()),
            Kept::Every(_) | Kept::Fuzzy { .. } => None,
        };
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        kept.keep(Candidate {
            path: relative.to_path_buf(),
            is_dir,
            modified,
        });
    }
    Ok(Walked {
        candidates: kept.into_candidates(),
        unreadable,
        cut,
        waited: None,
    })
}

/// A guest's walk: one `ls` per directory, breadth first, so a guest needs no `find` of its own.
/// A guest holds no modification time here, so the glob path keeps the walk's own order. Ignore
/// files are not read on a guest, because reading them would cost a round trip per directory.
#[allow(clippy::too_many_arguments)]
async fn walk_guest(
    host: &dyn ToolHost,
    root: &Path,
    named: &Path,
    pattern: &str,
    walk: &FindWalk,
    retain: Retain,
    cancel: &CancellationToken,
    aborted: &str,
) -> Result<Walked> {
    let matcher = build_matcher(pattern)?;
    let mut kept = Kept::new(retain);
    let mut pending = vec![(root.to_path_buf(), PathBuf::new(), 0usize)];
    while let Some((dir, relative, depth)) = pending.pop() {
        if cancel.is_cancelled() {
            bail!(aborted.to_owned());
        }
        // Stops once a listing is full: a guest entry has no mtime, so a later one never outranks an earlier one (a local walk must not stop, since a later file can be newer).
        if kept.full() {
            break;
        }
        let entries = host.list_dir(&dir).await?;
        for entry in entries {
            if !walk.include_hidden && entry.name.starts_with('.') {
                continue;
            }
            let path = relative.join(&entry.name);
            let is_dir = entry.kind == FileKind::Dir;
            let matched = match &matcher {
                None => true,
                Some((glob, Subject::Name)) => glob.is_match(&entry.name),
                Some((glob, Subject::Relative)) => matches_named(glob, named, &path),
                Some((glob, Subject::Absolute)) => glob.is_match(dir.join(&entry.name)),
            };
            if matched {
                kept.keep(Candidate {
                    path: path.clone(),
                    is_dir,
                    modified: None,
                });
            }
            if is_dir && walk.max_depth.is_none_or(|max| depth + 1 < max) {
                pending.push((dir.join(&entry.name), path, depth + 1));
            }
        }
    }
    // A guest directory that cannot be listed fails the call above, so none is skipped.
    Ok(Walked {
        candidates: kept.into_candidates(),
        unreadable: 0,
        cut: false,
        waited: None,
    })
}

/// The glob path: newest first by modification time, truncated to `limit`.
fn newest_first_paths(mut candidates: Vec<Candidate>, limit: usize) -> Vec<String> {
    candidates.sort_by_key(|candidate| newest_first(candidate.modified));
    candidates.truncate(limit);
    candidates.iter().map(Candidate::display).collect()
}

/// The query path: file names scored by [`fuzzy_score`], best first, ties by path, truncated to
/// `limit`. Directories are not ranked.
fn rank_by_query(candidates: Vec<Candidate>, query: &str, limit: usize) -> Vec<String> {
    let mut ranked: Vec<QueryMatch> = candidates
        .iter()
        .filter_map(|candidate| fuzzy_hit(query, candidate))
        .collect();
    ranked.sort();
    ranked.truncate(limit);
    ranked.into_iter().map(|hit| hit.path).collect()
}

/// The fuzzy hit for one candidate: a file name that `query` matches. Directories are not ranked.
fn fuzzy_hit(query: &str, candidate: &Candidate) -> Option<QueryMatch> {
    if candidate.is_dir {
        return None;
    }
    let name = candidate
        .path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    fuzzy_score(query, &name).map(|score| QueryMatch {
        path: candidate.display(),
        score,
    })
}

/// Score `query` against one candidate string.
///
/// Case-insensitive subsequence match. The score starts at 1000, loses 10 per skipped character
/// between the first and last matched characters, loses the leading offset, and gains 50 when
/// the match starts at the first character. An empty query matches everything with score 0.
/// Returns `None` when `query` is not a subsequence of `candidate`.
fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let q: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    let c: Vec<char> = candidate.chars().flat_map(|c| c.to_lowercase()).collect();
    let mut positions = Vec::with_capacity(q.len());
    let mut from = 0;
    for qc in &q {
        let mut found = None;
        for (i, cc) in c.iter().enumerate().skip(from) {
            if cc == qc {
                found = Some(i);
                from = i + 1;
                break;
            }
        }
        positions.push(found?);
    }
    let first = positions[0] as i64;
    let last = positions[positions.len() - 1] as i64;
    let inner_gap = (last - first + 1) - positions.len() as i64;
    let mut score = 1000 - 10 * inner_gap - first;
    if first == 0 {
        score += 50;
    }
    Some(score)
}

/// Whether `dir` or an ancestor holds `.git`: pi's check for passing `--no-require-git`.
fn inside_git_repo(dir: &Path) -> bool {
    dir.ancestors()
        .any(|ancestor| ancestor.join(".git").exists())
}
